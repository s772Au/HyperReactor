//! Program rounds: the runner trait, the in-process trusted runner and the
//! managed (out-of-process) runner.
//!
//! A program round is produced by the same scheduler as a model round
//! (ARCHITECTURE I2, I3). The host enqueues the invocation on the kernel lane
//! (`enqueue_program`); a runner dequeues it (`next_program`), executes it and
//! returns the turn with `reply` and `finish` or `fail`. Function-level
//! permissions and concurrency are the kernel's: the entry access (`Exclusive`
//! or `Concurrent(n)`), the lane policy (`latest` / `ordered` / `parallel`)
//! and the call grants.
//!
//! The in-process runner executes on its own thread, never on the scheduling
//! thread. It talks to the host through two channels: requests go to the host,
//! which turns them into kernel calls; responses come back. A program that
//! waits for a reply blocks its own thread, never the host.
//!
//! Cancellation is cooperative for an in-process program: the round's token
//! is set and the worker sees it. An exclusive managed instance is terminated
//! by the operating system and the exit is confirmed by a later `pump`.
use crate::{
    Decision, Handle, Rights, Turn,
    checkpoint::DeviceOutcome,
    entries::{Access, Entry},
    host::{
        Host,
        round::{Phase, RoundId, RoundKind},
    },
    media::frame::StoredFrame,
    obs::EventKind,
    pool::{CancelToken as PoolToken, Outcome, Pool, PoolConfig, Ticket as PoolTicket},
    programs::{Cancellation, Invocation, Limits, Policy},
    roi::Roi,
    signals::{CallArgs, DeviceFailure, Poll, Reply},
    tools::{Action, GuardFn, Status, Stream},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex, PoisonError,
    mpsc::{Receiver, Sender, channel, RecvTimeoutError},
};
use std::time::{Duration, Instant};

pub mod tools;

pub use tools::{ANY_PROGRAM, ANY_SIGNAL, TRACK_PROGRAM, TRACK_SIGNAL, ToolState};

/// Add a round's root/parent/macro attribution to one of its terminal events.
/// Program rounds finish in the runner pool rather than `Host::finish_round`,
/// so their end events must carry the same chain as their `round.started`.
fn with_round_attribution(host: &Host, round: RoundId, mut data: Value) -> Value {
    if let Some(state) = host.round(round) {
        state.attach_audit_effect_ledger(&mut data);
        state.attach_attribution(&mut data);
    }
    data
}

/// How long an in-process body may ignore cooperative cancellation before the
/// host reports it as a detached, non-preemptible invocation (W7.3).
const IN_PROCESS_CANCEL_GRACE_US: u64 = 100_000;

/// An immutable snapshot issued to one program invocation. Sharing the
/// bytes is cheap. The pin cannot be serialized or used by another round.
#[derive(Clone)]
pub struct FramePin {
    explicit_roi: bool,
    source: Handle,
    round: RoundId,
    frame: Arc<StoredFrame>,
    /// Scene generation in which this pin was issued. Delegation compares it
    /// with the current scene; a later fresh read cannot re-sign an old pin.
    generation: Option<u64>,
}

impl FramePin {
    pub fn frame(&self) -> &StoredFrame { &self.frame }
}

impl std::fmt::Debug for FramePin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FramePin").field("round", &self.round).finish_non_exhaustive()
    }
}

/// What a program sends to the host thread.
#[derive(Debug, Clone)]
pub enum ProgramRequest {
    /// Submit one effect. The round stays in flight.
    Effect { call: u64, action: Action },
    /// Emit a named signal. Only immediately admitted subscribers start.
    Signal { call: u64, name: String, payload: Value },
    /// Call another entry and wait for one reply.
    Call { call: u64, to: Handle, args: Value },
    CallFrame { call: u64, to: Handle, args: Value, pin: FramePin },
    ForwardFrame { call: u64, to: Handle, args: Value, roi: Option<Roi> },
    ReceivedFrame { call: u64 },
    ReceivedTiles { call: u64, plan: Arc<crate::roi::RoiPlan> },
    /// Answer the call this invocation was invoked by.
    Reply { value: Value },
    /// A text chunk. Never executed, only reported.
    Text { chunk: String },
    /// Declare the intent to renew the source Trigger.
    Renew,
    /// Read the latest frame, optionally restricted to a region.
    Frame { call: u64, roi: Option<Roi>, pin: bool },
    /// The program returned.
    Finish {
        renew: bool,
        reply: Option<Value>,
        error: Option<String>,
    },
}

// Keep the public ProgramRequest enum compatible with exhaustive matches.
// A change sample, vision candidate publications and media/voice bridges are
// available only on this in-process channel.
enum WorkerRequest {
    Program(ProgramRequest),
    ChangeFrame { call: u64 },
    PublishCandidates { call: u64, observation: VisionObservation },
    StageAudio {
        audio: crate::media::audio::CapturedAudio,
        feed: u32,
        captured_us: u64,
        reply: Sender<Result<usize, String>>,
    },
    VoiceIndication {
        indication: crate::voice::VoiceIndication,
        reply: Sender<Result<crate::voice::VoiceAck, String>>,
    },
}

/// Coordinate space carried by [`VisionCandidate`] detections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisionSpace {
    /// Viewport CSS pixels (matching [`crate::adapter::Candidate`]).
    #[default]
    Css,
    /// Frame / desktop physical pixels, converted via the host's live DPR.
    Physical,
}

/// One detected target reported by a trusted vision/OCR program from a frame
/// it inspected. The host overwrites `generation`, `namespace`, `origin`, and
/// `issuer` from its own live scene and calling Trigger.
#[derive(Debug, Clone, PartialEq)]
pub struct VisionCandidate {
    pub object_id: u64,
    pub kind: String,
    pub label: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub selected: bool,
}

impl VisionCandidate {
    /// Construct one detection from an axis-aligned rectangle.
    pub fn from_roi(
        object_id: u64,
        kind: impl Into<String>,
        label: impl Into<String>,
        bounds: Roi,
        selected: bool,
    ) -> Option<Self> {
        let (x, y) = bounds.desktop(0, 0)?;
        let (w, h) = bounds.dimensions();
        Some(Self {
            object_id,
            kind: kind.into(),
            label: label.into(),
            x,
            y,
            w,
            h,
            selected,
        })
    }
}

/// One batch of object detections produced by a trusted in-process vision or
/// OCR program against a granted [`StoredFrame`].
#[derive(Debug, Clone, PartialEq)]
pub struct VisionObservation {
    /// `StoredFrame::captured_us` of the frame inspected by the program.
    pub captured_us: u64,
    /// `StoredFrame::scene` (host scene epoch) of that frame.
    pub scene: u64,
    /// Optional analyzed physical region; must stay inside the Trigger's
    /// declared capture feeds and current viewport.
    pub roi: Option<Roi>,
    /// Coordinate space of `items`.
    pub space: VisionSpace,
    pub items: Vec<VisionCandidate>,
}

impl VisionObservation {
    /// Stamp capture metadata directly from the [`StoredFrame`] inspected.
    pub fn for_frame(
        frame: &StoredFrame,
        space: VisionSpace,
        items: Vec<VisionCandidate>,
    ) -> Self {
        Self {
            captured_us: frame.captured_us,
            scene: frame.scene,
            roi: Some(frame.geometry),
            space,
            items,
        }
    }
}

/// What the host sends back to a program thread.
#[derive(Debug, Clone)]
pub enum ProgramResponse {
    /// The effect was accepted by the kernel (`Ok`) or refused (`Err`).
    Effect { call: u64, result: Result<Stream, String> },
    /// The effect reached a terminal state on the device.
    EffectSettled { call: u64, status: Status },
    /// How many child rounds the signal started.
    Signal { call: u64, delivered: usize },
    /// The called entry accepted the call.
    CallStarted { call: u64 },
    /// The called entry answered.
    CallReturned { call: u64, value: Value },
    /// The call was refused, cancelled or timed out.
    CallFailed { call: u64, reason: String },
    /// The latest frame, if the host has one.
    Frame { call: u64, frame: Option<Arc<StoredFrame>>, generation: Option<u64> },
    Tiles { call: u64, tiles: Option<Vec<Arc<StoredFrame>>> },
    /// Candidate publishing succeeded (`Ok(version)`) or was refused (`Err`).
    PublishCandidates { call: u64, result: Result<u64, String> },
    /// The round was cancelled; a blocked program must return.
    Cancelled,
}

/// Why a program operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramError {
    /// The round was cancelled.
    Cancelled,
    /// The host refused the operation.
    Refused(String),
    /// The operation did not finish in time.
    Timeout,
    /// The host went away.
    Closed,
}

/// The kernel status and, for a dispatched action, its adapter disposition.
/// An uncertain disposition must not be treated as a rejection or replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectReceipt {
    pub status: Status,
    /// None for an unsent action or host-only output. A dispatched action
    /// reports Applied, Rejected or Uncertain, never Pending or Possible.
    pub device: Option<DeviceOutcome>,
}

// Keep the public ProgramResponse shape intact. The optional disposition
// travels with its own terminal response, including while parked out of order.
type WorkerResponse = (ProgramResponse, Option<DeviceOutcome>);
struct ResponseSender(Sender<WorkerResponse>);

impl ResponseSender {
    fn send(&self, response: ProgramResponse) -> Result<(), std::sync::mpsc::SendError<WorkerResponse>> {
        self.0.send((response, None))
    }

    fn settle_effect(&self, call: u64, status: Status, device: Option<DeviceOutcome>) {
        let _ = self.0.send((ProgramResponse::EffectSettled { call, status }, device));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TicketKind {
    Effect,
    Call,
}

/// Handle of one outstanding request inside a program. Call numbers are
/// local to an invocation, so neither the number nor the round alone is
/// sufficient when another host runs the same program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    call: u64,
    round: RoundId,
    pool: u64,
    kind: TicketKind,
}

impl Ticket {
    pub fn id(self) -> u64 {
        self.call
    }
}

/// The latest frame the host published, shared with every program thread.
#[derive(Debug, Default)]
pub struct FrameStore {
    latest: Mutex<PublishedFrame>,
}

#[derive(Debug, Default)]
struct PublishedFrame {
    decoded: Option<Arc<StoredFrame>>,
    frame: Option<Arc<StoredFrame>>,
    /// Host scene generation the publisher recorded for `frame`. Direct
    /// trusted publications through `publish` leave it unbound: those
    /// frames are still checked against the current scene epoch only.
    scene_generation: Option<u64>,
    crops: Vec<Arc<StoredFrame>>,
    bytes: usize,
}

impl FrameStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish a frame. Readers keep the version they already hold.
    ///
    /// This low-level trusted/test seam carries no publication generation.
    /// It is not proof of freshness across a scene identity change: the host
    /// clears the store on every real scene move. Verified captures use
    /// [`Self::publish_in_scene`] with the current host generation instead.
    pub fn publish(&self, frame: Arc<StoredFrame>) {
        self.replace(frame, None);
    }

    /// Publish a capture the host verified against `scene_generation`. A
    /// program read requires both the frame epoch and this generation to
    /// match the current scene.
    pub fn publish_in_scene(&self, frame: Arc<StoredFrame>, scene_generation: u64) {
        self.replace(frame, Some(scene_generation));
    }

    fn replace(&self, frame: Arc<StoredFrame>, scene_generation: Option<u64>) {
        *self.latest.lock().unwrap_or_else(PoisonError::into_inner) = PublishedFrame {
            frame: Some(frame),
            scene_generation,
            ..Default::default()
        };
    }

    // Never use a frame id as proof of identity. Never hold the publication
    // lock while decoding or copying the pixels.
    fn cached_crop(&self, frame: &Arc<StoredFrame>, roi: Roi) -> Option<Arc<StoredFrame>> {
        let current = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        if !Arc::ptr_eq(current.frame.as_ref()?, frame) {
            return None;
        }
        current.crops.iter().find(|c| c.geometry == roi).cloned()
    }

    // The runner calls this on its short worker for encoded sources.
    fn crop(&self, frame: &Arc<StoredFrame>, roi: Roi) -> Option<Arc<StoredFrame>> {
        if let Some(hit) = self.cached_crop(frame, roi) {
            return Some(hit);
        }
        let result = if frame.encoded {
            let raw = self.decoded_pixels(frame.clone(), frame.geometry)?;
            Arc::new(crop(&raw, roi)?)
        } else {
            Arc::new(crop(frame, roi)?)
        };
        let mut current = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        if current.frame.as_ref().is_some_and(|f| Arc::ptr_eq(f, frame))
            && current.crops.len() < 64
            && current.bytes.saturating_add(result.pixels.len()) <= 64 * 1024 * 1024
        {
            current.bytes += result.pixels.len();
            current.crops.push(result.clone());
        }
        Some(result)
    }

    #[cfg(windows)]
    pub(crate) fn managed_pixels(&self, frame: Arc<StoredFrame>, region: Roi) -> Option<Arc<StoredFrame>> {
        self.decoded_pixels(frame, region)
    }

    /// Called only after checking live rights, age, scene and geometry.
    /// Share the decoded allocation between consumers of the same source.
    fn decoded_pixels(&self, frame: Arc<StoredFrame>, region: Roi) -> Option<Arc<StoredFrame>> {
        if !frame.encoded {
            return Some(frame);
        }
        if frame.geometry != region || region.dimensions() != (frame.width, frame.height) {
            return None;
        }
        let same = |p: &PublishedFrame| p.frame.as_ref().is_some_and(|f| Arc::ptr_eq(f, &frame));
        {
            let published = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
            if same(&published) && let Some(hit) = &published.decoded {
                return Some(hit.clone());
            }
        }
        let pixels = crate::media::codec::rgba8(&frame).ok()?.into_owned();
        let decoded = Arc::new(StoredFrame {
            id: frame.id, width: frame.width, height: frame.height,
            pixels, encoded: false, captured_us: frame.captured_us,
            sequence: frame.sequence, scene: frame.scene, geometry: region,
        });
        let mut published = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        if same(&published) && published.bytes.saturating_add(decoded.pixels.len()) <= 64 * 1024 * 1024 {
            if let Some(hit) = &published.decoded {
                return Some(hit.clone());
            }
            published.bytes += decoded.pixels.len();
            published.decoded = Some(decoded.clone());
        }
        Some(decoded)
    }

    pub fn latest(&self) -> Option<Arc<StoredFrame>> {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .frame.clone()
    }

    /// The published frame only when it still belongs to the current scene.
    /// A frame carrying a publication generation is rejected after any scene
    /// identity change, even when the adapter kept the same epoch.
    pub(crate) fn latest_in_scene(&self, scene_epoch: u64, scene_generation: u64) -> Option<Arc<StoredFrame>> {
        let published = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        let frame = published.frame.as_ref()?;
        if frame.scene != scene_epoch
            || published.scene_generation.is_some_and(|generation| generation != scene_generation)
        {
            return None;
        }
        Some(frame.clone())
    }

    pub fn clear(&self) {
        *self.latest.lock().unwrap_or_else(PoisonError::into_inner) = PublishedFrame::default();
    }
}

/// What a program can do from its own thread.
pub struct ProgramCtx {
    round: RoundId,
    pool: u64,
    tx: Sender<WorkerRequest>,
    rx: Receiver<WorkerResponse>,
    /// Wakes a sleeping host after every request. A program message is an
    /// outside event, so the host must not have to poll for it.
    wake: Arc<dyn Fn() + Send + Sync>,
    cancel: Cancellation,
    source: Handle,
    program: u64,
    function: String,
    event: u64,
    grace: bool,
    sender: Option<Handle>,
    expects_reply: bool,
    args: Option<Value>,
    next_call: u64,
    renew: bool,
    reply: Option<Value>,
    /// Responses that belong to another outstanding request.
    parked: Vec<WorkerResponse>,
    timeout: Duration,
    frame_waiter: Arc<Mutex<Option<u64>>>,
}

impl ProgramCtx {
    /// The Trigger instance that emitted this round.
    pub fn source(&self) -> Handle {
        self.source
    }

    pub fn program(&self) -> u64 {
        self.program
    }

    pub fn function(&self) -> &str {
        &self.function
    }

    /// Opaque host-owned reference of the event that started the round.
    pub fn event(&self) -> u64 {
        self.event
    }

    /// True for a confirmation turn, whether scheduled after silence or
    /// declared by the Trigger. Check before repeating a completed effect.
    /// Only the kernel's turn supplies this flag, never the argument payload.
    pub fn is_grace(&self) -> bool {
        self.grace
    }

    /// Immediate sender recorded by the kernel for this call or payload.
    /// A host broadcast has no sender. Identity does not confer any rights.
    pub fn sender(&self) -> Option<Handle> {
        self.sender
    }

    /// Only a call carries a reply channel. A signal can also have a sender.
    pub fn expects_reply(&self) -> bool {
        self.expects_reply
    }

    /// Opaque call arguments or signal payload. Use `sender()` for identity.
    pub fn args(&self) -> Option<&Value> {
        self.args.as_ref()
    }

    /// Whether the round was cancelled. A long-running program polls this.
    pub fn cancelled(&self) -> bool {
        self.cancel.cancelled()
    }

    /// The cancellation token of the round.
    pub fn cancellation(&self) -> Cancellation {
        self.cancel.clone()
    }

    /// Declare the intent to renew the source Trigger. The host applies it
    /// when the round ends.
    pub fn renew(&mut self) {
        if self.renew {
            return;
        }
        self.renew = true;
        let _ = self.send(ProgramRequest::Renew);
    }

    /// Publish a text chunk when the fired round permits free text.
    /// This does not affect the structured reply to a caller.
    pub fn text(&mut self, chunk: impl Into<String>) {
        let _ = self.send(ProgramRequest::Text {
            chunk: chunk.into(),
        });
    }

    /// Answer the call this round was invoked by. Only the first answer counts.
    pub fn reply(&mut self, value: Value) {
        if self.reply.is_none() {
            self.reply = Some(value.clone());
            let _ = self.send(ProgramRequest::Reply { value });
        }
    }

    /// The latest frame the host published, if any. The host checks the
    /// round's live VIEW right and the Trigger's declared capture region on
    /// every read; a restricted Trigger receives only its region.
    pub fn latest_frame(&mut self) -> Option<Arc<StoredFrame>> {
        self.read_frame(None, false).map(|(frame, _)| frame)
    }

    /// Read the retained raw device-scale sample that triggered this round.
    /// Each read checks live rights, revision, scene, geometry and age. A
    /// missing sample never falls back to the latest publisher or another feed.
    pub fn change_frame(&mut self) -> Option<Arc<StoredFrame>> {
        let call = self.next_ticket();
        self.send_worker(WorkerRequest::ChangeFrame { call }).ok()?;
        self.wait_for(call, |response| match response {
            ProgramResponse::Frame { call: id, frame, .. } if id == call => Some(frame),
            _ => None,
        }).ok().flatten()
    }

    /// The latest frame restricted to `roi`, copied once. The region must lie
    /// inside what the Trigger declared and the round still holds VIEW.
    pub fn frame_roi(&mut self, roi: Roi) -> Option<StoredFrame> {
        self.read_frame(Some(roi), false).map(|(frame, _)| (*frame).clone())
    }

    fn read_frame(&mut self, roi: Option<Roi>, pin: bool) -> Option<(Arc<StoredFrame>, Option<u64>)> {
        let call = self.next_ticket();
        *self.frame_waiter.lock().unwrap_or_else(PoisonError::into_inner) = Some(call);
        self.send(ProgramRequest::Frame { call, roi, pin }).ok()?;
        // A matching refusal is a completed read that returned no frame. It
        // must unwind immediately; returning None from `take` would make
        // wait_for park the response and keep waiting for this same call id.
        let take = |response| match response {
            ProgramResponse::Frame { call: id, frame, generation } if id == call => {
                Some(frame.map(|frame| (frame, generation)))
            }
            _ => None,
        };
        match self.wait_for(call, take) {
            Ok(result) => result,
            Err(error) => {
                // A real-time wait may expire while the host clock is still.
                // Either withdraw before delivery or collect the exact reply
                // the host already sent under this lock, even at the boundary.
                let waiting = self.frame_waiter.lock().unwrap_or_else(PoisonError::into_inner).take();
                if waiting.is_some() {
                    (self.wake)();
                } else if error == ProgramError::Timeout {
                    while let Ok(response) = self.rx.try_recv() {
                        if let Some(result) = take(response.0.clone()) { return result; }
                        self.parked.push(response);
                    }
                }
                None
            }
        }
    }

    /// Pin the exact snapshot authorized by this round's VIEW and feeds. The
    /// host validates the pin before committing evidence, so a failed pin adds
    /// no deadline or generation constraint.
    pub fn pin_frame(&mut self, roi: Option<Roi>) -> Option<FramePin> {
        let (frame, generation) = self.read_frame(roi, true)?;
        if frame.encoded || frame.geometry.dimensions() != (frame.width, frame.height)
            || (frame.width as usize).checked_mul(frame.height as usize)?.checked_mul(4)? != frame.pixels.len()
        {
            return None;
        }
        Some(FramePin { explicit_roi: roi.is_some(), source: self.source, round: self.round, frame, generation })
    }

    /// Delegate a pin for this call only. No VIEW right is transferred.
    pub fn call_with_frame(&mut self, to: Handle, args: Value, pin: &FramePin) -> Result<Ticket, ProgramError> {
        let call = self.next_ticket();
        self.send(ProgramRequest::CallFrame { call, to, args, pin: pin.clone() })?;
        self.await_start(call)
    }

    /// Relay the received capability once, optionally narrowing its ROI.
    /// The capability is consumed before route admission, even on refusal.
    pub fn forward_frame(&mut self, to: Handle, args: Value, roi: Option<Roi>) -> Result<Ticket, ProgramError> {
        let call = self.next_ticket();
        self.send(ProgramRequest::ForwardFrame { call, to, args, roi })?;
        self.await_start(call)
    }

    /// Share exact subrectangles with other calls on the same pinned frame.
    /// The plan must include this invocation's entire delegated region.
    /// Every returned tile carries its own physical geometry.
    pub fn received_tiles(&mut self, plan: Arc<crate::roi::RoiPlan>) -> Option<Vec<Arc<StoredFrame>>> {
        let call = self.next_ticket();
        self.send(ProgramRequest::ReceivedTiles { call, plan }).ok()?;
        self.wait_for(call, |response| match response {
            ProgramResponse::Tiles { call: id, tiles } if id == call => Some(tiles),
            _ => None,
        }).ok().flatten()
    }

    /// Read this invocation's delegated frame, never the live publisher.
    pub fn received_frame(&mut self) -> Option<Arc<StoredFrame>> {
        let call = self.next_ticket();
        self.send(ProgramRequest::ReceivedFrame { call }).ok()?;
        self.wait_for(call, |response| match response {
            ProgramResponse::Frame { call: id, frame, .. } if id == call => Some(frame),
            _ => None,
        }).ok().flatten()
    }

    /// Publish candidate detections computed from a granted frame into the
    /// host's live candidate snapshot as `CandidateOrigin::VisionProgram`.
    /// Requires live `VIEW`, a matching live scene epoch, fresh capture time
    /// within the configured/declared age bound, and spatial containment
    /// inside the Trigger's declared capture region.
    pub fn publish_candidates(
        &mut self,
        observation: VisionObservation,
    ) -> Result<u64, ProgramError> {
        let call = self.next_ticket();
        self.send_worker(WorkerRequest::PublishCandidates { call, observation })?;
        match self.wait_for(call, |response| match response {
            ProgramResponse::PublishCandidates { call: id, result } if id == call => Some(result),
            _ => None,
        })? {
            Ok(version) => Ok(version),
            Err(reason) => Err(ProgramError::Refused(reason)),
        }
    }

    /// Stage a decoded canonical PCM16 audio chunk for live Triggers whose
    /// `input.blocks` declare an enabled `BlockKind::Audio` feed at `feed`
    /// naming this `program:<id>.<function>` source and holding Harness read
    /// permission on this producer. Returns the number of Trigger scopes updated.
    pub fn stage_audio(
        &mut self,
        audio: crate::media::audio::CapturedAudio,
        feed: u32,
        captured_us: u64,
    ) -> Result<usize, ProgramError> {
        let (reply, rx) = channel();
        self.send_worker(WorkerRequest::StageAudio { audio, feed, captured_us, reply })?;
        match self.wait_bridge(rx)? {
            Ok(staged) => Ok(staged),
            Err(reason) => Err(ProgramError::Refused(reason)),
        }
    }

    /// Submit a gate-constructed voice indication (`Query`, `QueryFinal`,
    /// `Redirect`, or `Stop`) directly into `Host::voice_indication` and
    /// receive the host's authoritative [`VoiceAck`]. Requires live `Rights::SIGNAL`.
    pub fn voice_indication(
        &mut self,
        indication: crate::voice::VoiceIndication,
    ) -> Result<crate::voice::VoiceAck, ProgramError> {
        let (reply, rx) = channel();
        self.send_worker(WorkerRequest::VoiceIndication { indication, reply })?;
        match self.wait_bridge(rx)? {
            Ok(ack) => Ok(ack),
            Err(reason) => Err(ProgramError::Refused(reason)),
        }
    }

    /// Submit one effect and return its ticket. The round stays in flight,
    /// sharing its configured output limit across all accepted effects.
    pub fn submit(&mut self, action: Action) -> Result<Ticket, ProgramError> {
        let call = self.next_ticket();
        self.send(ProgramRequest::Effect { call, action })?;
        match self.wait_for(call, |response| match response {
            ProgramResponse::Effect { call: id, result } if id == call => Some(result),
            _ => None,
        })? {
            Ok(_) => Ok(self.ticket(call, TicketKind::Effect)),
            Err(reason) => Err(ProgramError::Refused(reason)),
        }
    }

    /// Consume the effect's terminal receipt once, returning its status only.
    pub fn wait_effect(&mut self, ticket: Ticket) -> Result<Status, ProgramError> {
        self.wait_effect_receipt(ticket).map(|receipt| receipt.status)
    }

    /// Consume this invocation's effect receipt, preserving the distinction
    /// between device rejection and an unconfirmed dispatch. Choose this or
    /// `wait_effect` once per ticket. A copy does not retain a second receipt.
    pub fn wait_effect_receipt(&mut self, ticket: Ticket) -> Result<EffectReceipt, ProgramError> {
        self.check_ticket(ticket, TicketKind::Effect)?;
        self.wait_for_response(ticket.call, |(response, device)| match response {
            ProgramResponse::EffectSettled { call, status } if call == ticket.call => {
                Some(EffectReceipt { status, device })
            }
            _ => None,
        })
    }

    /// Submit one effect and wait for its kernel status and device disposition.
    pub fn act_receipt(&mut self, action: Action) -> Result<EffectReceipt, ProgramError> {
        let ticket = self.submit(action)?;
        self.wait_effect_receipt(ticket)
    }

    /// Submit one effect and wait for its receipt.
    pub fn act(&mut self, action: Action) -> Result<Status, ProgramError> {
        let ticket = self.submit(action)?;
        self.wait_effect(ticket)
    }

    /// Emit a named signal. Returns how many child rounds it started.
    /// Refused deliveries do not queue a retry.
    pub fn signal(&mut self, name: &str, payload: Value) -> Result<usize, ProgramError> {
        let call = self.next_ticket();
        self.send(ProgramRequest::Signal {
            call,
            name: name.to_owned(),
            payload,
        })?;
        self.wait_for(call, |response| match response {
            ProgramResponse::Signal { call: id, delivered } if id == call => Some(delivered),
            _ => None,
        })
    }

    /// Call another entry. Returns a ticket; `wait_call` waits for the reply.
    pub fn call(&mut self, to: Handle, args: Value) -> Result<Ticket, ProgramError> {
        let call = self.next_ticket();
        self.send(ProgramRequest::Call { call, to, args })?;
        self.await_start(call)
    }

    fn await_start(&mut self, call: u64) -> Result<Ticket, ProgramError> {
        match self.wait_for(call, |response| match response {
            ProgramResponse::CallStarted { call: id } if id == call => Some(Ok(())),
            ProgramResponse::CallFailed { call: id, reason } if id == call => Some(Err(reason)),
            _ => None,
        })? {
            Ok(()) => Ok(self.ticket(call, TicketKind::Call)),
            Err(reason) => Err(ProgramError::Refused(reason)),
        }
    }

    /// Wait for the reply of a call.
    pub fn wait_call(&mut self, ticket: Ticket) -> Result<Value, ProgramError> {
        self.check_ticket(ticket, TicketKind::Call)?;
        self.wait_for(ticket.call, |response| match response {
            ProgramResponse::CallReturned { call, value } if call == ticket.call => Some(Ok(value)),
            ProgramResponse::CallFailed { call, reason } if call == ticket.call => {
                Some(Err(ProgramError::Refused(reason)))
            }
            _ => None,
        })?
    }

    /// Call another entry and wait for its reply.
    pub fn call_and_wait(&mut self, to: Handle, args: Value) -> Result<Value, ProgramError> {
        let ticket = self.call(to, args)?;
        self.wait_call(ticket)
    }

    fn next_ticket(&mut self) -> u64 {
        self.next_call += 1;
        self.next_call
    }

    fn ticket(&self, call: u64, kind: TicketKind) -> Ticket {
        Ticket { call, round: self.round, pool: self.pool, kind }
    }

    fn check_ticket(&self, ticket: Ticket, kind: TicketKind) -> Result<(), ProgramError> {
        if ticket != self.ticket(ticket.call, kind) {
            return Err(ProgramError::Refused("wrong invocation or ticket kind".into()));
        }
        Ok(())
    }

    fn send(&mut self, request: ProgramRequest) -> Result<(), ProgramError> {
        self.send_worker(WorkerRequest::Program(request))
    }

    fn send_worker(&mut self, request: WorkerRequest) -> Result<(), ProgramError> {
        if self.cancel.cancelled() {
            return Err(ProgramError::Cancelled);
        }
        let sent = self.tx.send(request).map_err(|_| ProgramError::Closed);
        // The host may be asleep: a request is an outside event.
        (self.wake)();
        sent
    }

    /// Wait for the response of one request. Responses of other requests are
    /// parked, so several outstanding operations do not disturb each other.
    fn wait_for<T>(
        &mut self,
        call: u64,
        mut take: impl FnMut(ProgramResponse) -> Option<T>,
    ) -> Result<T, ProgramError> {
        self.wait_for_response(call, |(response, _)| take(response))
    }

    fn wait_bridge<T>(
        &self,
        rx: Receiver<Result<T, String>>,
    ) -> Result<Result<T, String>, ProgramError> {
        let deadline = Instant::now() + self.timeout;
        loop {
            if self.cancel.cancelled() {
                return Err(ProgramError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ProgramError::Timeout);
            }
            let remaining = (deadline - now).min(Duration::from_millis(10));
            match rx.recv_timeout(remaining) {
                Ok(result) => return Ok(result),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err(ProgramError::Closed),
            }
        }
    }

    fn wait_for_response<T>(
        &mut self,
        call: u64,
        mut take: impl FnMut(WorkerResponse) -> Option<T>,
    ) -> Result<T, ProgramError> {
        let deadline = Instant::now() + self.timeout;
        loop {
            if self.cancel.cancelled() {
                return Err(ProgramError::Cancelled);
            }
            if let Some(index) = self
                .parked
                .iter()
                .position(|(response, _)| response_matches(response, call))
            {
                let response = self.parked.remove(index);
                if let Some(value) = take(response) {
                    return Ok(value);
                }
                continue;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ProgramError::Timeout);
            }
            match self.rx.recv_timeout(deadline - now) {
                Ok((ProgramResponse::Cancelled, _)) => return Err(ProgramError::Cancelled),
                Ok(response) if response_matches(&response.0, call) => {
                    if let Some(value) = take(response) {
                        return Ok(value);
                    }
                }
                Ok(response) => self.parked.push(response),
                Err(RecvTimeoutError::Timeout) => return Err(ProgramError::Timeout),
                Err(RecvTimeoutError::Disconnected) => return Err(ProgramError::Closed),
            }
        }
    }
}

fn response_matches(response: &ProgramResponse, call: u64) -> bool {
    match response {
        ProgramResponse::Effect { call: id, .. }
        | ProgramResponse::EffectSettled { call: id, .. }
        | ProgramResponse::Signal { call: id, .. }
        | ProgramResponse::CallStarted { call: id }
        | ProgramResponse::CallReturned { call: id, .. }
        | ProgramResponse::CallFailed { call: id, .. }
        | ProgramResponse::Tiles { call: id, .. }
        | ProgramResponse::Frame { call: id, .. }
        | ProgramResponse::PublishCandidates { call: id, .. } => *id == call,
        ProgramResponse::Cancelled => false,
    }
}

/// Single-runner cache. A weak parent prevents pointer reuse without
/// pinning a potentially large retired source. Permissions are never cached.
#[derive(Default)]
struct DelegatedCrops {
    entries: Vec<(std::sync::Weak<StoredFrame>, Arc<StoredFrame>)>,
}

impl DelegatedCrops {
    fn get(&mut self, source: &Arc<StoredFrame>, region: Roi) -> Option<Arc<StoredFrame>> {
        if source.geometry == region {
            return Some(source.clone());
        }
        let mut bytes = 0usize;
        self.entries.retain(|(parent, tile)| {
            if parent.strong_count() == 0 {
                return false;
            }
            bytes += tile.pixels.len();
            true
        });
        if let Some((_, tile)) = self.entries.iter().find(|(parent, tile)| {
            parent.as_ptr() == Arc::as_ptr(source) && tile.geometry == region
        }) {
            return Some(tile.clone());
        }
        let tile = Arc::new(crop(source, region)?);
        if self.entries.len() < 64 && bytes.saturating_add(tile.pixels.len()) <= 64 * 1024 * 1024 {
            self.entries.push((Arc::downgrade(source), tile.clone()));
        }
        Some(tile)
    }
}

#[test]
fn delegated_crops_follow_allocation_identity_and_bound_retained_tiles() {
    let frame = |value| Arc::new(StoredFrame {
        id: 1, width: 65, height: 1, pixels: vec![value; 65 * 4],
        encoded: false, captured_us: 1, sequence: 1, scene: 1,
        geometry: Roi::new(-5, 0, 65, 1).unwrap(),
    });
    let mut cache = DelegatedCrops::default();
    let source = frame(7);
    let other = frame(9);
    let region = Roi::new(-5, 0, 1, 1).unwrap();
    let held = cache.get(&source, region).unwrap();
    assert_eq!(cache.get(&other, region).unwrap().pixels, [9; 4]);
    assert!(Arc::ptr_eq(&held, &cache.get(&source, region).unwrap()));
    assert!(cache.get(&source, Roi::new(-6, 0, 2, 1).unwrap()).is_none());
    drop(source);
    for x in -5..60 {
        let part = cache.get(&other, Roi::new(x, 0, 1, 1).unwrap()).unwrap();
        assert_eq!(part.pixels, [9; 4]);
    }
    assert_eq!(cache.entries.len(), 64);
    assert_eq!(held.pixels, [7; 4]);
    drop(other);
    cache.get(&frame(11), region).unwrap();
    assert_eq!(cache.entries.len(), 1);
}

/// Copy the region of a frame that `roi` names, in physical pixels.
fn crop(frame: &StoredFrame, roi: Roi) -> Option<StoredFrame> {
    let (width, height) = frame.geometry.dimensions();
    let (x, y) = roi.desktop(0, 0)?;
    let (w, h) = roi.dimensions();
    let dx = u32::try_from(x.checked_sub(frame.geometry.desktop(0, 0)?.0)?).ok()?;
    let dy = u32::try_from(y.checked_sub(frame.geometry.desktop(0, 0)?.1)?).ok()?;
    if dx.checked_add(w)? > width || dy.checked_add(h)? > height {
        return None;
    }
    let stride = (width as usize).checked_mul(4)?;
    if frame.encoded || (frame.width, frame.height) != (width, height)
        || frame.pixels.len() != stride.checked_mul(height as usize)?
    {
        return None;
    }
    let mut pixels = Vec::with_capacity(w as usize * h as usize * 4);
    for row in 0..h as usize {
        let start = (dy as usize + row) * stride + dx as usize * 4;
        pixels.extend_from_slice(frame.pixels.get(start..start + w as usize * 4)?);
    }
    Some(StoredFrame {
        id: frame.id,
        width: w,
        height: h,
        pixels,
        encoded: false,
        captured_us: frame.captured_us,
        sequence: frame.sequence,
        scene: frame.scene,
        geometry: roi,
    })
}

/// One exported entry of a program.
#[derive(Clone)]
pub struct EntrySpec {
    pub name: String,
    pub access: Access,
    pub default: Policy,
    pub rights: Rights,
    pub body: Body,
}

impl std::fmt::Debug for EntrySpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EntrySpec")
            .field("name", &self.name)
            .field("access", &self.access)
            .field("default", &self.default)
            .field("rights", &self.rights)
            .finish()
    }
}

/// The body of a program entry.
#[derive(Clone)]
pub enum Body {
    /// Runs on a program thread and talks to the host through [`ProgramCtx`].
    Thread(ProgramFn),
    /// Runs on the host thread with direct kernel access. Only host built-ins
    /// use this: they need the round's own `Turn`, which never leaves the host.
    Host(HostFn),
    /// Runs synchronously as a final guard (`validity.guards` program kind).
    /// It is side-effect-free with respect to the kernel: it sees the final
    /// action and returns a verdict; it cannot submit, replace or enqueue it.
    /// Such an entry is not a routable program round.
    Guard(GuardFn),
}

/// The body of one program entry. It runs on a program thread.
pub type ProgramFn = Arc<dyn Fn(&mut ProgramCtx) -> Result<(), String> + Send + Sync>;

/// One host-side invocation of a host built-in program.
pub struct HostCall {
    /// The program round's own turn. A host built-in may consume it.
    pub turn: Turn,
    /// Arguments of the call that started the round.
    pub args: Option<Value>,
    pub round: RoundId,
    pub now: u64,
    pub program: u64,
    pub function: String,
}

/// What a host built-in did with its turn.
pub enum HostResult {
    /// The kernel opened a stream; the round ends when it settles. The turn
    /// was consumed by the kernel.
    Stream { stream: Stream, reply: Option<Value> },
    /// The body finished without a stream and gives the turn back.
    Done { turn: Turn, reply: Option<Value> },
    /// The body failed and gives the turn back.
    Failed { turn: Turn, reason: String },
}

/// The body of a host built-in program.
pub type HostFn = Arc<dyn Fn(&mut Host, HostCall) -> HostResult + Send + Sync>;

/// One program revision the host can run in process.
#[derive(Clone, Debug)]
pub struct ProgramSpec {
    pub id: u64,
    /// Host-assigned version of this revision, matched by a Trigger's
    /// `target.program.version` pin. Defaults to 1.
    pub version: u64,
    pub limits: Limits,
    pub entries: Vec<EntrySpec>,
}

impl ProgramSpec {
    pub fn new(id: u64, limits: Limits) -> Self {
        Self {
            id,
            version: 1,
            limits,
            entries: Vec::new(),
        }
    }

    /// Declare the version a `target.program.version` pin matches.
    pub fn with_version(mut self, version: u64) -> Self {
        self.version = version;
        self
    }

    pub fn entry(mut self, spec: EntrySpec) -> Self {
        self.entries.push(spec);
        self
    }
}

/// Program revisions the host can dispatch to.
#[derive(Debug, Default, Clone)]
pub struct ProgramRegistry {
    specs: BTreeMap<u64, ProgramSpec>,
}

impl ProgramRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare a revision. Returns false when it is already registered.
    pub fn install(&mut self, spec: ProgramSpec) -> bool {
        if self.specs.contains_key(&spec.id) {
            return false;
        }
        self.specs.insert(spec.id, spec);
        true
    }

    /// Declare that the host can run this revision, without a body.
    pub fn install_id(&mut self, id: u64) -> bool {
        if self.specs.contains_key(&id) {
            return false;
        }
        self.specs.insert(
            id,
            ProgramSpec::new(
                id,
                Limits {
                    concurrency: std::num::NonZeroUsize::MAX,
                    pending_per_trigger: std::num::NonZeroUsize::new(128).expect("128 is not zero"),
                    default: Policy::Ordered,
                    rights: Rights::ALL,
                },
            ),
        );
        true
    }

    pub fn get(&self, id: u64) -> Option<&ProgramSpec> {
        self.specs.get(&id)
    }

    pub fn contains(&self, id: u64) -> bool {
        self.specs.contains_key(&id)
    }

    pub fn ids(&self) -> Vec<u64> {
        self.specs.keys().copied().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }
}

impl Host {
    /// Resolve the entry the worker will actually execute. The payload alone
    /// cannot select it. Never use caller rights or availability as failover.
    pub(super) fn program_endpoint(
        &self,
        name: &str,
        function: Option<&str>,
    ) -> Result<(u64, Handle), String> {
        let id = name
            .parse::<u64>()
            .ok()
            .filter(|id| self.programs.contains(*id))
            .ok_or_else(|| format!("no program named {name} is installed"))?;
        let kernel = self.kernel();
        let mut matches = kernel.slots.iter().enumerate().filter_map(|(slot, info)| {
            if !info.bound_to(id) || !info.accepts_signal(None) {
                return None;
            }
            let handle = Handle {
                kernel: kernel.id,
                slot,
                generation: info.generation,
            };
            let target = kernel.target(handle)?;
            (target.program_id() == Some(id)
                && function.is_none_or(|entry| kernel.entry_name(target) == Some(entry)))
                .then_some(handle)
        });
        let handle = matches.next().ok_or_else(|| {
            format!("no callable Trigger matches the requested entry of program {id}")
        })?;
        if matches.next().is_some() {
            return Err(format!(
                "ambiguous program {id} call: select a unique function or Trigger"
            ));
        }
        Ok((id, handle))
    }
}

#[derive(Clone, Copy)]
struct FrameRead {
    call: u64,
    roi: Option<Roi>,
    pin: bool,
}

enum FrameAccess {
    Ready { frame: Arc<StoredFrame>, until: u64 },
    Decode { source: Arc<StoredFrame>, region: Roi },
}

/// Only the host and its short worker see the source of a restricted crop.
struct DecodedRegion {
    source: Arc<StoredFrame>,
    generation: u64,
    pixels: Arc<StoredFrame>,
}

impl Host {
    /// Serve one program latest-frame read. This is the single gate behind
    /// `latest_frame`, `frame_roi` and `pin_frame`: live rights, the declared
    /// capture region, the frame epoch and the publication generation, and a
    /// clock-rechecked age bound. Only a fully accepted read binds evidence;
    /// when `pin` is set the raw snapshot format is validated before the
    /// evidence commit, so a failed pin adds no deadline or generation.
    fn program_latest_frame(
        &self,
        id: super::RoundId,
        source: Handle,
        turn: &crate::Turn,
        now: u64,
        read: FrameRead,
        decoded: Option<DecodedRegion>,
    ) -> Option<FrameAccess> {
        let round = self.rounds.get(id)?;
        if round.source != source || turn.source() != source {
            return None;
        }
        let kernel = self.kernel();
        if !kernel.can_execute(turn) || !kernel.permits(source, Rights::VIEW) {
            return None;
        }
        let (regions, max_age_ms) = {
            let config = round.config.as_deref();
            let feeds = config
                .map(|config| config.capture.feeds.as_slice())
                .unwrap_or(&[]);
            // A configuration without capture feeds declares no region and
            // may read the whole latest frame with VIEW; a live, readable
            // capture region stays restricted exactly as before.
            let regions: Vec<Roi> = if feeds.is_empty()
                || feeds
                    .iter()
                    .any(|feed| crate::host::preroll::feed_geometry(feed).is_none())
            {
                Vec::new()
            } else {
                feeds
                    .iter()
                    .filter_map(crate::host::preroll::feed_geometry)
                    .collect()
            };
            (regions, latest_frame_max_age_ms(config))
        };
        let scene_epoch = self.scene.epoch;
        let scene_generation = self.scene.generation;
        let latest = self.frames.latest_in_scene(scene_epoch, scene_generation)?;
        // The clock is the injected host clock. Captures live on the half-open
        // interval [captured_us, captured_us + max_age): a future capture and
        // the exact evidence deadline are both refused by the read gate, the
        // same boundary at which evidence_live and kernel dispatch reject a
        // queued action. A returned read is therefore always still actionable.
        let max_age_us = max_age_ms.saturating_mul(1_000);
        if now.checked_sub(latest.captured_us)? >= max_age_us {
            return None;
        }
        let region = match read.roi {
            Some(roi) if regions.is_empty() || regions.iter().any(|r| r.contains(roi)) => Some(roi),
            Some(_) => return None,
            None if regions.is_empty() || regions.iter().any(|r| r.contains(latest.geometry)) => None,
            None if regions.len() == 1 && latest.geometry.contains(regions[0]) => Some(regions[0]),
            None => return None,
        };
        // Returning from the worker repeats the entire gate above. A scene
        // move, replacement publication or changed grant invalidates the job.
        let frame = match (region, decoded) {
            (Some(roi), Some(done)) if done.generation == scene_generation
                && Arc::ptr_eq(&done.source, &latest) && done.pixels.geometry == roi => done.pixels,
            (_, Some(_)) => return None,
            (Some(roi), None) if latest.encoded => {
                if read.pin || !cfg!(feature = "browser-host") || !latest.geometry.contains(roi)
                    || latest.geometry.dimensions() != (latest.width, latest.height)
                    || latest.width.max(latest.height) > crate::media::encode::MAX_DIMENSION
                    || crate::media::codec::rgba_len(latest.width, latest.height)? > 64 * 1024 * 1024
                {
                    return None;
                }
                let Some(hit) = self.frames.cached_crop(&latest, roi) else {
                    return Some(FrameAccess::Decode { source: latest, region: roi });
                };
                hit
            }
            (Some(roi), None) => self.frames.crop(&latest, roi)?,
            (None, None) => latest,
        };
        // Validate the pin format before committing evidence. `pin_frame`
        // returning None (encoded pixels, mismatched geometry or RGBA length)
        // must not tighten this round's action deadline.
        if read.pin
            && (frame.encoded
                || frame.geometry.dimensions() != (frame.width, frame.height)
                || (frame.width as usize)
                    .checked_mul(frame.height as usize)
                    .and_then(|pixels| pixels.checked_mul(4))
                    != Some(frame.pixels.len()))
        {
            return None;
        }
        let until = frame.captured_us.saturating_add(max_age_us);
        Some(FrameAccess::Ready { frame, until })
    }

    fn commit_program_frame(&mut self, id: RoundId, turn: &mut Turn, at: u64, until: u64) -> Option<()> {
        // Only a successful read makes these pixels evidence. Later program
        // effects inherit the turn's hard gate at enqueue; repeated fresh
        // reads take the minimum capture, deadline and issuance generation.
        // Keeping the earliest generation means a later fresh read in G2 can
        // never re-sign a pin or delegated resource issued in old G1.
        let scene_generation = self.scene.generation;
        let oldest = turn.evidence_us().map_or(at, |old| old.min(at));
        let deadline = turn.evidence_deadline_us().map_or(until, |old| old.min(until));
        let generation = turn
            .evidence_generation()
            .map_or(scene_generation, |old| old.min(scene_generation));
        let round = self.rounds.get_mut(id)?;
        turn.set_evidence(Some(oldest), Some(deadline));
        turn.set_evidence_generation(Some(generation));
        round.evidence_us = Some(oldest);
        round.evidence_deadline_us = Some(deadline);
        round.evidence_generation = Some(generation);
        Some(())
    }

    /// Whether an invocation may keep using the frame evidence it already
    /// holds. The absolute action deadline (evidence age and validity), the
    /// earliest issuance generation and any scene-generation move all refuse
    /// frame-carrying capabilities before they can act or delegate again. A
    /// fresh read after a move keeps the old generation, so it never re-arms.
    pub(crate) fn turn_frame_evidence_live(&self, turn: &crate::Turn, now: u64) -> bool {
        !turn.action_deadline_us().is_some_and(|deadline| now >= deadline)
            && turn
                .evidence_generation()
                .is_none_or(|generation| generation == self.scene.generation)
    }

    pub(crate) fn program_evidence_live(&self, id: super::RoundId, turn: &crate::Turn, now: u64) -> bool {
        self.turn_frame_evidence_live(turn, now) && !self.change_sample_moved(id)
    }
}

/// Stable Program-response reason when a tainted invocation tries to emit a
/// Call or Signal after its frame evidence (or scene provenance) is no longer
/// live. The audit event carries this and the op, never call arguments/payload.
const STALE_FRAME_EVIDENCE: &str = "stale_frame_evidence";

/// Effective age limit for an ordinary latest-frame read. Declared latest
/// windows and the Trigger validity can only tighten the contract default:
/// an undeclared age is the contract's default latest window (1000 ms), never
/// "unbounded". The same bound feeds the evidence deadline.
pub(crate) fn latest_frame_max_age_ms(config: Option<&crate::contract::TriggerConfig>) -> u64 {
    let mut declared: Option<u64> = None;
    if let Some(config) = config {
        for feed in &config.capture.feeds {
            if let Some(latest) = &feed.window.latest {
                declared = Some(declared.map_or(latest.max_age_ms, |old| old.min(latest.max_age_ms)));
            }
        }
        if let Some(validity) = config.validity.max_age_ms {
            declared = Some(declared.map_or(validity, |old| old.min(validity)));
        }
    }
    // Keep the declared unit (milliseconds); the single read gate converts it
    // to the clock's microseconds exactly once.
    declared.unwrap_or_else(|| crate::contract::config::LatestWindow::default().max_age_ms)
}

/// One runner of program rounds.
pub trait ProgramRunner {
    /// Program revisions this runner owns.
    fn programs(&self) -> Vec<u64>;

    /// One non-blocking step on the host thread: dequeue what the kernel
    /// released, serve what the programs asked for and finish what returned.
    fn poll(&mut self, host: &mut Host, now: u64);

    /// Cancel everything this runner is running.
    fn cancel_all(&mut self, host: &mut Host, reason: &str);

    /// Whether any invocation is in flight.
    fn busy(&self) -> bool;

    /// The earliest instant at which the host itself has to act on an
    /// invocation of this runner. `None` means the runner only advances
    /// through its own messages, which wake the loop.
    fn next_deadline_us(&self) -> Option<u64> {
        None
    }

    /// Stop the runner and release what it holds.
    fn shutdown(&mut self, host: &mut Host);

    /// Counters of the resident pool this runner runs its thread bodies on,
    /// when it has one.
    fn pool_metrics(&self) -> Option<crate::pool::Metrics> {
        None
    }
}

/// One in-flight in-process invocation, as the host sees it.
struct Running {
    round: RoundId,
    source: Handle,
    program: u64,
    function: String,
    event: u64,
    turn: Option<Turn>,
    tx: ResponseSender,
    rx: Receiver<WorkerRequest>,
    // One blocking read at a time. Never wait on the program from the host.
    frame_waiter: Arc<Mutex<Option<u64>>>,
    /// The pool ticket of the task body, until the pool reports that the
    /// body left.
    ticket: Option<PoolTicket>,
    /// The pool token of this invocation: cancelled with the round, and set
    /// explicitly on timeout and at shutdown. A task that is still queued
    /// when it is set never runs.
    token: PoolToken,
    /// ProgramCtx waits for its frame reply, so at most one crop can be outstanding.
    crop: Option<(FrameRead, PoolTicket)>,
    effects: Vec<(u64, Stream)>,
    calls: Vec<(u64, Reply)>,
    cancel: Cancellation,
    exclusive: bool,
    /// Set once the program returned.
    finished: Option<Finish>,
    /// Set when the round was cancelled; the turn is failed once the program
    /// returns.
    cancelled: Option<String>,
    started_us: u64,
    /// Deadline of the whole invocation, when the host has one.
    deadline_us: Option<u64>,
    /// When a cancelled body that has not returned is reported as detached.
    detach_at_us: Option<u64>,
    /// The body ignored cancellation and its thread could not be preempted.
    detached: bool,
    /// Accepted effects were already fenced and the round's input released.
    fenced: bool,
}

impl Running {
    fn waiting_for_frame(&self, read: FrameRead) -> bool {
        self.frame_waiter.try_lock().is_ok_and(|waiting| *waiting == Some(read.call))
    }

    fn answer_frame(&mut self, host: &mut Host, read: FrameRead, ready: Option<(Arc<StoredFrame>, u64)>) {
        // No decode, crop or other expensive work under this lock. If the
        // worker is withdrawing, it has already given up on this reply.
        let Ok(mut waiting) = self.frame_waiter.try_lock() else { return; };
        if *waiting != Some(read.call) { return; }
        *waiting = None;
        let frame = ready.and_then(|(frame, until)| {
            host.commit_program_frame(self.round, self.turn.as_mut()?, frame.captured_us, until)?;
            Some(frame)
        });
        let generation = self.turn.as_ref().and_then(|turn| turn.evidence_generation());
        let _ = self.tx.send(ProgramResponse::Frame { call: read.call, frame, generation });
    }

    fn cancel_crop(&mut self, pool: &Pool) {
        if let Some((_, ticket)) = self.crop.take() {
            pool.cancel_or_detach(ticket);
            let _ = pool.forget(ticket);
        }
    }

    fn poll_crop(&mut self, pool: &Pool, host: &mut Host, now: u64) {
        let Some((read, ticket)) = self.crop else { return; };
        let now = now.max(host.clock.now_us());
        if self.cancelled.is_some() || self.finished.is_some() || self.cancel.cancelled()
            || self.deadline_us.is_some_and(|deadline| now >= deadline) || !self.waiting_for_frame(read)
        {
            self.cancel_crop(pool);
            self.answer_frame(host, read, None);
            return;
        }
        let done = match pool.poll_with_wake(ticket, Some(&host.stop.inner)) {
            Ok(Some(Outcome::Queued | Outcome::Running)) => return,
            Ok(Some(outcome @ Outcome::Finished { cancelled: false, .. })) =>
                outcome.into_value::<Option<DecodedRegion>>().flatten(),
            _ => None,
        };
        self.crop = None;
        let frame = done.and_then(|done| {
            let turn = self.turn.as_ref()?;
            match host.program_latest_frame(self.round, self.source, turn, now, read, Some(done))? {
                FrameAccess::Ready { frame, until } => Some((frame, until)),
                FrameAccess::Decode { .. } => None,
            }
        });
        self.answer_frame(host, read, frame);
    }

    fn publish_result(&self, host: &mut Host, error: Option<&str>, now: u64) {
        host.finish_program_text(
            format!("program:{}.{}", self.program, self.function),
            self.source,
            self.round,
            error,
            now,
        );
    }

    /// No worker Finish will follow. Internal errors (including panic
    /// payloads) belong in host diagnostics, never in a model input block.
    fn finish_without_report(&mut self, host: &mut Host, error: Option<String>, now: u64) {
        self.publish_result(host, Some("details withheld"), now);
        self.finished = Some(Finish {
            renew: false,
            reply: None,
            error,
        });
    }

    fn permits_renewal_request(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| {
            turn.config().is_none_or(|config| config.output.permits_lifecycle("renew"))
        })
    }

    /// Program-supplied chunks and error strings share the same publication
    /// boundary. Structured call replies and local diagnostics are separate.
    fn permits_text(&self, host: &Host) -> bool {
        self.turn.as_ref().is_some_and(|turn| {
            turn.config().is_none_or(|config| config.output.free_text)
                && host.kernel().can_execute(turn)
                && host.kernel().permits(turn.source(), Rights::RUN)
        })
    }
}

#[derive(Debug, Clone)]
struct Finish {
    renew: bool,
    reply: Option<Value>,
    error: Option<String>,
}

/// The in-process trusted runner.
pub struct InProcRunner {
    specs: BTreeMap<u64, ProgramSpec>,
    running: Vec<Running>,
    /// Host built-ins whose kernel stream is still settling.
    host_running: Vec<HostRunning>,
    /// The body of a Kernel Program round: the host itself runs one builtin.
    kernel_body: HostFn,
    delegated_crops: DelegatedCrops,
    frames: Arc<FrameStore>,
    /// The resident pool the thread bodies run on. `None` when the pool could
    /// not be started: every invocation then fails with that reason.
    pool: Option<Pool>,
}

/// One host built-in invocation waiting for its kernel stream.
struct HostRunning {
    round: RoundId,
    source: Handle,
    program: u64,
    function: String,
    stream: Stream,
    reply: Option<Value>,
    cancelled: bool,
}

impl InProcRunner {
    /// A runner whose thread bodies run on a resident pool of at most
    /// `long_workers` long threads. The pool is built here, with its short
    /// worker, so that cost is paid before the first invocation; a long thread
    /// is started when an invocation needs one and stays afterwards.
    pub fn new(registry: &ProgramRegistry, frames: Arc<FrameStore>, long_workers: usize) -> Self {
        let config = PoolConfig {
            short_workers: 1,
            short_queue: 1,
            long_workers,
            shutdown_grace: Duration::from_secs(2),
        };
        let pool = Pool::new(config).ok();
        Self {
            specs: registry.specs.clone(),
            running: Vec::new(),
            host_running: Vec::new(),
            kernel_body: kernel_body(),
            delegated_crops: DelegatedCrops::default(),
            frames,
            pool,
        }
    }

    /// Counters of the pool, for tests and for the panel.
    pub fn pool_metrics(&self) -> Option<crate::pool::Metrics> {
        self.pool.as_ref().map(Pool::metrics)
    }

    /// Run a host built-in on the host thread: it owns its round's turn and
    /// hands it to the kernel itself.
    fn start_host(
        &mut self,
        host: &mut Host,
        round: RoundId,
        invocation: Invocation,
        body: HostFn,
        now: u64,
    ) {
        let source = invocation.turn.source();
        let program = invocation.turn.target().program_id().unwrap_or_default();
        let function = host
            .kernel()
            .entry_name(invocation.turn.target())
            .unwrap_or("")
            .to_owned();
        let args = invocation.turn.arguments().cloned();
        if let Some(state) = host.rounds_mut().get_mut(round) {
            state.phase = Phase::Executing;
            state.timeline.sent_us = Some(now);
            state.runner = Some(0);
        }
        host.bus().emit(
            now,
            EventKind::ProgramStarted,
            Some(source),
            Some(round.get()),
            json!({"program": program, "function": function, "event": invocation.event}),
        );
        let call = HostCall {
            turn: invocation.turn,
            args,
            round,
            now,
            program,
            function: function.clone(),
        };
        match body(host, call) {
            HostResult::Stream { stream, reply } => {
                if let Some(state) = host.rounds_mut().get_mut(round) {
                    state.stream = Some(stream);
                    if state.kind == RoundKind::Kernel {
                        // invoke_kernel accepted exactly one typed call. Bind
                        // the same id used by submit_local and by the bridge.
                        state.bind_effect_id(stream, 1, 1);
                        host.bus().emit(
                            now,
                            EventKind::EffectQueued,
                            Some(source),
                            Some(round.get()),
                            json!({"effect_id": 1, "op": function}),
                        );
                    }
                }
                self.host_running.push(HostRunning {
                    round,
                    source,
                    program,
                    function,
                    stream,
                    reply,
                    cancelled: false,
                });
            }
            HostResult::Done { turn, reply } => {
                let mut turn = turn;
                if let Some(reply) = reply {
                    host.kernel().reply(&mut turn, reply);
                }
                let outcome = host.kernel_mut().finish(turn, Decision::Renew);
                let data = with_round_attribution(host, round, json!({"outcome": format!("{outcome:?}")}));
                host.bus().emit(
                    now,
                    EventKind::RoundFinished,
                    Some(source),
                    Some(round.get()),
                    data,
                );
                host.bus().emit(
                    now,
                    EventKind::ProgramFinished,
                    Some(source),
                    Some(round.get()),
                    json!({"program": program, "function": function, "status": "finished"}),
                );
                let _ = host.bridge_mut().release_for(Some(round), now);
                host.forget_round(round);
            }
            HostResult::Failed { turn, reason } => {
                if let Some(state) = host.rounds_mut().get_mut(round) {
                    state.turn = Some(turn);
                }
                host.fail_round(round, &reason, now);
            }
        }
    }

    /// Settle the host built-ins whose kernel stream reached a terminal state.
    fn settle_host(&mut self, host: &mut Host, now: u64) {
        let mut idx = 0;
        while idx < self.host_running.len() {
            let status = host.kernel().status(self.host_running[idx].stream, 1);
            let terminal = matches!(
                status,
                Some(status) if !matches!(status, Status::Waiting | Status::Running)
            );
            if !terminal {
                idx += 1;
                continue;
            }
            let running = self.host_running.remove(idx);
            let status = status.expect("checked above");
            host.settle_tool_stream(running.stream, status, now);
            // A guard can refuse an any/track or builtin call before
            // submit. For a builtin, account for the single unsent call
            // here. Never infer the outcome of a dispatched device action
            // from the less precise kernel status.
            let unsent = status != Status::Success && host.round(running.round)
                .is_some_and(|r| r.kind == RoundKind::Kernel && r.ledger.dispatched == 0);
            if unsent && let Some(state) = host.round_mut(running.round) {
                state.ledger.rejected += 1;
            }
            let detail = (status == Status::ConditionFailed)
                .then(|| host.kernel().guard_refusal(running.stream, 1))
                .flatten();
            if unsent || detail.is_some() {
                let reason = match detail {
                    Some(why) => format!("refused before dispatch: final guard did not hold: {why}"),
                    None => format!("refused before dispatch: {status:?}"),
                };
                let mut data = json!({"effect_id": 1, "op": running.function, "reason": reason});
                if !unsent {
                    data["delegated"] = json!(true);
                }
                host.bus().emit(
                    now,
                    EventKind::EffectRejected,
                    Some(running.source),
                    Some(running.round.get()),
                    data,
                );
            }
            let reply = running
                .reply
                .clone()
                .unwrap_or_else(|| json!({"status": format!("{status:?}")}));
            // Only the single dispatched action of a built-in selector
            // carries a device disposition. A guard refusal, revoked call
            // or dropped worker has no such answer.
            let failure = host.round(running.round).and_then(|round| {
                if running.cancelled
                    || status != Status::Failed
                    || !matches!(running.program, ANY_PROGRAM | TRACK_PROGRAM)
                    || round.ledger.dispatched != 1
                {
                    return None;
                }
                if round.ledger.uncertain > 0 {
                    Some(DeviceFailure::Uncertain)
                } else if round.ledger.rejected > 0 {
                    Some(DeviceFailure::Rejected)
                } else {
                    None
                }
            });
            let outcome = host.kernel_mut().collect_answer(
                running.stream,
                Decision::Renew,
                failure.map_or(Ok(reply), Err),
            );
            match outcome {
                Ok((_, outcome)) if running.cancelled => {
                    let data = with_round_attribution(host, running.round, json!({"reason": "cancelled"}));
                    host.bus().emit(
                        now,
                        EventKind::RoundAborted,
                        Some(running.source),
                        Some(running.round.get()),
                        data,
                    );
                    let _ = outcome;
                }
                Ok((_, outcome)) => {
                    let data = with_round_attribution(host, running.round, json!({"outcome": format!("{outcome:?}")}));
                    host.bus().emit(
                        now,
                        EventKind::RoundFinished,
                        Some(running.source),
                        Some(running.round.get()),
                        data,
                    );
                }
                Err(error) => {
                    let data = with_round_attribution(host, running.round, json!({"reason": format!("{error:?}")}));
                    host.bus().emit(
                        now,
                        EventKind::RoundAborted,
                        Some(running.source),
                        Some(running.round.get()),
                        data,
                    );
                }
            }
            host.bus().emit(
                now,
                EventKind::ProgramFinished,
                Some(running.source),
                Some(running.round.get()),
                json!({
                    "program": running.program,
                    "function": running.function,
                    "status": format!("{status:?}"),
                }),
            );
            let _ = host.bridge_mut().release_for(Some(running.round), now);
            host.forget_round(running.round);
        }
    }

    fn spec(&self, id: u64) -> Option<&ProgramSpec> {
        self.specs.get(&id)
    }

    fn dequeue(&mut self, host: &mut Host, id: u64, now: u64) {
        loop {
            let mut cancelled = Vec::new();
            let next = host.kernel_mut().next_program(id, now, |event| {
                cancelled.push(event);
            });
            // The kernel reports every queued invocation it dropped while
            // looking for a runnable one, including when it found none. Those
            // events must be recycled before a `None` ends the pass: otherwise
            // a revoked or expired queued invocation keeps its host round in
            // Preparing for ever and never reports its terminal state.
            for event in cancelled {
                host.cancel_queued(id, event, now);
            }
            let Some(invocation) = next else {
                break;
            };
            self.start(host, invocation, now);
        }
    }

    fn start(&mut self, host: &mut Host, invocation: Invocation, now: u64) {
        let program = invocation.turn.target().program_id().unwrap_or_default();
        let function = host
            .kernel()
            .entry_name(invocation.turn.target())
            .unwrap_or("")
            .to_owned();
        let Some(round) = host.take_queued(program, invocation.event) else {
            // The round is gone (cancelled or superseded): give the turn back.
            host.kernel_mut().fail(invocation.turn);
            return;
        };
        // A Kernel Program round runs one builtin on the host thread.
        let body = if program == crate::entries::KERNEL_ID {
            Some(Body::Host(self.kernel_body.clone()))
        } else {
            self.spec(program).and_then(|s| {
                s.entries
                    .iter()
                    .find(|entry| entry.name == function)
                    .map(|entry| entry.body.clone())
            })
        };
        let Some(spec) = body else {
            // The turn is in the invocation, not in the round table: return it
            // to the kernel and end the round.
            host.kernel_mut().fail(invocation.turn);
            host.abort_round_without_turn(round, "the program exports no such entry", now);
            return;
        };
        // Granular write-ahead before the program worker/body can be
        // dispatched. Off mode returns true without I/O; a durable write
        // failure fail-stops and refuses the dispatch below.
        let (trigger, root_round) = host.round(round).map(|r| (r.source, r.root_round)).unwrap_or((invocation.turn.source(), round));
        let descriptor = crate::checkpoint::PendingItem {
            kind: "program_request".to_owned(),
            id: format!("program:round:{}", round.get()),
            round: Some(round.get()),
            trigger: Some(super::recovery::hc(trigger)),
            round_root: Some(root_round.get()),
            macro_id: None,
            macro_version: None,
            epoch: Some(round.get()),
        };
        if !host.checkpoint_record_dispatch(descriptor, now) {
            host.kernel_mut().fail(invocation.turn);
            host.abort_round_without_turn(round, "the durable pending descriptor for the program dispatch could not be written", now);
            return;
        }
        // The runner owns the invocation during write-ahead. Return its
        // permit without launching a worker. The outer host drive consumes
        // the latch once the runner is back in the runner table.
        if host.voice_stop_pending() {
            host.kernel_mut().fail(invocation.turn);
            host.abort_round_without_turn(round, crate::voice::VOICE_STOP_REASON, now);
            return;
        }
        let spec = match spec {
            Body::Host(body) => {
                self.start_host(host, round, invocation, body, now);
                return;
            }
            Body::Thread(spec) => spec,
            Body::Guard(_) => {
                host.kernel_mut().fail(invocation.turn);
                host.abort_round_without_turn(
                    round,
                    "a synchronous guard entry cannot run as a program turn",
                    now,
                );
                return;
            }
        };
        let (request_tx, request_rx) = channel();
        let (response_tx, response_rx) = channel();
        let pool = self.pool.as_ref().map(Pool::id).unwrap_or_default();
        let frame_waiter = Arc::new(Mutex::new(None));
        let context_waiter = frame_waiter.clone();
        let cancel = host
            .rounds()
            .get(round)
            .map(|r| r.cancel.clone())
            .unwrap_or_default();
        let exclusive = host.rounds().get(round).is_some_and(|r| r.exclusive);
        let source = invocation.turn.source();
        let grace = invocation.turn.is_grace();
        let sender = invocation.turn.sender();
        let expects_reply = invocation.turn.expects_reply();
        let args = invocation.turn.arguments().cloned();
        let timeout = match host.config().programs.call_timeout_ms {
            0 => Duration::from_secs(5),
            ms => Duration::from_millis(ms),
        };
        let deadline_us = (host.config().programs.call_timeout_ms > 0)
            .then(|| now.saturating_add(host.config().programs.call_timeout_ms.saturating_mul(1_000)));
        let event = invocation.event;
        let context_program = program;
        let context_function = function.clone();
        let context_cancel = cancel.clone();
        let context_wake: Arc<dyn Fn() + Send + Sync> = {
            let stop = host.stop_handle();
            Arc::new(move || stop.wake())
        };
        // The body runs on a long worker of the resident pool. It blocks on
        // its own replies, so it must not occupy a short worker.
        let token = PoolToken::from_source({
            let cancelled = cancel.clone();
            move || cancelled.cancelled()
        });
        let task = move |_token: PoolToken| {
            let mut ctx = ProgramCtx {
                round,
                pool,
                tx: request_tx,
                rx: response_rx,
                wake: context_wake,
                cancel: context_cancel,
                source,
                program: context_program,
                function: context_function,
                event,
                grace,
                sender,
                expects_reply,
                args,
                next_call: 0,
                renew: false,
                reply: None,
                parked: Vec::new(),
                timeout,
                frame_waiter: context_waiter,
            };
            let error = spec(&mut ctx).err();
            // The pool notifies the host once the ticket is terminal, even
            // when a panic or queued cancellation prevented this message.
            let _ = ctx.tx.send(WorkerRequest::Program(ProgramRequest::Finish {
                renew: ctx.renew,
                reply: ctx.reply.take(),
                error,
            }));
        };
        let ticket = match self.pool.as_ref().map(|pool| pool.spawn_long(task, token.clone())) {
            Some(Ok(ticket)) => Some(ticket),
            Some(Err(error)) => {
                // The lane is full or the pool is stopping: an explicit
                // failure, never a retry. The kernel already issued the
                // in-flight permit, so the turn goes back with `fail`.
                host.fail_round(round, &format!("no program thread: {error}"), now);
                host.kernel_mut().fail(invocation.turn);
                return;
            }
            None => {
                host.fail_round(round, "no program thread: the worker pool is not available", now);
                host.kernel_mut().fail(invocation.turn);
                return;
            }
        };
        if let Some(state) = host.rounds_mut().get_mut(round) {
            state.phase = Phase::Executing;
            state.timeline.sent_us = Some(now);
            state.runner = Some(0);
        }
        host.bus().emit(
            now,
            EventKind::ProgramStarted,
            Some(source),
            Some(round.get()),
            json!({"program": program, "function": function, "event": invocation.event}),
        );
        self.running.push(Running {
            round,
            source,
            program,
            function,
            event: invocation.event,
            turn: Some(invocation.turn),
            tx: ResponseSender(response_tx),
            rx: request_rx,
            frame_waiter,
            ticket,
            token,
            crop: None,
            effects: Vec::new(),
            calls: Vec::new(),
            cancel,
            exclusive,
            finished: None,
            cancelled: None,
            started_us: now,
            deadline_us,
            detach_at_us: None,
            detached: false,
            fenced: false,
        });
    }

    fn serve(&mut self, index: usize, host: &mut Host, now: u64) {
        let mut requests = Vec::new();
        if let Some(running) = self.running.get_mut(index) {
            while let Ok(request) = running.rx.try_recv() {
                requests.push(request);
            }
        }
        for request in requests {
            self.handle(index, host, now, request);
        }
        // Poll a newly submitted crop immediately to arm the host wake. No
        // periodic polling or blocking wait is needed while the worker runs.
        if let (Some(running), Some(pool)) = (self.running.get_mut(index), self.pool.as_ref()) {
            running.poll_crop(pool, host, now);
        }
    }

    fn handle(&mut self, index: usize, host: &mut Host, now: u64, request: WorkerRequest) {
        let Some(running) = self.running.get_mut(index) else {
            return;
        };
        // A cancelled or timed-out invocation must not produce a new side
        // effect. The request may have been sent before the worker observed
        // the cancellation, so fence it here as well as in ProgramCtx::send.
        let accepting = running.cancelled.is_none()
            && running.deadline_us.is_none_or(|deadline| now < deadline);
        let request = match request {
            WorkerRequest::Program(request) => request,
            WorkerRequest::ChangeFrame { call } => {
                let frame = running.turn.as_mut()
                    .filter(|_| accepting)
                    .and_then(|turn| host.program_change_frame(running.round, turn, now));
                let generation = running.turn.as_ref().and_then(|turn| turn.evidence_generation());
                let _ = running.tx.send(ProgramResponse::Frame { call, frame, generation });
                return;
            }
            WorkerRequest::PublishCandidates { call, observation } => {
                let result = if !accepting {
                    Err("the program round is cancelled".to_owned())
                } else {
                    match running.turn.as_ref() {
                        Some(turn) if host.kernel().can_execute(turn) => host
                            .publish_program_candidates(
                                running.source,
                                running.round,
                                turn,
                                observation,
                                now,
                            ),
                        _ => Err("the round cannot execute".to_owned()),
                    }
                };
                let _ = running
                    .tx
                    .send(ProgramResponse::PublishCandidates { call, result });
                return;
            }
            WorkerRequest::StageAudio { audio, feed, captured_us, reply } => {
                let result = if !accepting {
                    Err("the program round is cancelled".to_owned())
                } else {
                    match running.turn.as_ref() {
                        Some(turn) if host.kernel().can_execute(turn) => host.stage_program_audio(
                            running.source,
                            running.program,
                            &running.function,
                            running.round,
                            turn,
                            &audio,
                            feed,
                            captured_us,
                            now,
                        ),
                        _ => Err("the round cannot execute".to_owned()),
                    }
                };
                let _ = reply.send(result);
                return;
            }
            WorkerRequest::VoiceIndication { indication, reply } => {
                let result = if !accepting {
                    Err("the program round is cancelled".to_owned())
                } else {
                    match running.turn.as_ref() {
                        Some(turn) if host.kernel().can_execute(turn) => {
                            host.program_voice_indication(running.source, turn, indication, now)
                        }
                        _ => Err("the round cannot execute".to_owned()),
                    }
                };
                let _ = reply.send(result);
                return;
            }
        };
        // Reading a frame taints every outbound side effect of this Program
        // turn. Frame-carrying requests already had their own gate below; plain
        // Call and ordinary Signal (including Kernel builtins) must pass the
        // same absolute-deadline, generation and change-sample gate before a
        // child, round or device intent can be created. An evidence-free turn
        // never enters this branch. Effect keeps its Stale settlement path.
        let evidence_guarded = matches!(
            &request,
            ProgramRequest::CallFrame { .. } | ProgramRequest::ForwardFrame { .. }
        ) || (matches!(
            &request,
            ProgramRequest::Call { .. } | ProgramRequest::Signal { .. }
        ) && running.turn.as_ref().is_some_and(crate::Turn::has_frame_evidence));
        let evidence_stale = accepting
            && evidence_guarded
            && running.turn.as_ref().is_some_and(|turn| {
                !host.program_evidence_live(running.round, turn, now)
            });
        match request {
            ProgramRequest::Effect { call, action } => {
                let op = action.builtin();
                let result = if !accepting {
                    Err("the program round is cancelled".to_owned())
                } else {
                    match running.turn.as_ref() {
                        Some(turn) => host
                            .kernel_mut()
                            .program_effect(turn, action, now)
                            .map_err(|error| format!("{error:?}")),
                        None => Err("the round is over".to_owned()),
                    }
                };
                if let Ok(stream) = &result {
                    // A successful change_frame read binds later inputs to the
                    // original scene, even if the worker kept the pixels.
                    if running.turn.as_ref().is_some_and(|turn| turn.evidence_us().is_some())
                        && host.change_sample_moved(running.round)
                    {
                        host.kernel_mut().expire_program_inputs(Some(*stream), now);
                    }
                    host.bridge_mut().track_program_effect(*stream, running.round);
                    running.effects.push((call, *stream));
                    if let Some(state) = host.rounds_mut().get_mut(running.round) {
                        state.ledger.queued += 1;
                        state.bind_effect_stream(*stream, call);
                    }
                    host.bus().emit(
                        now,
                        EventKind::EffectQueued,
                        Some(running.source),
                        Some(running.round.get()),
                        json!({"effect_id": call, "op": "program"}),
                    );
                } else if let Err(reason) = &result {
                    // No effect entered the device queue. Report the refusal
                    // without creating a device settlement or logging arguments.
                    host.bus().emit(
                        now,
                        EventKind::Other("intent.refused".to_owned()),
                        Some(running.source),
                        Some(running.round.get()),
                        json!({"seq": call, "op": op.name(), "reason": reason}),
                    );
                }
                let _ = running.tx.send(ProgramResponse::Effect { call, result });
            }
            ProgramRequest::Signal { call, name, payload } => {
                // Keep the sending turn alive through admission. Host broadcasts
                // may wait and coalesce, but a worker gets a final count here.
                let delivered = if evidence_stale {
                    // Refuse before subscriber lookup, builtin dispatch or any
                    // child round. Name and payload are not part of the audit.
                    host.bus().emit(
                        now,
                        EventKind::Other("intent.refused".to_owned()),
                        Some(running.source),
                        Some(running.round.get()),
                        json!({"seq": call, "op": "signal", "reason": STALE_FRAME_EVIDENCE}),
                    );
                    0
                } else if let Some(turn) = running.turn.as_ref().filter(|_| accepting) {
                    let model = host.model_configured();
                    let children = host.kernel_for_admission().program_signal(turn, &name, &payload, now, model);
                    let count = children.len();
                    for child in children {
                        host.dispatch_turn(child, None, now);
                    }
                    count
                } else {
                    0
                };
                let _ = running
                    .tx
                    .send(ProgramResponse::Signal { call, delivered });
            }
            ProgramRequest::ReceivedFrame { call } => {
                let frame = running.turn.as_ref()
                    .filter(|_| accepting)
                    .filter(|turn| host.program_evidence_live(running.round, turn, now))
                    .and_then(|turn| host.kernel().program_frame(turn, now))
                    .and_then(|(frame, roi)| self.delegated_crops.get(&frame, roi.unwrap_or(frame.geometry)));
                let _ = running.tx.send(ProgramResponse::Frame { call, frame, generation: None });
            }
            ProgramRequest::ReceivedTiles { call, plan } => {
                let tiles = running.turn.as_ref()
                    .filter(|_| accepting)
                    .filter(|turn| host.program_evidence_live(running.round, turn, now))
                    .and_then(|turn| host.kernel().program_frame(turn, now))
                    .and_then(|(frame, roi)| {
                        let authorized = roi.unwrap_or(frame.geometry);
                        plan.parts(authorized)?.map(|tile| {
                            if !authorized.contains(tile) { return None; }
                            self.delegated_crops.get(&frame, tile)
                        }).collect::<Option<Vec<_>>>()
                    });
                let _ = running.tx.send(ProgramResponse::Tiles { call, tiles });
            }
            ProgramRequest::Call { call, to, .. }
            | ProgramRequest::CallFrame { call, to, .. }
            | ProgramRequest::ForwardFrame { call, to, .. } => {
                if evidence_stale {
                    let op = match &request {
                        ProgramRequest::Call { .. } => "call",
                        ProgramRequest::CallFrame { .. } => "call_with_frame",
                        ProgramRequest::ForwardFrame { .. } => "forward_frame",
                        _ => unreachable!(),
                    };
                    // No callee is selected and no child or reply pending is
                    // created. Arguments, target and any frame never enter the
                    // audit record.
                    host.bus().emit(
                        now,
                        EventKind::Other("intent.refused".to_owned()),
                        Some(running.source),
                        Some(running.round.get()),
                        json!({"seq": call, "op": op, "reason": STALE_FRAME_EVIDENCE}),
                    );
                    let _ = running.tx.send(ProgramResponse::CallFailed {
                        call,
                        reason: STALE_FRAME_EVIDENCE.to_owned(),
                    });
                    return;
                }
                let model = host.model_configured();
                let outcome = running.turn.as_mut().filter(|_| accepting).and_then(|turn| {
                    // Require a pixel consumer registered by the host. A JSON
                    // program declaration alone cannot enable handle transfer.
                    if !matches!(&request, ProgramRequest::Call { .. }) {
                        let target = host.kernel().config(to)?.target.program.as_ref()?;
                        let managed = host.kernel().programs.get(&target.id)?.managed_roi;
                        if !managed && !host.programs().get(target.id)?.entries.iter().any(|entry|
                            entry.name == target.function && matches!(entry.body, Body::Thread(_)))
                        {
                            return None;
                        }
                    }
                    let args = match request {
                        ProgramRequest::Call { args, .. } => CallArgs::from(args),
                        ProgramRequest::CallFrame { args, pin, .. } => {
                            if pin.source != running.source || pin.round != running.round {
                                return None;
                            }
                            // A pin keeps the generation in which it was issued
                            // as well as its capture deadline and epoch. Once its
                            // evidence or the round's earliest generation moved
                            // it cannot be delegated, even after a fresh read.
                            if !host.program_evidence_live(running.round, turn, now)
                                || pin.frame.scene != host.scene().epoch
                                || pin.generation != Some(host.scene().generation)
                            {
                                return None;
                            }
                            let bounds = pin.frame.geometry;
                            let resource = host.kernel().program_frame_ref(turn, pin.frame)?;
                            let resource = if pin.explicit_roi { resource.restrict(bounds)? } else { resource };
                            CallArgs::from((args, resource))
                        }
                        ProgramRequest::ForwardFrame { args, roi, .. } => {
                            // Relaying cannot extend a delegated frame past
                            // its capture evidence deadline or into a new scene.
                            if !host.program_evidence_live(running.round, turn, now) {
                                return None;
                            }
                            host.kernel().program_frame(turn, now)?;
                            let resource = host.kernel().delegate_received(turn, roi)?;
                            CallArgs::from((args, resource))
                        }
                        _ => unreachable!(),
                    };
                    host.kernel_for_admission().call(turn, to, args, now, |_from, _to| true, || model)
                });
                match outcome {
                    Some((child, reply)) => {
                        let round = host.dispatch_turn(child, None, now);
                        running.calls.push((call, reply));
                        if let Some(state) = host.rounds().get(round) {
                            let _ = state;
                        }
                        let _ = running.tx.send(ProgramResponse::CallStarted { call });
                    }
                    None => {
                        let _ = running.tx.send(ProgramResponse::CallFailed {
                            call,
                            reason: "the call was refused".to_owned(),
                        });
                    }
                }
            }
            ProgramRequest::Reply { value } => {
                if accepting && let Some(turn) = running.turn.as_mut() {
                    host.kernel().reply(turn, value);
                }
            }
            ProgramRequest::Text { chunk } => {
                // Check before either copy becomes visible to readers. A
                // successful round with no published text still finishes Empty.
                if !accepting || !running.permits_text(host) {
                    return;
                }
                let source = format!("program:{}.{}", running.program, running.function);
                host.record_program_text(source, running.source, running.round, &chunk, now);
                if let Some(state) = host.rounds_mut().get_mut(running.round) {
                    state.text.push(chunk);
                }
            }
            ProgramRequest::Renew => {
                if !accepting {
                    return;
                }
                if !running.permits_renewal_request() {
                    host.bus().emit(
                        now,
                        EventKind::Other("intent.refused".to_owned()),
                        Some(running.source),
                        Some(running.round.get()),
                        json!({"op": "renew", "reason": "output.lifecycle does not allow renew"}),
                    );
                } else if let Some(state) = host.rounds_mut().get_mut(running.round) {
                    state.renew = true;
                }
            }
            ProgramRequest::Frame { call, roi, pin } => {
                // A frame read is a resource access like any effect. The host
                // checks live VIEW, the declared capture region, the current
                // scene generation, the declared age bound, and for a pin the
                // raw snapshot format before pixels are returned; only a fully
                // accepted read becomes round evidence.
                let round_id = running.round;
                let source = running.source;
                let read = FrameRead { call, roi, pin };
                if !running.waiting_for_frame(read) { return; }
                // A new synchronous read supersedes an abandoned crop.
                if let Some(pool) = &self.pool { running.cancel_crop(pool); }
                let access = running
                    .turn
                    .as_ref()
                    .filter(|_| accepting && !running.cancel.cancelled())
                    .and_then(|turn| host.program_latest_frame(round_id, source, turn, now, read, None));
                match access {
                    Some(FrameAccess::Ready { frame, until }) => running.answer_frame(host, read, Some((frame, until))),
                    Some(FrameAccess::Decode { source, region }) => {
                        let frames = host.frames.clone();
                        let generation = host.scene().generation;
                        let cancel = running.cancel.clone();
                        let token = PoolToken::from_source(move || cancel.cancelled());
                        let decode = move |token: PoolToken| {
                            if token.cancelled() { return None; }
                            let pixels = frames.crop(&source, region)?;
                            Some(DecodedRegion { source, generation, pixels })
                        };
                        if let Some(pool) = &self.pool
                            && let Ok(ticket) = pool.submit_short(decode, token)
                        {
                            running.crop = Some((read, ticket));
                        } else {
                            running.answer_frame(host, read, None);
                        }
                    }
                    None => running.answer_frame(host, read, None),
                }
            }
            ProgramRequest::Finish {
                renew,
                reply,
                error,
            } => {
                // The worker mirrors its request in Finish. Apply the same
                // fired output policy before either recording or using it.
                let renew = accepting && renew && running.permits_renewal_request();
                let public_error = error.as_deref().map(|reason| {
                    if accepting && running.permits_text(host) {
                        reason
                    } else {
                        "details withheld"
                    }
                });
                running.publish_result(host, public_error, now);
                if let Some(state) = host.rounds_mut().get_mut(running.round) {
                    state.renew |= renew;
                    if state.phase == Phase::Executing {
                        state.phase = Phase::Draining;
                    }
                }
                running.finished = Some(Finish {
                    renew,
                    reply,
                    error,
                });
            }
        }
    }

    /// Poll effects and calls of one invocation, and end it when it is done.
    fn advance(&mut self, index: usize, host: &mut Host, now: u64) -> bool {
        let Some(running) = self.running.get_mut(index) else {
            return true;
        };
        // Calls: poll the reply channel of every child round.
        let mut answers = Vec::new();
        running.calls.retain(|(call, reply)| {
            let poll = match running.turn.as_ref() {
                Some(turn) => reply.poll(host.kernel(), turn),
                None => Poll::Cancelled,
            };
            match poll {
                Poll::Pending => true,
                Poll::Returned(value) => {
                    answers.push(ProgramResponse::CallReturned { call: *call, value });
                    false
                }
                Poll::Cancelled => {
                    answers.push(ProgramResponse::CallFailed {
                        call: *call,
                        reason: "the call was cancelled".to_owned(),
                    });
                    false
                }
            }
        });
        for answer in answers {
            let _ = running.tx.send(answer);
        }
        // Cancellation.
        if running.cancelled.is_none() && running.cancel.cancelled() {
            running.cancelled = Some("cancelled".to_owned());
            let _ = running.tx.send(ProgramResponse::Cancelled);
            host.bus().emit(
                now,
                EventKind::ProgramCancelled,
                Some(running.source),
                Some(running.round.get()),
                json!({
                    "program": running.program,
                    "function": running.function,
                    "reason": "cancelled",
                    "exclusive": running.exclusive,
                }),
            );
        }
        // A deadline the host set for the whole invocation.
        if let Some(deadline) = running.deadline_us
            && now >= deadline
            && running.cancelled.is_none()
        {
            running.cancelled = Some("timeout".to_owned());
            let _ = running.tx.send(ProgramResponse::Cancelled);
            host.bus().emit(
                now,
                EventKind::ProgramCancelled,
                Some(running.source),
                Some(running.round.get()),
                json!({"program": running.program, "function": running.function, "reason": "timeout"}),
            );
        }
        // The pool token follows the round's cancellation; the timeout path
        // does not go through the round's token, so it is set here.
        if running.cancelled.is_some() {
            running.token.cancel();
            // The timeout path does not cancel the kernel slot; cancel the
            // round token so ProgramCtx::send/wait_for observe cancellation,
            // and fence every effect the host already accepted. Undispatched
            // effects are aborted (no device act), acts already at the device
            // have their unstarted request withdrawn and otherwise settle by
            // their own single receipt. Nothing is replayed.
            running.cancel.cancel();
            if !running.fenced {
                running.fenced = true;
                // The body can still be running. Remove incomplete text now
                // and keep any later successful Finish from restoring it.
                running.publish_result(host, Some("details withheld"), now);
                for index in 0..running.effects.len() {
                    let stream = running.effects[index].1;
                    if host.kernel().status(stream, 1) == Some(Status::Waiting) {
                        let _ = host.kernel_mut().abort_stream(stream, now);
                    }
                    host.bridge_mut().cancel_pending_for(stream);
                }
                host.bridge_mut().release_for(Some(running.round), now);
            }
            let deadline = *running
                .detach_at_us
                .get_or_insert(now.saturating_add(IN_PROCESS_CANCEL_GRACE_US));
            if now >= deadline
                && let (Some(ticket), Some(pool)) = (running.ticket, self.pool.as_ref())
                && pool.cancel_or_detach(ticket)
            {
                // An in-process thread cannot be killed. Stop waiting forever:
                // report the real limitation, fail the turn, and leave the
                // detached body without a kernel turn so it cannot produce a
                // new side effect (the cancelled turn refuses every one).
                running.ticket = None;
                running.detached = true;
                running.finished = Some(Finish {
                    renew: false,
                    reply: None,
                    error: Some(
                        "the in-process program did not return after cancellation; a thread cannot be preempted"
                            .to_owned(),
                    ),
                });
            }
        }
        // Has the task body left? The pool hands the terminal outcome out
        // once. Every terminal state means the body is gone, whether or not
        // it sent `Finish`.
        if let (Some(ticket), Some(pool)) = (running.ticket, self.pool.as_ref()) {
            match pool.poll_with_wake(ticket, Some(&host.stop.inner)) {
                Ok(Some(Outcome::Queued | Outcome::Running)) => {}
                Ok(Some(Outcome::Finished { .. })) => {
                    running.ticket = None;
                    // The task can finish between serve() and the first poll.
                    // Its ordered Finish is now queued but was not observed.
                    if running.finished.is_none() {
                        host.wake();
                    }
                }
                Ok(Some(Outcome::Panicked(message))) => {
                    running.ticket = None;
                    let error = format!("the program panicked: {message}");
                    running.finish_without_report(host, Some(error), now);
                }
                Ok(Some(Outcome::Cancelled)) => {
                    // Cancelled while queued: the body never ran and will
                    // never send `Finish`.
                    running.ticket = None;
                    if running.cancelled.is_none() {
                        running.cancelled = Some("cancelled before it ran".to_owned());
                    }
                    if running.finished.is_none() {
                        running.finish_without_report(host, None, now);
                    }
                }
                Ok(None) => {
                    // The ticket was retired: nothing more will come.
                    running.ticket = None;
                    if running.finished.is_none() {
                        let error = "the program task ended without a result".to_owned();
                        running.finish_without_report(host, Some(error), now);
                    }
                }
                Err(error) => {
                    // A ticket of another pool: a wiring error, never retried.
                    running.ticket = None;
                    let error = format!("the program ticket is not this pool's: {error}");
                    running.finish_without_report(host, Some(error), now);
                }
            }
        }
        // Finish can race the final pool bookkeeping. Retain the ticket
        // until its terminal result is consumed exactly once.
        let finished = running.finished.is_some() && running.ticket.is_none();
        let drained = running.effects.is_empty();
        if !finished || !drained {
            return false;
        }
        // The program returned and every effect it submitted has settled.
        let Some(running) = self.running.get_mut(index) else {
            return true;
        };
        let finish = running.finished.clone().expect("checked above");
        let cancelled = running.cancelled.clone();
        let turn = running.turn.take();
        let source = running.source;
        let round = running.round;
        let program = running.program;
        let function = running.function.clone();
        let exclusive = running.exclusive;
        let event = running.event;
        let duration_us = now.saturating_sub(running.started_us);
        let detached = running.detached;
        let outcome = match (turn, cancelled, finish.error.clone()) {
            (Some(turn), Some(reason), _) => {
                host.kernel_mut().fail(turn);
                let data = with_round_attribution(host, round, json!({"reason": reason}));
                host.bus().emit(
                    now,
                    EventKind::RoundAborted,
                    Some(source),
                    Some(round.get()),
                    data,
                );
                let mut finished = json!({
                    "program": program,
                    "function": function,
                    "event": event,
                    "status": "cancelled",
                    "confirmed": !detached,
                    "detached": detached,
                    "exclusive": exclusive,
                    "duration_us": duration_us,
                });
                if detached {
                    finished["limitation"] = json!(
                        "the in-process program did not return after cancellation; a thread cannot be preempted"
                    );
                }
                host.bus().emit(
                    now,
                    EventKind::ProgramFinished,
                    Some(source),
                    Some(round.get()),
                    finished,
                );
                let _ = host.bridge_mut().release_for(Some(round), now);
                host.forget_round(round);
                None
            }
            (Some(turn), None, Some(error)) => {
                // Drop an unanswered return address. A fabricated null would
                // mark the call successful and release dependent actions.
                host.kernel_mut().fail(turn);
                let data = with_round_attribution(host, round, json!({"reason": error}));
                host.bus().emit(
                    now,
                    EventKind::RoundAborted,
                    Some(source),
                    Some(round.get()),
                    data,
                );
                host.bus().emit(
                    now,
                    EventKind::ProgramFinished,
                    Some(source),
                    Some(round.get()),
                    json!({"program": program, "function": function, "status": "failed"}),
                );
                let _ = host.bridge_mut().release_for(Some(round), now);
                host.forget_round(round);
                None
            }
            (Some(mut turn), None, None) => {
                if let Some(reply) = &finish.reply {
                    host.kernel().reply(&mut turn, reply.clone());
                }
                let decision = if finish.renew {
                    Decision::Renew
                } else {
                    Decision::Silent
                };
                let outcome = host.kernel_mut().finish(turn, decision);
                let data = with_round_attribution(host, round, json!({"outcome": format!("{outcome:?}")}));
                host.bus().emit(
                    now,
                    EventKind::RoundFinished,
                    Some(source),
                    Some(round.get()),
                    data,
                );
                host.bus().emit(
                    now,
                    EventKind::ProgramFinished,
                    Some(source),
                    Some(round.get()),
                    json!({"program": program, "function": function, "status": "finished"}),
                );
                let _ = host.bridge_mut().release_for(Some(round), now);
                host.forget_round(round);
                Some(outcome)
            }
            (None, _, _) => None,
        };
        let _ = outcome;
        true
    }
}

impl ProgramRunner for InProcRunner {
    fn programs(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.specs.keys().copied().collect();
        // The host runs the Kernel Program lane itself.
        ids.push(crate::entries::KERNEL_ID);
        ids
    }

    fn poll(&mut self, host: &mut Host, now: u64) {
        for id in self.programs() {
            self.dequeue(host, id, now);
        }
        self.settle_host(host, now);
        // Effects the device bridge collected.
        for (stream, status, device) in host.bridge_mut().take_program_receipts() {
            host.settle_tool_stream(stream, status, now);
            for running in &mut self.running {
                if let Some(at) = running.effects.iter().position(|(_, s)| *s == stream) {
                    let (call, _) = running.effects.remove(at);
                    running.tx.settle_effect(call, status, device);
                    break;
                }
            }
        }
        let mut index = 0;
        while index < self.running.len() {
            self.serve(index, host, now);
            if self.advance(index, host, now) {
                let mut removed = self.running.remove(index);
                if let Some(pool) = &self.pool {
                    removed.cancel_crop(pool);
                }
            } else {
                index += 1;
            }
        }
    }

    fn cancel_all(&mut self, host: &mut Host, reason: &str) {
        for running in &mut self.running {
            running.token.cancel();
            if running.cancelled.is_none() {
                running.cancelled = Some(reason.to_owned());
                running.detach_at_us = Some(host.now().saturating_add(IN_PROCESS_CANCEL_GRACE_US));
                let _ = running.tx.send(ProgramResponse::Cancelled);
                host.bus().emit(
                    host.now(),
                    EventKind::ProgramCancelled,
                    Some(running.source),
                    Some(running.round.get()),
                    json!({"program": running.program, "function": running.function, "reason": reason}),
                );
            }
        }
        // A host built-in holds a kernel stream: abort it so the next step can
        // collect its turn.
        let now = host.now();
        for running in &mut self.host_running {
            if !running.cancelled {
                running.cancelled = true;
                let _ = host.kernel_mut().abort_stream(running.stream, now);
                host.bus().emit(
                    now,
                    EventKind::ProgramCancelled,
                    Some(running.source),
                    Some(running.round.get()),
                    json!({"program": running.program, "function": running.function, "reason": reason}),
                );
            }
        }
    }

    fn busy(&self) -> bool {
        !self.running.is_empty() || !self.host_running.is_empty()
    }

    fn next_deadline_us(&self) -> Option<u64> {
        self.running.iter().filter_map(|running| match running.cancelled {
            // Only a live pool ticket needs a detach timer. An invocation
            // waiting solely for a device receipt must not mask other timers.
            Some(_) if running.ticket.is_none() => None,
            Some(_) => running.detach_at_us.or(running.deadline_us),
            None => running.deadline_us,
        }).min()
    }

    fn shutdown(&mut self, host: &mut Host) {
        self.cancel_all(host, "shutdown");
        // The pool stops with the host: nothing new is accepted, what waits is
        // cancelled, what runs has its token set, and the workers are joined
        // within the grace. A task that ignores its token is left detached.
        if let Some(pool) = &self.pool {
            pool.cancel_all();
            pool.shutdown();
        }
    }

    fn pool_metrics(&self) -> Option<crate::pool::Metrics> {
        InProcRunner::pool_metrics(self)
    }
}

/// Programs that run out of process, through `managed::Deployer`.
///
/// The deployer owns its turns: it dequeues with `next`, answers with `pump`
/// and finishes each call itself, so the host only drives it and reports what
/// it says.
#[cfg(windows)]
pub struct ManagedRunner {
    deployer: crate::managed::Deployer,
}

#[cfg(windows)]
impl ManagedRunner {
    pub fn new(deployer: crate::managed::Deployer) -> Self {
        Self { deployer }
    }

    pub fn deployer(&self) -> &crate::managed::Deployer {
        &self.deployer
    }

    pub fn deployer_mut(&mut self) -> &mut crate::managed::Deployer {
        &mut self.deployer
    }

    /// Everything the deployer reported since the last pump. Whoever owns the
    /// deployer pumps it once per step and settles every report itself: a
    /// report taken here would otherwise be invisible to that owner.
    pub fn pump(&mut self, host: &mut Host) -> Vec<crate::managed::Report> {
        self.deployer.pump_host(host)
    }
}

#[cfg(windows)]
impl ProgramRunner for ManagedRunner {
    fn programs(&self) -> Vec<u64> {
        self.deployer
            .versions()
            .iter()
            .map(|status| status.id.0)
            .collect()
    }

    fn poll(&mut self, host: &mut Host, now: u64) {
        let mut cancelled = Vec::new();
        let call = self.deployer.next_from_host_checked(host, now, |id, event, error| {
            cancelled.push((id.0, event, error));
        });
        for (program, event, error) in cancelled {
            let Some(error) = error else {
                host.cancel_queued(program, event, now);
                continue;
            };
            let round = host.take_queued(program, event);
            let reason = format!("exclusive instance unavailable: {error}");
            host.bus().emit(
                now, EventKind::ProgramCancelled, None, round.map(RoundId::get),
                json!({"program": program, "event": event, "reason": reason}),
            );
            if let Some(round) = round {
                host.forget_exclusive_pending(round);
                host.abort_round_without_turn(round, &reason, now);
            }
        }
        if let Some(call) = call {
            let program = self.deployer.call_version(call).map(|id| id.0);
            let round = program.zip(self.deployer.last_event())
                .and_then(|(id, event)| host.take_queued(id, event));
            if let Some(round) = round {
                host.forget_exclusive_pending(round);
            }
            host.bus().emit(
                now,
                EventKind::ProgramStarted,
                None,
                round.map(RoundId::get),
                json!({"program": program, "call": call.0}),
            );
        }
        // The deployer's reports are not taken here. A runner that owns the
        // deployer pumps it once per step and settles every report itself;
        // pumping here as well would take the report of a call that finished
        // inside this step, and that caller would never see it.
    }

    fn cancel_all(&mut self, host: &mut Host, _reason: &str) {
        for status in self.deployer.versions() {
            if self.deployer.hard_stop(host.kernel_mut(), status.id) {
                host.bus().emit(
                    host.now(),
                    EventKind::ProgramCancelled,
                    None,
                    None,
                    json!({"program": status.id.0, "reason": "estop"}),
                );
            }
        }
    }

    fn busy(&self) -> bool {
        self.deployer
            .versions()
            .iter()
            .any(|status| status.inflight > 0)
    }

    fn shutdown(&mut self, host: &mut Host) {
        self.deployer.shutdown(host.kernel_mut());
    }
}

/// The body of a Kernel Program round: the host runs one builtin on the
/// invocation's own turn, which the kernel only accepts once the lane has
/// released it through `next_program`.
pub fn kernel_body() -> HostFn {
    Arc::new(|host: &mut Host, call: HostCall| {
        let function = call.function.clone();
        match host.kernel_mut().invoke_kernel(call.turn, call.now) {
            Ok(stream) => HostResult::Stream {
                stream,
                reply: Some(json!({"builtin": function})),
            },
            Err(turn) => {
                let reason = match turn.target() {
                    crate::triggers::Target::Kernel(entry)
                        if turn.config().is_some_and(|c| !entry.allowed_output(&c.output.actions)) =>
                    {
                        format!("output.actions does not allow `{function}` in this round")
                    }
                    _ => format!("the arguments of `{function}` are not acceptable"),
                };
                HostResult::Failed { turn, reason }
            }
        }
    })
}

/// Bind a program registry to the kernel: install every revision and export
/// its entries. Must run before any Trigger binds to a revision.
pub fn install(host: &mut Host, registry: &ProgramRegistry) -> Vec<u64> {
    let mut installed = Vec::new();
    for spec in registry.specs.values() {
        if !host.kernel_mut().install_program_versioned(spec.id, spec.version, spec.limits) {
            continue;
        }
        for entry in &spec.entries {
            host.kernel_mut().export(
                spec.id,
                &entry.name,
                Entry {
                    access: entry.access,
                    default: entry.default,
                    rights: entry.rights,
                },
            );
        }
        installed.push(spec.id);
    }
    installed
}

#[cfg(all(test, windows, feature = "browser-host"))]
#[test]
fn managed_decode_is_scoped_to_the_exact_publication() {
    let store = FrameStore::new();
    let roi = Roi::new(4, 8, 8, 8).unwrap();
    let frame = Arc::new(StoredFrame {
        id: 1, width: 8, height: 8,
        pixels: crate::media::codec::encode_jpeg(&[17; 256], 8, 8, 90).unwrap(),
        encoded: true, captured_us: 2, sequence: 3, scene: 4, geometry: roi,
    });
    store.publish(frame.clone());
    let first = store.managed_pixels(frame.clone(), roi).unwrap();
    assert!(!first.encoded);
    assert_eq!(first.pixels.len(), 256);
    assert!(Arc::ptr_eq(&first, &store.managed_pixels(frame.clone(), roi).unwrap()));
    assert!(store.managed_pixels(frame.clone(), Roi::new(4, 8, 1, 1).unwrap()).is_none());
    let next = Arc::new((*frame).clone());
    store.publish(next.clone());
    let second = store.managed_pixels(next.clone(), roi).unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    store.managed_pixels(frame, roi).unwrap();
    assert!(Arc::ptr_eq(&second, &store.managed_pixels(next, roi).unwrap()));
}

#[cfg(all(test, feature = "browser-host"))]
#[test]
fn encoded_crop_rechecks_authority_age_and_publication_after_worker_wait() {
    use crate::{
        Ring,
        contract::{TriggerConfig, config::{ExternalSpec, Policy as QueuePolicy, ProgramRef,
            RenewMode, SourceKind, TargetKind}},
        host::{HostDeps, ManualClock, config::HostConfig, testing::RecordingDevice},
        triggers::Event,
    };
    use std::sync::mpsc::sync_channel;

    let start = 10_000_000;
    let area = Roi::new(0, 0, 32, 32).unwrap();
    let inside = Roi::new(1, 2, 8, 9).unwrap();
    let jpeg = crate::media::codec::encode_jpeg(&[70; 32 * 32 * 4], 32, 32, 80).unwrap();
    for change in ["none", "revoke", "expire", "replace", "scene", "cancel", "full", "broken", "timeout"] {
        let clock = Arc::new(ManualClock::new(start));
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.clock = clock.clone();
        let (send, received) = sync_channel(0);
        let (reported, waiting) = channel();
        let limits = Limits {
            concurrency: 1.try_into().unwrap(),
            pending_per_trigger: 1.try_into().unwrap(),
            default: Policy::Ordered,
            rights: Rights::ALL,
        };
        deps.programs.install(ProgramSpec::new(41, limits).entry(EntrySpec {
            name: "read".into(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let first = ctx.frame_roi(inside);
                let same = first.as_ref().is_some_and(|read| {
                    ctx.frame_roi(inside).is_some_and(|again| again.pixels == read.pixels)
                });
                let pinned = first.is_some() && ctx.pin_frame(Some(inside)).is_some();
                if change == "timeout" { reported.send(()).unwrap(); }
                let _ = send.send((first, same, pinned));
                Ok(())
            })),
        }));
        let mut config = HostConfig::default();
        if change == "timeout" { config.programs.call_timeout_ms = 250; }
        let mut host = Host::new(config, deps);
        let deadline = Instant::now() + Duration::from_secs(10);
        let step = |host: &mut Host| {
            assert!(Instant::now() < deadline, "host stalled during {change}");
            host.step(clock.now());
            std::thread::yield_now();
        };
        while !host.scene.observed { step(&mut host); }
        let mut trigger = TriggerConfig::default();
        trigger.source.kind = SourceKind::External;
        trigger.source.external = Some(ExternalSpec { channel: "probe".into() });
        trigger.target.kind = TargetKind::Program;
        trigger.target.program = Some(ProgramRef { id: 41, version: None, function: "read".into() });
        trigger.target.policy = QueuePolicy::Ordered;
        trigger.lifecycle.renew_mode = RenewMode::Auto;
        trigger.limits.expires_at_us = Some(u64::MAX / 2);
        let reader = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), start).unwrap();
        let frame = Arc::new(StoredFrame {
            id: 1, width: 32, height: 32, encoded: true,
            pixels: if change == "broken" { vec![0; 8] } else { jpeg.clone() },
            captured_us: start, sequence: 1, scene: host.scene.epoch, geometry: area,
        });
        host.frames.publish_in_scene(frame.clone(), host.scene.generation);

        // Occupy the resident short worker before dispatch. The invocation
        // must queue its decode and leave the host free to apply changes.
        let runner = InProcRunner::new(&host.programs, host.frames.clone(), 1);
        let (started, active) = channel();
        let (release, blocked) = channel::<()>();
        runner.pool.as_ref().unwrap().submit_short(move |_| {
            started.send(()).unwrap();
            let _ = blocked.recv_timeout(Duration::from_secs(10));
        }, PoolToken::new()).unwrap();
        active.recv_timeout(Duration::from_secs(5)).unwrap();
        if change == "full" {
            runner.pool.as_ref().unwrap().submit_short(|_| (), PoolToken::new()).unwrap();
        }
        host.runners[0] = Box::new(runner);
        assert_eq!(host.deliver(Event::ExternalChannel { channel: "probe".into() }, start), 1);
        while host.program_pool_metrics().unwrap().short_queued == 0 { step(&mut host); }
        assert!(host.rounds().iter().all(|round| round.evidence_us.is_none()));
        match change {
            "revoke" => { host.kernel_mut().revoke(None, reader, Rights::VIEW, |_, _, _| true); }
            "expire" => clock.set(start + 1_000_000),
            "replace" => host.frames.publish_in_scene(Arc::new((*frame).clone()), host.scene.generation),
            "scene" => {
                host.scene.generation += 1;
                host.frames.publish_in_scene(frame.clone(), host.scene.generation);
            }
            "cancel" => host.estop("cancel pending crop"),
            _ => {}
        }
        let mut hold = Some(release);
        if change != "full" { drop(hold.take()); }
        let (result, same, pinned) = if change == "timeout" {
            // Keep the host clock still. Both short tasks finish, but the
            // program's wall-clock wait expires before the next host step.
            while host.program_pool_metrics().unwrap().finished < 2 {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            waiting.recv_timeout(Duration::from_secs(2)).unwrap();
            step(&mut host);
            received.recv_timeout(Duration::from_secs(2)).unwrap()
        } else {
            loop {
                step(&mut host);
                if let Ok(result) = received.try_recv() { break result; }
            }
        };
        drop(hold);
        assert_eq!(result.as_ref().map(|f| f.geometry), (change == "none").then_some(inside), "{change}");
        assert_eq!(same, change == "none");
        assert!(!pinned, "even a cache hit cannot pin an encoded publication");
        if change == "none" {
            // Blocker, program body and one decode. A repeat is a cache hit.
            assert_eq!(host.program_pool_metrics().unwrap().submitted, 3);
        }
        if change != "none" {
            assert!(host.rounds().iter().all(|round| round.evidence_us.is_none()
                && round.evidence_deadline_us.is_none() && round.evidence_generation.is_none()), "{change}");
        }
        host.shutdown();
    }
}

#[cfg(all(test, feature = "browser-host"))]
#[test]
fn encoded_crop_timeout_does_not_poison_the_next_fresh_frame() {
    use crate::{
        Ring,
        contract::{TriggerConfig, config::{ExternalSpec, Policy as QueuePolicy, ProgramRef,
            RenewMode, SourceKind, TargetKind}},
        host::{HostDeps, ManualClock, config::HostConfig, testing::RecordingDevice},
        triggers::Event,
    };
    use std::sync::Mutex;

    let start = 20_000_000;
    let clock = Arc::new(ManualClock::new(start));
    let results = Arc::new(Mutex::new(Vec::<(Option<StoredFrame>, Option<StoredFrame>)>::new()));
    let body_results = results.clone();
    let (timed_out, timed_out_rx) = channel();
    let (continue_read, continue_rx) = channel();
    let continue_rx = Arc::new(Mutex::new(continue_rx));
    let body_continue = continue_rx.clone();
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.clock = clock.clone();
    deps.programs.install(
        ProgramSpec::new(
            41,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "read".into(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let inside = Roi::new(1, 2, 8, 9).unwrap();
                let first = ctx.frame_roi(inside);
                timed_out.send(first.is_none()).unwrap();
                body_continue.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                let second = ctx.frame_roi(inside);
                body_results.lock().unwrap().push((first, second));
                ctx.reply(json!({"ok": true}));
                Ok(())
            })),
        }),
    );
    let mut config = HostConfig::default();
    config.programs.call_timeout_ms = 250;
    let mut host = Host::new(config, deps);
    let deadline = Instant::now() + Duration::from_secs(10);
    let step = |host: &mut Host| {
        assert!(Instant::now() < deadline, "host stalled during frame timeout recovery");
        host.step(clock.now());
        std::thread::yield_now();
    };
    while !host.scene.observed {
        step(&mut host);
    }

    let area = Roi::new(0, 0, 32, 32).unwrap();
    let inside = Roi::new(1, 2, 8, 9).unwrap();
    let jpeg = crate::media::codec::encode_jpeg(&[70; 32 * 32 * 4], 32, 32, 80).unwrap();
    let mut trigger = TriggerConfig::default();
    trigger.source.kind = SourceKind::External;
    trigger.source.external = Some(ExternalSpec { channel: "probe".into() });
    trigger.target.kind = TargetKind::Program;
    trigger.target.program = Some(ProgramRef { id: 41, version: None, function: "read".into() });
    trigger.target.policy = QueuePolicy::Ordered;
    trigger.lifecycle.renew_mode = RenewMode::Auto;
    trigger.limits.expires_at_us = Some(u64::MAX / 2);
    let reader = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), start).unwrap();
    let first = Arc::new(StoredFrame {
        id: 1, width: 32, height: 32, encoded: true, pixels: jpeg.clone(),
        captured_us: start, sequence: 1, scene: host.scene.epoch, geometry: area,
    });
    host.frames.publish_in_scene(first, host.scene.generation);

    let runner = InProcRunner::new(&host.programs, host.frames.clone(), 1);
    let (started, active) = channel();
    let (release, blocked) = channel::<()>();
    runner.pool.as_ref().unwrap().submit_short(move |_| {
        started.send(()).unwrap();
        let _ = blocked.recv_timeout(Duration::from_secs(10));
    }, PoolToken::new()).unwrap();
    active.recv_timeout(Duration::from_secs(5)).unwrap();
    host.runners[0] = Box::new(runner);

    assert_eq!(host.deliver(Event::ExternalChannel { channel: "probe".into() }, start), 1);
    while host.program_pool_metrics().unwrap().short_queued == 0 {
        step(&mut host);
    }
    assert!(timed_out_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    step(&mut host);
    let now = start + 1_000;
    clock.set(now);
    // Keep the recovery assertion independent of codec cold-start time. The
    // first read exercises the queued encoded crop, while the fresh publication
    // proves a timed-out read does not poison a subsequent direct read.
    let fresh = Arc::new(StoredFrame {
        id: 2, width: 32, height: 32, encoded: false, pixels: vec![70; 32 * 32 * 4],
        captured_us: now, sequence: 2, scene: host.scene.epoch, geometry: area,
    });
    host.frames.publish_in_scene(fresh, host.scene.generation);
    continue_read.send(()).unwrap();
    while results.lock().unwrap().is_empty() {
        step(&mut host);
    }
    let results = results.lock().unwrap();
    assert!(results[0].0.is_none());
    assert_eq!(results[0].1.as_ref().map(|frame| (frame.sequence, frame.geometry)),
        Some((2, inside)));
    assert!(host.kernel().permits(reader, Rights::VIEW));
    release.send(()).unwrap();
    host.shutdown();
}


