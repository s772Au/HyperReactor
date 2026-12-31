//! Host test facilities: a recording device that answers from a script, a
//! recording output sink and a synthetic frame source.
//!
//! Nothing here touches a browser, a network or a model. The device keeps
//! every request it was given, answers acts and captures from a script, can
//! hold an act back so that a test decides when it starts, and settles held
//! work the way the adapter protocol says a real adapter does on `cancel`,
//! `estop` and close (`docs/ADAPTER-PROTOCOL.md` sections 6 and 7).
use crate::{
    adapter::{
        self, ActReply, ActStatus, Caps, CaptureReply, Device, DeviceMessage, DeviceRequest,
        Failure, Frame, Response, ResponseBody, Ticket,
    },
    host::device_bridge::OutputSink,
    media::frame::StoredFrame,
    roi::Roi,
};
use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Default scene of a recording device: a foreground, visible https page.
pub fn scene(url: &str, epoch: u64, revision: u64) -> adapter::SceneInfo {
    adapter::SceneInfo {
        url: url.to_owned(),
        title: "Recording".to_owned(),
        foreground: true,
        visible: true,
        viewport: adapter::Viewport {
            w: 800,
            h: 600,
            dpr: 1.0,
        },
        epoch,
        revision,
    }
}

/// What the device answers to an `act`.
#[derive(Debug, Clone, PartialEq)]
pub struct ActScript {
    pub status: ActStatus,
    pub detail: String,
    pub code: Option<String>,
}

impl ActScript {
    pub fn applied() -> Self {
        Self {
            status: ActStatus::Applied,
            detail: String::new(),
            code: None,
        }
    }

    pub fn rejected(detail: &str) -> Self {
        Self {
            status: ActStatus::Rejected,
            detail: detail.to_owned(),
            code: Some("rejected".to_owned()),
        }
    }

    pub fn uncertain(detail: &str) -> Self {
        Self {
            status: ActStatus::Uncertain,
            detail: detail.to_owned(),
            code: Some("uncertain".to_owned()),
        }
    }
}

#[derive(Debug)]
struct Held {
    ticket: Ticket,
    request: DeviceRequest,
    sent_us: u64,
    started: bool,
}

#[derive(Debug, Default)]
struct State {
    next_ticket: u64,
    requests: Vec<(Ticket, DeviceRequest, u64)>,
    held: Vec<Held>,
    messages: VecDeque<DeviceMessage>,
    script: VecDeque<ActScript>,
    scene: Option<adapter::SceneInfo>,
    caps: Caps,
    hold_acts: bool,
    frames: SyntheticFrames,
    estops: Vec<String>,
    cancels: Vec<Vec<Ticket>>,
    closed: bool,
    started_us: u64,
    /// Items a scripted `candidates` reply carries. The reply's scene
    /// metadata is derived from `scene` so a test drives the same protocol
    /// shape a real adapter sends.
    candidate_items: Vec<adapter::Candidate>,
    /// When false a candidates reply is the legacy `items`-only shape (no
    /// epoch/revision/capture/viewport metadata), so fail-closed handling can
    /// be tested.
    candidate_metadata: bool,
    /// Hold candidates requests until answered explicitly, to script late and
    /// out-of-order replies.
    hold_candidates: bool,
    /// Scripted `capture` replies (a real JPEG of the requested view). When
    /// empty the synthetic frame generator answers.
    capture_replies: VecDeque<adapter::CaptureReply>,
    /// How many times the host drained the device.
    polls: u64,
}

/// A device that records every request and answers from a script.
#[derive(Debug)]
pub struct RecordingDevice {
    state: Mutex<State>,
}

impl Default for RecordingDevice {
    fn default() -> Self {
        Self::new(scene("https://example.com/app", 1, 1))
    }
}

impl RecordingDevice {
    pub fn new(scene: adapter::SceneInfo) -> Self {
        let state = State {
            scene: Some(scene),
            frames: SyntheticFrames::new(64, 48),
            candidate_metadata: true,
            ..State::default()
        };
        Self {
            state: Mutex::new(state),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Declare the operations reported by this fixture's device handshake.
    pub fn with_ops(self, ops: &[&str]) -> Self {
        self.lock().caps.ops = ops.iter().map(|op| (*op).to_owned()).collect();
        self
    }

    /// Queue the replies of the next acts, in order.
    pub fn script(&self, replies: impl IntoIterator<Item = ActScript>) {
        self.lock().script.extend(replies);
    }

    /// Queue one unsolicited message (event, estop, log).
    pub fn push(&self, message: DeviceMessage) {
        self.lock().messages.push_back(message);
    }

    /// Hold every act back until [`RecordingDevice::start_acts`] is called, so
    /// that a test can cancel or stop an act that has not started.
    pub fn hold_acts(&self, hold: bool) {
        self.lock().hold_acts = hold;
    }

    /// Start and answer every held act with the scripted reply.
    pub fn start_acts(&self) {
        let mut state = self.lock();
        let held = std::mem::take(&mut state.held);
        for item in held {
            state.answer(item, true);
        }
    }

    /// Tickets of the acts this device is holding, in arrival order.
    ///
    /// A test that wants receipts out of arrival order asks for these, picks
    /// the one it means by the request it holds, and answers it by ticket.
    pub fn held_tickets(&self) -> Vec<Ticket> {
        self.lock()
            .held
            .iter()
            .filter(|item| matches!(item.request, DeviceRequest::Act(_)))
            .map(|item| item.ticket)
            .collect()
    }

    /// Tickets of every held request (acts, candidates, ...), in arrival order.
    pub fn held_request_tickets(&self) -> Vec<Ticket> {
        self.lock().held.iter().map(|item| item.ticket).collect()
    }

    /// Mark one held act as started without answering it yet.
    ///
    /// A started act is already on the device: `cancel` and `estop` cannot
    /// withdraw it, and its receipt is owed. Returns `false` when the ticket
    /// is not a held act. The act is still answered by [`answer_held`] or a
    /// later [`start_acts`].
    ///
    /// [`answer_held`]: RecordingDevice::answer_held
    pub fn start_held(&self, ticket: Ticket) -> bool {
        let mut state = self.lock();
        let Some(item) = state
            .held
            .iter_mut()
            .find(|item| item.ticket == ticket && matches!(item.request, DeviceRequest::Act(_)))
        else {
            return false;
        };
        item.started = true;
        true
    }

    /// Answer one held act with an explicit reply, in whatever order the test
    /// chooses. The act counts as started. Returns `false` when the ticket is
    /// not a held act.
    pub fn answer_held(&self, ticket: Ticket, script: ActScript) -> bool {
        let mut state = self.lock();
        let Some(index) = state
            .held
            .iter()
            .position(|item| item.ticket == ticket && matches!(item.request, DeviceRequest::Act(_)))
        else {
            return false;
        };
        let mut item = state.held.remove(index);
        item.started = true;
        state.script.push_front(script);
        state.answer(item, true);
        true
    }

    /// Replace the scene the device reports.
    pub fn set_scene(&self, scene: adapter::SceneInfo) {
        self.lock().scene = Some(scene);
    }

    /// Set the items returned for every `candidates` request. The reply's
    /// epoch/revision/viewport/ROI metadata follows `scene` and the request.
    pub fn set_candidate_items(&self, items: Vec<adapter::Candidate>) {
        self.lock().candidate_items = items;
    }

    /// Make `candidates` replies the legacy metadata-less shape when false.
    pub fn set_candidate_metadata(&self, present: bool) {
        self.lock().candidate_metadata = present;
    }

    /// Hold `candidates` requests until `answer_request` answers one, to
    /// script timeout, late and out-of-order replies.
    pub fn hold_candidates(&self, hold: bool) {
        self.lock().hold_candidates = hold;
    }

    /// Queue one scripted `capture` reply for the next capture request.
    pub fn script_capture(&self, reply: adapter::CaptureReply) {
        self.lock().capture_replies.push_back(reply);
    }

    /// Answer one held request (of any kind) by ticket, at the current time.
    /// The reply is built from the device's current scene/items, like a real
    /// device that answers when it gets to the request.
    pub fn answer_request(&self, ticket: Ticket) -> bool {
        let mut state = self.lock();
        let Some(index) = state.held.iter().position(|item| item.ticket == ticket) else {
            return false;
        };
        let mut item = state.held.remove(index);
        item.started = true;
        state.answer(item, true);
        true
    }

    /// Frames the device synthesizes for `capture` replies.
    pub fn set_frames(&self, frames: SyntheticFrames) {
        self.lock().frames = frames;
    }

    /// Microseconds the device reports as the start of an effect.
    pub fn set_started_us(&self, started_us: u64) {
        self.lock().started_us = started_us;
    }

    /// Every request the host made, in order.
    pub fn requests(&self) -> Vec<(Ticket, DeviceRequest, u64)> {
        self.lock().requests.clone()
    }

    /// The `act` requests the host made, in order.
    pub fn acts(&self) -> Vec<adapter::ActRequest> {
        self.lock()
            .requests
            .iter()
            .filter_map(|(_, request, _)| match request {
                DeviceRequest::Act(act) => Some(act.clone()),
                _ => None,
            })
            .collect()
    }

    /// Every reason the host sent an emergency stop with.
    pub fn estops(&self) -> Vec<String> {
        self.lock().estops.clone()
    }

    /// Every `cancel` the host sent.
    pub fn cancels(&self) -> Vec<Vec<Ticket>> {
        self.lock().cancels.clone()
    }

    /// How many times the device was drained.
    pub fn polls(&self) -> u64 {
        self.lock().polls
    }

    /// Requests that have not been answered yet.
    pub fn held(&self) -> usize {
        self.lock().held.len()
    }

    /// Settle everything as the adapter does when its stream ends: requests
    /// that never started are `rejected`, requests that started are
    /// `uncertain`. Nothing is replayed.
    pub fn close(&self, reason: &str) {
        let mut state = self.lock();
        let held = std::mem::take(&mut state.held);
        for item in held {
            let started = item.started;
            state.answer_closed(item, started);
        }
        state.closed = true;
        state
            .messages
            .push_back(DeviceMessage::Closed {
                reason: reason.to_owned(),
            });
    }

    fn ticket(state: &mut State) -> Ticket {
        state.next_ticket += 1;
        Ticket::new(state.next_ticket)
    }
}

impl State {
    fn answer(&mut self, item: Held, started: bool) {
        // The script describes `act` replies only: a `scene`, `capture` or
        // `release` request must not consume it.
        let script = if matches!(item.request, DeviceRequest::Act(_)) {
            self.script.pop_front().unwrap_or_else(ActScript::applied)
        } else {
            ActScript::applied()
        };
        let body = match item.request {
            DeviceRequest::Act(_) => {
                let status = if started { script.status } else { ActStatus::Rejected };
                let code = if started {
                    script.code.clone()
                } else {
                    Some("cancelled".to_owned())
                };
                let detail = if started {
                    script.detail.clone()
                } else {
                    "cancelled before it started".to_owned()
                };
                ResponseBody::Act(ActReply {
                    status,
                    detail,
                    code,
                    started_us: self.started_us.max(item.sent_us),
                    finished_us: self.started_us.max(item.sent_us),
                })
            }
            DeviceRequest::Scene => match &self.scene {
                Some(scene) => ResponseBody::Scene(scene.clone()),
                None => ResponseBody::Failed(Failure {
                    code: "internal".to_owned(),
                    message: "no scene".to_owned(),
                }),
            },
            DeviceRequest::Capture(request) => {
                if let Some(scripted) = self.capture_replies.pop_front() {
                    ResponseBody::Capture(scripted)
                } else {
                    let (frame, captured_us) = self.frames.next(request.roi);
                    ResponseBody::Capture(CaptureReply {
                        frame,
                        // The recording device reports no geometry of its own: the
                        // host uses the region it asked for.
                        geometry: None,
                        started_us: captured_us,
                        finished_us: captured_us,
                    })
                }
            }
            DeviceRequest::Candidates { roi } => {
                let metadata = if self.candidate_metadata {
                    let scene = self.scene.clone().unwrap_or_else(|| scene("", 0, 0));
                    let viewport = scene.viewport;
                    let clip = roi.unwrap_or(adapter::Rect {
                        x: 0,
                        y: 0,
                        width: viewport.w,
                        height: viewport.h,
                    });
                    Some(adapter::CandidateScene {
                        epoch: scene.epoch,
                        revision: scene.revision,
                        captured_us: item.sent_us,
                        viewport,
                        roi: Some(clip),
                    })
                } else {
                    None
                };
                ResponseBody::Candidates(adapter::CandidateReply {
                    items: self.candidate_items.clone(),
                    scene: metadata,
                })
            }
            DeviceRequest::Release(_) => ResponseBody::Release(Vec::new()),
            DeviceRequest::Eval { .. } => ResponseBody::Eval(serde_json::Value::Null),
        };
        self.messages.push_back(DeviceMessage::Response(Response {
            ticket: item.ticket,
            sent_us: item.sent_us,
            body,
        }));
    }

    fn answer_closed(&mut self, item: Held, started: bool) {
        let body = match item.request {
            DeviceRequest::Act(_) => ResponseBody::Act(ActReply {
                status: if started {
                    ActStatus::Uncertain
                } else {
                    ActStatus::Rejected
                },
                detail: "device closed".to_owned(),
                code: Some("device_closed".to_owned()),
                started_us: self.started_us.max(item.sent_us),
                finished_us: self.started_us.max(item.sent_us),
            }),
            other => {
                self.answer(
                    Held {
                        ticket: item.ticket,
                        request: other,
                        sent_us: item.sent_us,
                        started: false,
                    },
                    false,
                );
                return;
            }
        };
        self.messages.push_back(DeviceMessage::Response(Response {
            ticket: item.ticket,
            sent_us: item.sent_us,
            body,
        }));
    }

    /// An emergency stop settles an act that never started as `rejected` and
    /// an act that had started as `uncertain`; neither is ever replayed.
    fn answer_estop(&mut self, item: Held, started: bool) {
        let body = ResponseBody::Act(ActReply {
            status: if started {
                ActStatus::Uncertain
            } else {
                ActStatus::Rejected
            },
            detail: "estop".to_owned(),
            code: Some("estop".to_owned()),
            started_us: self.started_us.max(item.sent_us),
            finished_us: self.started_us.max(item.sent_us),
        });
        self.messages.push_back(DeviceMessage::Response(Response {
            ticket: item.ticket,
            sent_us: item.sent_us,
            body,
        }));
    }
}

impl Device for RecordingDevice {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        let mut state = self.lock();
        let ticket = Self::ticket(&mut state);
        state.requests.push((ticket, request.clone(), now_us));
        if state.closed {
            // A request made after the device closed is refused at once.
            let body = match request {
                DeviceRequest::Act(_) => ResponseBody::Act(ActReply {
                    status: ActStatus::Rejected,
                    detail: "device closed".to_owned(),
                    code: Some("device_closed".to_owned()),
                    started_us: now_us,
                    finished_us: now_us,
                }),
                _ => ResponseBody::Failed(Failure {
                    code: "device_closed".to_owned(),
                    message: "device closed".to_owned(),
                }),
            };
            state.messages.push_back(DeviceMessage::Response(Response {
                ticket,
                sent_us: now_us,
                body,
            }));
            return ticket;
        }
        let hold = (state.hold_acts && matches!(request, DeviceRequest::Act(_)))
            || (state.hold_candidates && matches!(request, DeviceRequest::Candidates { .. }));
        state.held.push(Held {
            ticket,
            request,
            sent_us: now_us,
            started: false,
        });
        if !hold {
            let item = state.held.pop().expect("just pushed");
            state.answer(item, true);
        }
        ticket
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        let mut state = self.lock();
        state.polls += 1;
        // Unsolicited messages come before the responses collected in the
        // same batch; order is otherwise preserved.
        let mut events = Vec::new();
        let mut responses = Vec::new();
        while let Some(message) = state.messages.pop_front() {
            match message {
                DeviceMessage::Response(_) => responses.push(message),
                other => events.push(other),
            }
        }
        events.extend(responses);
        events
    }

    fn cancel(&self, tickets: &[Ticket]) {
        let mut state = self.lock();
        state.cancels.push(tickets.to_vec());
        let mut keep = Vec::new();
        let mut cancelled = Vec::new();
        for item in std::mem::take(&mut state.held) {
            if tickets.contains(&item.ticket) && !item.started {
                cancelled.push(item);
            } else {
                keep.push(item);
            }
        }
        state.held = keep;
        for item in cancelled {
            state.answer(item, false);
        }
    }

    fn estop(&self, reason: &str) {
        let mut state = self.lock();
        state.estops.push(reason.to_owned());
        let mut keep = Vec::new();
        let mut stopped = Vec::new();
        for item in std::mem::take(&mut state.held) {
            if matches!(item.request, DeviceRequest::Act(_)) {
                stopped.push(item);
            } else {
                keep.push(item);
            }
        }
        state.held = keep;
        for item in stopped {
            let started = item.started;
            state.answer_estop(item, started);
        }
    }

    fn caps(&self) -> Caps {
        self.lock().caps.clone()
    }
}

/// Deterministic frames for capture replies: every pixel carries the frame
/// sequence and the capture instant, so a test can tell which frame it got.
#[derive(Debug, Clone)]
pub struct SyntheticFrames {
    width: u32,
    height: u32,
    sequence: u64,
    clock_us: u64,
    step_us: u64,
    scene: u64,
}

impl Default for SyntheticFrames {
    fn default() -> Self {
        Self::new(64, 48)
    }
}

impl SyntheticFrames {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            sequence: 0,
            clock_us: 0,
            step_us: 1_000,
            scene: 1,
        }
    }

    /// Advance the source clock by `step_us` between captures.
    pub fn with_step(mut self, step_us: u64) -> Self {
        self.step_us = step_us;
        self
    }

    /// Scene generation the frames belong to.
    pub fn with_scene(mut self, scene: u64) -> Self {
        self.scene = scene;
        self
    }

    /// Set the capture clock the next frame reports.
    pub fn set_clock(&mut self, clock_us: u64) {
        self.clock_us = clock_us;
    }

    /// The next frame and the instant it was captured at.
    pub fn next(&mut self, _roi: Option<adapter::Rect>) -> (Frame, u64) {
        self.sequence += 1;
        self.clock_us = self.clock_us.saturating_add(self.step_us);
        let frame = Frame {
            w: self.width,
            h: self.height,
            format: "raw".to_owned(),
            bytes: pixels(self.width, self.height, self.sequence, self.clock_us),
        };
        (frame, self.clock_us)
    }

    /// The same pixels as a timeline frame.
    pub fn stored(&mut self, geometry: Roi) -> StoredFrame {
        let (frame, captured_us) = self.next(None);
        StoredFrame {
            id: self.sequence,
            width: frame.w,
            height: frame.h,
            pixels: frame.bytes,
            encoded: false,
            captured_us,
            sequence: self.sequence,
            scene: self.scene,
            geometry,
        }
    }
}

/// Synthetic RGBA8. When there is room the first 16 bytes store the sequence
/// and capture instant in little-endian order.
pub fn pixels(width: u32, height: u32, sequence: u64, captured_us: u64) -> Vec<u8> {
    let mut out = vec![0u8; width as usize * height as usize * 4];
    // The original byte pattern repeats every 251 bytes up to the wrap of
    // sequence + offset. Fill one period, then copy complete periods. This
    // keeps synthetic captures off the critical path of real-time tests.
    const PERIOD: usize = 251;
    let start = sequence as usize;
    let until_wrap = (usize::MAX - start).saturating_add(1);
    let first_len = until_wrap.min(out.len());
    let (before, after) = out.split_at_mut(first_len);
    for (bytes, phase) in [(before, start % PERIOD), (after, 0)] {
        let mut filled = PERIOD.min(bytes.len());
        for (i, byte) in bytes[..filled].iter_mut().enumerate() {
            *byte = ((phase + i) % PERIOD) as u8;
        }
        while filled < bytes.len() {
            let count = filled.min(bytes.len() - filled);
            bytes.copy_within(..count, filled);
            filled += count;
        }
    }
    if out.len() >= 16 {
        out[..8].copy_from_slice(&sequence.to_le_bytes());
        out[8..16].copy_from_slice(&captured_us.to_le_bytes());
    }
    out
}

/// An output sink that keeps what the host sent to speech and HUD.
#[derive(Debug, Default)]
pub struct RecordingOutput {
    spoken: Mutex<Vec<String>>,
    displayed: Mutex<Vec<String>>,
}

impl RecordingOutput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spoken(&self) -> Vec<String> {
        self.spoken.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn displayed(&self) -> Vec<String> {
        self.displayed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl OutputSink for RecordingOutput {
    fn speak(&self, text: &str) {
        self.spoken
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(text.to_owned());
    }

    fn display(&self, text: &str) {
        self.displayed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(text.to_owned());
    }
}

// ---------------------------------------------------------------------------
// T-PERF2: host hot-path measurement scaffold
// ---------------------------------------------------------------------------

/// Measurement scaffold for the host hot path (T-PERF2 / P0-A).
///
/// Everything here only observes. It drives a real `Host` through its public
/// API, wraps the device and the model transport with recorders that stamp
/// wall-clock instants on one shared origin, reads the event bus, joins the
/// record streams into per-round traces and turns them into nearest-rank
/// quantiles. No host behaviour is changed, no core file is touched and
/// nothing here opens a network socket.
///
/// Time base: one [`Probe`] per scenario. The host clock, the device recorder
/// and the transport recorder all read it, so an injected `now`, a device
/// submission and a transport event are directly comparable in microseconds.
/// With the probe switched off the wrappers only forward: that is the
/// "instrumentation off" arm of the overhead comparison.
pub mod perf {
    use super::{RecordingDevice, scene};
    use crate::{
        Decision, Handle, Kernel, Rights, Ring,
        adapter::{
            self, ActOp, Caps, CaptureReply, Device, DeviceMessage, DeviceRequest, Frame,
            ImageGeometry, Rect, Response, ResponseBody, Scale, Ticket,
        },
        contract::{
            TriggerConfig,
            config::{
                BlockKind, BlockSpec, ExternalSpec, FeedSpec, FeedWindow, KERNEL_PROGRAM_ID,
                LatestWindow, Policy as QueuePolicy, ProgramRef, Protocol, RenewMode, RpmClass,
                SourceKind, TargetKind,
            },
        },
        entries::{Access, Builtin, Entry},
        host::{
            Clock, Host, HostDeps,
            assembly::{self, PreparedBlock, PreparedImage, PreparedSample, capture_feed_key},
            config::HostConfig,
            program::{Body, EntrySpec, FrameStore, ProgramCtx, ProgramRegistry, ProgramSpec},
        },
        media::frame::StoredFrame,
        obs::{EventBus, EventKind, ObsEvent},
        programs::{Invocation, Limits, Policy},
        prompt::{CachePoint, Offer},
        roi::Roi,
        security::{Mode, Policy as SecurityPolicy, Rule},
        timing::Window,
        tools::{Action, Submission},
        transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
        triggers::Event,
    };
    use std::{
        collections::{BTreeMap, HashMap, VecDeque},
        process::Stdio,
        sync::{
            Arc, Mutex, PoisonError,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    // ---- statistics -------------------------------------------------------

    /// Nearest-rank quantiles of one sample set, in microseconds.
    #[derive(Debug, Clone, Copy, Default, PartialEq)]
    pub struct Stats {
        pub count: usize,
        pub min_us: u64,
        pub p50_us: u64,
        pub p95_us: u64,
        pub p99_us: u64,
        pub max_us: u64,
        pub mean_us: f64,
    }

    /// `None` for an empty set. Quantiles use the nearest rank (`ceil(p x n)`),
    /// the same rule as `obs::report`.
    pub fn stats(samples: &[u64]) -> Option<Stats> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        let rank = |percent: usize| sorted[((percent * n).div_ceil(100)).max(1) - 1];
        Some(Stats {
            count: n,
            min_us: sorted[0],
            p50_us: rank(50),
            p95_us: rank(95),
            p99_us: rank(99),
            max_us: sorted[n - 1],
            mean_us: sorted.iter().map(|v| *v as f64).sum::<f64>() / n as f64,
        })
    }

    /// How many samples reach or exceed `limit_us`.
    pub fn over(samples: &[u64], limit_us: u64) -> usize {
        samples.iter().filter(|v| **v >= limit_us).count()
    }

    /// One line of a result table.
    #[derive(Debug, Clone)]
    pub struct Row {
        pub metric: String,
        pub boundary: String,
        pub definition: String,
        pub stats: Stats,
        pub note: String,
        /// Every raw sample of this row, in measurement order (µs). Kept so a
        /// report can dump per-sample evidence and recompute thresholds.
        pub samples: Vec<u64>,
    }

    impl Row {
        /// `None` when the sample set is empty: an unmeasured row is never printed.
        pub fn new(metric: &str, boundary: &str, definition: &str, samples: &[u64]) -> Option<Self> {
            stats(samples).map(|stats| Self {
                metric: metric.to_owned(),
                boundary: boundary.to_owned(),
                definition: definition.to_owned(),
                stats,
                note: String::new(),
                samples: samples.to_vec(),
            })
        }

        pub fn note(mut self, note: impl Into<String>) -> Self {
            self.note = note.into();
            self
        }
    }

    /// One row of the stage attribution table.
    #[derive(Debug, Clone)]
    pub struct StageRow {
        pub stage: String,
        pub workload: String,
        /// Every sample of every group, pooled.
        pub stats: Stats,
        /// Groups this workload ran in.
        pub repeats: usize,
        /// Median, smallest and largest P50 over the groups.
        pub p50_median_us: u64,
        pub p50_min_us: u64,
        pub p50_max_us: u64,
        /// Median P99 over the groups.
        pub p99_median_us: u64,
        pub note: String,
    }

    /// How many rounds of one scenario reached each stage, and why the others
    /// did not. Nothing is dropped from the latency samples to make a tail look
    /// shorter; the counts say what is missing.
    #[derive(Debug, Clone, Default)]
    pub struct Completion {
        pub scenario: String,
        /// Timer slots that elapsed inside the run window.
        pub planned: usize,
        pub started: usize,
        pub requests: usize,
        pub sealed: usize,
        pub dispatched: usize,
        pub applied: usize,
        pub finished: usize,
        pub aborted: usize,
        /// Rounds that had started and not ended when the host was stopped.
        pub in_flight_at_stop: usize,
        /// Timer slots the scheduler skipped because the host was late.
        pub skipped_periods: usize,
        /// Slots merged by `schedule.missed = coalesce`.
        pub coalesced: usize,
        /// Why rounds ended without a normal finish: `(reason, rounds)`.
        pub reasons: Vec<(String, usize)>,
    }

    /// Machine load around one scenario.
    #[derive(Debug, Clone)]
    pub struct LoadSample {
        pub scenario: String,
        pub when: &'static str,
        pub tier: String,
        pub cpu_percent: Option<f64>,
        pub spinners: usize,
    }

    /// Everything one measurement function produced.
    #[derive(Debug, Default)]
    pub struct Section {
        pub rows: Vec<Row>,
        pub stages: Vec<StageRow>,
        pub completions: Vec<Completion>,
        pub notes: Vec<String>,
        /// The slowest rounds of the scenario, one line each.
        pub slowest: Vec<String>,
        pub load: Vec<LoadSample>,
        /// What was not measured, and why: `(item, reason)`.
        pub untested: Vec<(String, String)>,
    }

    impl Section {
        pub fn note(&mut self, note: impl Into<String>) {
            self.notes.push(note.into());
        }

        pub fn untested(&mut self, item: &str, reason: impl Into<String>) {
            self.untested.push((item.to_owned(), reason.into()));
        }
    }

    /// Sample counts and switches of one run.
    #[derive(Debug, Clone)]
    pub struct Options {
        /// Samples of every light metric.
        pub samples: usize,
        /// Samples of the key metrics in the long runs; zero skips them.
        pub long_samples: usize,
        /// Samples of every heavy scenario (M5, M6, M7 end to end, stress).
        pub heavy_samples: usize,
        /// Groups of every short scenario, run interleaved.
        pub repeats: usize,
        /// Spawn CPU spinners for the whole run (the controlled saturation tier).
        pub saturate: bool,
        /// Try the real `node browser/adapter.mjs` boundary.
        pub cross_process: bool,
        /// Sample the machine load before and after every scenario.
        pub load: bool,
        /// Run only the sections whose name starts with this prefix.
        pub only: Option<String>,
        /// Stop after the first section; used by the smoke test.
        pub first_only: bool,
        /// Rounds of one stress scenario (the audit uses 53).
        pub stress_count: usize,
        /// Groups of every stage workload.
        pub stage_repeats: usize,
        /// In smoke runs wait boundedly for both light Triggers in M5 and
        /// for both light timing categories in M6. Full runs keep their
        /// original stop conditions even when a category has no samples.
        pub require_light_samples: bool,
    }

    impl Default for Options {
        fn default() -> Self {
            Self {
                samples: 2_000,
                // One default run measures M1, M2, M3, M4 and the host-asleep
                // arm with the same sample count, so every number in the
                // report comes from a single invocation.
                long_samples: 2_000,
                heavy_samples: 300,
                repeats: 5,
                saturate: false,
                cross_process: true,
                load: true,
                only: None,
                first_only: false,
                stress_count: 53,
                stage_repeats: 5,
                require_light_samples: false,
            }
        }
    }

    impl Options {
        /// A few samples per metric, no machine load, no real adapter.
        pub fn smoke() -> Self {
            Self {
                samples: 40,
                long_samples: 0,
                heavy_samples: 6,
                repeats: 1,
                saturate: false,
                cross_process: false,
                load: false,
                only: None,
                first_only: false,
                stress_count: 9,
                stage_repeats: 1,
                require_light_samples: true,
            }
        }
    }

    // ---- the shared clock -------------------------------------------------

    /// One monotonic origin per scenario, plus the instrumentation switch.
    #[derive(Debug)]
    pub struct Probe {
        origin: Instant,
        enabled: AtomicBool,
        steps: Mutex<Vec<u64>>,
    }

    impl Probe {
        pub fn new(enabled: bool) -> Arc<Self> {
            Arc::new(Self {
                origin: Instant::now(),
                enabled: AtomicBool::new(enabled),
                steps: Mutex::new(Vec::new()),
            })
        }

        /// Microseconds since the scenario started.
        pub fn now_us(&self) -> u64 {
            self.origin.elapsed().as_micros() as u64
        }

        pub fn enabled(&self) -> bool {
            self.enabled.load(Ordering::Relaxed)
        }

        pub fn set_enabled(&self, on: bool) {
            self.enabled.store(on, Ordering::Relaxed);
        }

        /// The instant of a recorded mark, or `None` while the probe is off.
        fn stamp(&self) -> Option<u64> {
            self.enabled().then(|| self.now_us())
        }

        /// Every reading the host clock took. `Host::run` reads the clock twice
        /// per pass (before the step and after it, for the deadline), so the
        /// step entries are the even indices.
        pub fn clock_reads(&self) -> Vec<u64> {
            self.steps.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }
    }

    /// The host clock of a scenario: the reading `Host::run` takes before each
    /// step is also the step-entry mark.
    #[derive(Clone)]
    pub struct ProbeClock(pub Arc<Probe>);

    impl Clock for ProbeClock {
        fn now_us(&self) -> u64 {
            let now = self.0.now_us();
            if self.0.enabled() {
                self.0
                    .steps
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(now);
            }
            now
        }
    }

    // ---- the device recorder ----------------------------------------------

    /// A frame every `capture` is answered with, stamped at the request's own
    /// `now_us`. The bytes are prepared once, outside every measurement.
    #[derive(Debug, Clone)]
    pub struct FrameSource {
        pub width: u32,
        pub height: u32,
        pub bytes: Arc<Vec<u8>>,
    }

    impl FrameSource {
        /// Text-like blocks and colour bands, the same shape the audit used.
        pub fn synthetic(width: u32, height: u32, seed: u64) -> Self {
            let mut bytes = vec![0u8; width as usize * height as usize * 4];
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            for (index, pixel) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let x = index as u32 % width;
                let y = index as u32 / width;
                let band = if y % 22 < 9 && x % 7 < 4 && !(x / 7 + y / 22).is_multiple_of(5) {
                    32u32
                } else {
                    230u32
                };
                let noise = (state & 0x0f) as u32;
                pixel[0] = (band + noise).min(255) as u8;
                pixel[1] = ((band + (x / 16) % 24) % 256) as u8;
                pixel[2] = if y % 128 < 16 { 137 } else { band as u8 };
                pixel[3] = 255;
            }
            Self {
                width,
                height,
                bytes: Arc::new(bytes),
            }
        }
    }

    /// One `Device::send` the host made.
    #[derive(Debug, Clone)]
    pub struct SendLog {
        pub at_us: u64,
        /// The host clock reading the bridge passed.
        pub now_us: u64,
        pub kind: &'static str,
        pub op: Option<ActOp>,
        pub point: Option<(f64, f64)>,
        pub ticket: u64,
    }

    #[derive(Default)]
    struct ActPolls {
        entries: Vec<(u64, u64)>, // (adapter ticket, poll time)
        // Only callers of the original live timestamp API need this mirror.
        times: Option<Arc<Mutex<Vec<u64>>>>,
    }

    /// Wraps any device and stamps what the host submits and what it gets back.
    pub struct TimedDevice {
        probe: Arc<Probe>,
        inner: Arc<dyn Device>,
        frames: Option<FrameSource>,
        geometry: Option<ImageGeometry>,
        sends: Arc<Mutex<Vec<SendLog>>>,
        polls: Mutex<ActPolls>,
        inbox: Mutex<VecDeque<DeviceMessage>>,
        next_ticket: AtomicU64,
    }

    impl TimedDevice {
        /// A recording device with the default scene.
        pub fn recording(probe: Arc<Probe>) -> Self {
            Self::wrap(
                probe,
                Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1))),
            )
        }

        pub fn wrap(probe: Arc<Probe>, inner: Arc<dyn Device>) -> Self {
            Self {
                probe,
                inner,
                frames: None,
                geometry: None,
                sends: Arc::new(Mutex::new(Vec::new())),
                polls: Mutex::default(),
                inbox: Mutex::new(VecDeque::new()),
                // Capture tickets of the wrapper live above every ticket the
                // wrapped device hands out.
                next_ticket: AtomicU64::new(1 << 60),
            }
        }

        /// Answer every `capture` from a prepared frame instead of the wrapped
        /// device's synthetic source.
        pub fn with_frames(mut self, frames: FrameSource) -> Self {
            self.frames = Some(frames);
            self
        }

        /// Report this geometry for every frame the prepared source answers
        /// with. Without it the device reports none, and a block built from
        /// its frames is never handed to a round that expects a region.
        pub fn with_geometry(mut self, geometry: ImageGeometry) -> Self {
            self.geometry = Some(geometry);
            self
        }

        pub fn sends(&self) -> Arc<Mutex<Vec<SendLog>>> {
            self.sends.clone()
        }

        pub fn acks(&self) -> Arc<Mutex<Vec<u64>>> {
            let mut polls = self.polls.lock().unwrap_or_else(PoisonError::into_inner);
            let ActPolls { entries, times } = &mut *polls;
            times
                .get_or_insert_with(|| Arc::new(Mutex::new(entries.iter().map(|&(_, at)| at).collect())))
                .clone()
        }

        pub fn act_sends(&self) -> Vec<SendLog> {
            self.sends
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .filter(|s| s.kind == "act")
                .cloned()
                .collect()
        }

        pub fn act_acks(&self) -> Vec<u64> {
            let polls = self.polls.lock().unwrap_or_else(PoisonError::into_inner);
            polls.entries.iter().map(|&(_, at)| at).collect()
        }

        /// Match polls to sends by ticket even if the bus snapshot ends
        /// before settlement, or the device answered out of order.
        pub fn analyze(
            &self,
            events: &[ObsEvent],
            requests: &[RequestLog],
            stream_events: &[EventLog],
        ) -> Analysis {
            let sends = self.act_sends();
            let polls = self.polls.lock().unwrap_or_else(PoisonError::into_inner).entries.clone();
            analyze_tickets(events, requests, stream_events, &sends, &polls)
        }
    }

    fn describe(request: &DeviceRequest) -> (&'static str, Option<ActOp>, Option<(f64, f64)>) {
        match request {
            DeviceRequest::Act(act) => ("act", Some(act.op), act.at.map(|p| (p.x, p.y))),
            DeviceRequest::Capture(_) => ("capture", None, None),
            DeviceRequest::Scene => ("scene", None, None),
            DeviceRequest::Candidates { .. } => ("candidates", None, None),
            DeviceRequest::Release(_) => ("release", None, None),
            DeviceRequest::Eval { .. } => ("eval", None, None),
        }
    }

    impl Device for TimedDevice {
        fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
            let at = self.probe.stamp();
            let (kind, op, point) = describe(&request);
            let ticket = match (&request, &self.frames) {
                (DeviceRequest::Capture(_), Some(source)) => {
                    let ticket = Ticket::new(self.next_ticket.fetch_add(1, Ordering::Relaxed));
                    let reply = CaptureReply {
                        frame: Frame {
                            w: source.width,
                            h: source.height,
                            format: "raw".to_owned(),
                            bytes: source.bytes.as_ref().clone(),
                        },
                        geometry: self.geometry,
                        started_us: now_us,
                        finished_us: now_us,
                    };
                    self.inbox
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push_back(DeviceMessage::Response(Response {
                            ticket,
                            sent_us: now_us,
                            body: ResponseBody::Capture(reply),
                        }));
                    ticket
                }
                _ => self.inner.send(request, now_us),
            };
            if let Some(at) = at {
                self.sends
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(SendLog {
                        at_us: at,
                        now_us,
                        kind,
                        op,
                        point,
                        ticket: ticket.get(),
                    });
            }
            ticket
        }

        fn poll(&self) -> Vec<DeviceMessage> {
            let mut messages = self.inner.poll();
            let at = self.probe.stamp();
            if let Some(at) = at {
                let mut tickets = messages.iter().filter_map(|m| match m {
                    DeviceMessage::Response(r) if matches!(r.body, ResponseBody::Act(_)) => Some(r.ticket.get()),
                    _ => None,
                }).peekable();
                if tickets.peek().is_some() {
                    let mut polls = self.polls.lock().unwrap_or_else(PoisonError::into_inner);
                    let before = polls.entries.len();
                    polls.entries.extend(tickets.map(|ticket| (ticket, at)));
                    if let Some(times) = polls.times.clone() {
                        let count = polls.entries.len() - before;
                        drop(polls); // Never take the public watcher's lock under our own.
                        times.lock().unwrap_or_else(PoisonError::into_inner)
                            .extend(std::iter::repeat_n(at, count));
                    }
                }
            }
            let mut mine: Vec<DeviceMessage> = self
                .inbox
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .drain(..)
                .collect();
            messages.append(&mut mine);
            messages
        }

        fn cancel(&self, tickets: &[Ticket]) {
            self.inner.cancel(tickets);
        }

        fn estop(&self, reason: &str) {
            self.inner.estop(reason);
        }

        fn caps(&self) -> Caps {
            self.inner.caps()
        }
    }

    // ---- the transport recorder -------------------------------------------

    /// One step of a scripted stream.
    #[derive(Debug, Clone)]
    pub enum TimedStep {
        Event(TransportEvent),
        Wait(Duration),
        /// Produces nothing until the request is cancelled.
        Block,
    }

    /// One request the host handed to the transport.
    #[derive(Debug, Clone)]
    pub struct RequestLog {
        pub at_us: u64,
        pub model: String,
        pub input_items: usize,
        pub tools: usize,
        pub images: usize,
    }

    /// One event a scripted stream produced.
    #[derive(Debug, Clone)]
    pub struct EventLog {
        pub at_us: u64,
        /// Index of the request this event belongs to.
        pub request: usize,
        /// Position of the event inside its script.
        pub index: usize,
        pub kind: &'static str,
        /// The call id of a sealed function call, or the text of a delta.
        pub call: Option<String>,
        pub terminal: bool,
    }

    /// A scripted model transport that stamps the request hand-over and every
    /// event it produces.
    #[derive(Clone)]
    pub struct TimedTransport {
        probe: Arc<Probe>,
        scripts: Arc<Mutex<VecDeque<Arc<[TimedStep]>>>>,
        repeat: Option<Arc<[TimedStep]>>,
        by_model: Arc<Mutex<HashMap<String, Arc<[TimedStep]>>>>,
        requests: Arc<Mutex<Vec<RequestLog>>>,
        events: Arc<Mutex<Vec<EventLog>>>,
    }

    impl TimedTransport {
        /// No script yet: every request fails until one is queued.
        pub fn new(probe: Arc<Probe>) -> Self {
            Self {
                probe,
                scripts: Arc::new(Mutex::new(VecDeque::new())),
                repeat: None,
                by_model: Arc::new(Mutex::new(HashMap::new())),
                requests: Arc::new(Mutex::new(Vec::new())),
                events: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// One script for every request that names no model of its own.
        pub fn repeating(probe: Arc<Probe>, steps: Vec<TimedStep>) -> Self {
            let mut transport = Self::new(probe);
            transport.repeat = Some(Arc::from(steps));
            transport
        }

        /// One script for the next request.
        pub fn script(&self, steps: Vec<TimedStep>) {
            self.scripts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_back(Arc::from(steps));
        }

        /// One script for every request of one model.
        pub fn for_model(&self, model: &str, steps: Vec<TimedStep>) {
            self.by_model
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(model.to_owned(), Arc::from(steps));
        }

        pub fn requests(&self) -> Arc<Mutex<Vec<RequestLog>>> {
            self.requests.clone()
        }

        pub fn events(&self) -> Arc<Mutex<Vec<EventLog>>> {
            self.events.clone()
        }

        pub fn request_logs(&self) -> Vec<RequestLog> {
            self.requests.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }

        pub fn event_logs(&self) -> Vec<EventLog> {
            self.events.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }

        /// The instant of the last request, without copying the log.
        pub fn last_request_us(&self) -> Option<u64> {
            self.requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .last()
                .map(|r| r.at_us)
        }
    }

    fn count_images(input: &[serde_json::Value]) -> usize {
        input
            .iter()
            .map(|item| {
                item["content"].as_array().map_or(0, |parts| {
                    parts
                        .iter()
                        .filter(|part| part["type"] == "input_image")
                        .count()
                })
            })
            .sum()
    }

    fn call_of(event: &TransportEvent) -> Option<String> {
        match event {
            TransportEvent::FunctionArgsDone { call_id, .. } => Some(call_id.clone()),
            TransportEvent::TextDelta(text) => Some(text.clone()),
            _ => None,
        }
    }

    /// Waits up to `limit`; `false` when the request was cancelled first. The
    /// last stretch spins, so a sub-millisecond wait is not rounded up to the
    /// scheduler's tick.
    fn wait(cancel: &CancelToken, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            let remaining = deadline - now;
            if remaining > Duration::from_micros(200) {
                thread::sleep(remaining - Duration::from_micros(100));
            } else {
                std::hint::spin_loop();
            }
        }
    }

    fn play(
        script: Option<Arc<[TimedStep]>>,
        cancel: CancelToken,
        sink: EventSink,
        probe: Arc<Probe>,
        events: Arc<Mutex<Vec<EventLog>>>,
        request: usize,
    ) {
        let Some(script) = script else {
            let _ = sink.send(TransportEvent::Failed {
                error: "the timed transport has no script left".to_owned(),
            });
            cancel.acknowledge();
            return;
        };
        for (index, step) in script.iter().enumerate() {
            match step {
                TimedStep::Event(event) => {
                    if cancel.is_cancelled() {
                        break;
                    }
                    if let Some(at) = probe.stamp() {
                        events
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(EventLog {
                                at_us: at,
                                request,
                                index,
                                kind: event.kind(),
                                call: call_of(event),
                                terminal: event.is_terminal(),
                            });
                    }
                    if !sink.send(event.clone()) {
                        cancel.acknowledge();
                        return;
                    }
                    if event.is_terminal() {
                        break;
                    }
                }
                TimedStep::Wait(limit) => {
                    if !wait(&cancel, *limit) {
                        break;
                    }
                }
                TimedStep::Block => {
                    if wait(&cancel, Duration::from_secs(10)) {
                        let _ = sink.send(TransportEvent::Failed {
                            error: "the scripted stream stalled".to_owned(),
                        });
                        cancel.acknowledge();
                        return;
                    }
                    break;
                }
            }
        }
        if cancel.is_cancelled() {
            let _ = sink.send(TransportEvent::Cancelled);
        }
        cancel.acknowledge();
    }

    impl ModelTransport for TimedTransport {
        fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
            let at = self.probe.stamp();
            let index = {
                let mut requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
                let index = requests.len();
                if let Some(at) = at {
                    requests.push(RequestLog {
                        at_us: at,
                        model: req.model.clone(),
                        input_items: req.input.len(),
                        tools: req.tools.as_ref().map_or(0, Vec::len),
                        images: count_images(&req.input),
                    });
                }
                index
            };
            let script = self
                .by_model
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&req.model)
                .cloned()
                .or_else(|| {
                    self.scripts
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .pop_front()
                })
                .or_else(|| self.repeat.clone());
            let probe = self.probe.clone();
            let events = self.events.clone();
            thread::spawn(move || play(script, cancel, sink, probe, events, index));
        }
    }

    // ---- T-PERF2 part 1 end ----

    // ---- programs and triggers --------------------------------------------

    /// The no-op probe program.
    pub const NOOP_PROGRAM: u64 = 0x7001;
    /// A program that blocks until a gate opens.
    pub const BLOCK_PROGRAM: u64 = 0x7002;
    /// A program that sends text chunks.
    pub const TEXT_PROGRAM: u64 = 0x7003;
    /// A program that submits effects.
    pub const EFFECT_PROGRAM: u64 = 0x7004;

    /// A policy for a device that reports no element metadata: the element
    /// rules are off, everything else keeps its default.
    pub fn open_policy() -> SecurityPolicy {
        let mut policy = SecurityPolicy::default();
        for rule in [
            Rule::TargetIdentity,
            Rule::HitTestMissing,
            Rule::HitTestFailed,
            Rule::UnidentifiedTarget,
        ] {
            policy.set(rule, Mode::Off);
        }
        policy
    }

    fn limits(concurrency: usize, pending: usize) -> Limits {
        Limits {
            concurrency: concurrency.try_into().expect("non-zero"),
            pending_per_trigger: pending.try_into().expect("non-zero"),
            default: Policy::Ordered,
            rights: Rights::ALL,
        }
    }

    /// A registry with one entry, `noop`, whose body stamps the probe when the
    /// program thread starts and returns at once.
    pub fn noop_registry(probe: Arc<Probe>, marks: Option<Arc<Mutex<Vec<u64>>>>) -> ProgramRegistry {
        let mut registry = ProgramRegistry::new();
        registry.install(ProgramSpec::new(NOOP_PROGRAM, limits(64, 64)).entry(EntrySpec {
            name: "noop".to_owned(),
            access: Access::Concurrent(64.try_into().expect("non-zero")),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |_ctx: &mut ProgramCtx| {
                if let Some(marks) = &marks {
                    marks
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(probe.now_us());
                }
                Ok(())
            })),
        }));
        registry
    }

    /// A registry with one entry, `block`, that waits for the gate or for its
    /// cancellation.
    pub fn blocking_registry(gate: Arc<AtomicBool>) -> ProgramRegistry {
        let mut registry = ProgramRegistry::new();
        registry.install(ProgramSpec::new(BLOCK_PROGRAM, limits(1, 1)).entry(EntrySpec {
            name: "block".to_owned(),
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                while !gate.load(Ordering::Relaxed) && !ctx.cancelled() {
                    thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })),
        }));
        registry
    }

    /// A registry with `text` (sends `count` text chunks) and `effect`
    /// (submits `count` clicks).
    pub fn chatter_registry(count: usize) -> ProgramRegistry {
        let mut registry = ProgramRegistry::new();
        registry.install(ProgramSpec::new(TEXT_PROGRAM, limits(4, 8)).entry(EntrySpec {
            name: "text".to_owned(),
            access: Access::Concurrent(4.try_into().expect("non-zero")),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                for index in 0..count {
                    ctx.text(format!("chunk {index}"));
                    // Paced, so the host handles one request per step instead
                    // of draining a burst in a single pass.
                    thread::sleep(Duration::from_micros(300));
                }
                Ok(())
            })),
        }));
        registry.install(ProgramSpec::new(EFFECT_PROGRAM, limits(4, 8)).entry(EntrySpec {
            name: "effect".to_owned(),
            access: Access::Concurrent(4.try_into().expect("non-zero")),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                for index in 0..count {
                    ctx.submit(Action::Click {
                        x: 10 + index as i32,
                        y: 20,
                    })
                    .map_err(|error| format!("{error:?}"))?;
                }
                Ok(())
            })),
        }));
        registry
    }

    /// A periodic program Trigger.
    pub fn periodic_program(program: u64, function: &str, first_ms: u64, period_ms: u64) -> TriggerConfig {
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::Periodic;
        config.source.first_ms = Some(first_ms);
        config.source.period_ms = Some(period_ms);
        config.target.kind = TargetKind::Program;
        config.target.program = Some(ProgramRef {
            id: program,
            version: None,
            function: function.to_owned(),
        });
        config.target.policy = QueuePolicy::Ordered;
        config.schedule.max_inflight = Some(1);
        config.lifecycle.renew_mode = RenewMode::Auto;
        config.limits.expires_at_us = Some(u64::MAX / 2);
        config.limits.budget.rpm_class = RpmClass::Shared;
        config
    }

    /// An external program Trigger on one channel.
    pub fn external_program(program: u64, function: &str, channel: &str, max_fires: Option<u32>) -> TriggerConfig {
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::External;
        config.source.external = Some(ExternalSpec {
            channel: channel.to_owned(),
        });
        config.target.kind = TargetKind::Program;
        config.target.program = Some(ProgramRef {
            id: program,
            version: None,
            function: function.to_owned(),
        });
        config.target.policy = QueuePolicy::Ordered;
        config.schedule.max_inflight = Some(1);
        config.lifecycle.renew_mode = RenewMode::Auto;
        config.limits.max_fires = max_fires;
        config.limits.expires_at_us = Some(u64::MAX / 2);
        config.limits.budget.rpm_class = RpmClass::Shared;
        config
    }

    /// A model Trigger: periodic when `periodic` is given, external on
    /// `channel` otherwise.
    #[allow(clippy::too_many_arguments)]
    pub fn model_trigger(
        periodic: Option<(u64, u64)>,
        channel: &str,
        protocol: Protocol,
        model: &str,
        feeds: Vec<FeedSpec>,
        priority: u8,
        text: &str,
    ) -> TriggerConfig {
        let mut config = TriggerConfig::default();
        match periodic {
            Some((first_ms, period_ms)) => {
                config.source.kind = SourceKind::Periodic;
                config.source.first_ms = Some(first_ms);
                config.source.period_ms = Some(period_ms);
            }
            None => {
                config.source.kind = SourceKind::External;
                config.source.external = Some(ExternalSpec {
                    channel: channel.to_owned(),
                });
            }
        }
        config.target.kind = TargetKind::Llm;
        config.inference.protocol = protocol;
        config.inference.model = Some(model.to_owned());
        config.input.blocks = vec![BlockSpec {
            kind: BlockKind::Text,
            text: text.to_owned(),
            ..Default::default()
        }];
        config.input.tools.tail = vec![match protocol {
            Protocol::Symbols => "symbols".to_owned(),
            _ => "click".to_owned(),
        }];
        config.capture.feeds = feeds;
        config.schedule.priority = priority;
        config.schedule.max_inflight = Some(1);
        // The default is `true`: every round's suffix becomes the prefix of
        // the next one, so a long-running Trigger re-serializes its whole
        // history on every round. The audit's scenarios switch it off; a
        // scenario that wants the growth turns it back on.
        config.context.follow = false;
        config.lifecycle.renew_mode = RenewMode::Auto;
        config.limits.expires_at_us = Some(u64::MAX / 2);
        // A periodic model Trigger draws from the reserved pool.
        config.limits.budget.rpm_class = if periodic.is_some() {
            RpmClass::Reserved
        } else {
            RpmClass::Shared
        };
        config
    }

    /// One capture feed with a latest window.
    pub fn latest_feed(id: u32) -> FeedSpec {
        FeedSpec {
            id,
            window: FeedWindow {
                // Benchmark frames are synthetic and staged by the fixture itself;
                // they are not testing latest-window expiry. Keep them long-lived
                // so a long M5/M6 run does not turn prepared images into missing
                // ones after the first second (expiry is covered by w5_input).
                latest: Some(LatestWindow {
                    count: 1,
                    max_age_ms: 86_400_000,
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// One capture feed with a pre-roll window.
    pub fn preroll_feed(id: u32, preroll_ms: u64, fps: f64) -> FeedSpec {
        FeedSpec {
            id,
            window: FeedWindow {
                preroll_ms: Some(preroll_ms),
                fps: Some(fps),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A staged block of one feed, as a caller stages it on the host.
    pub fn staged_block(mut images: Vec<PreparedImage>, now: u64) -> PreparedBlock {
        // Synthetic benchmark frames are fresh at the instant they are staged;
        // latest-window freshness must not turn them into missing images as the
        // benchmark clock advances.
        for image in &mut images {
            image.captured_us = now;
        }
        PreparedBlock {
            feed: capture_feed_key(0),
            sample: PreparedSample::Images(images),
            prepared_us: now,
            generation: 1,
        }
    }

    /// A JPEG data URL of the given pixels, built exactly as the host builds
    /// one for a pre-roll block.
    pub fn jpeg_data_url(pixels: &[u8], width: u32, height: u32, quality: u8) -> String {
        #[cfg(feature = "browser-host")]
        {
            match crate::media::codec::encode_jpeg(pixels, width, height, quality) {
                Ok(jpeg) => format!("data:image/jpeg;base64,{}", crate::adapter::base64_encode(&jpeg)),
                Err(_) => synthetic_url(pixels.len() / 8),
            }
        }
        #[cfg(not(feature = "browser-host"))]
        {
            let _ = (width, height, quality);
            synthetic_url(pixels.len() / 8)
        }
    }

    fn synthetic_url(bytes: usize) -> String {
        let mut url = String::with_capacity(bytes + 32);
        url.push_str("data:image/jpeg;base64,");
        for index in 0..bytes {
            url.push((b'A' + (index % 64) as u8) as char);
        }
        url
    }

    /// `count` prepared images of one size, each a real JPEG data URL.
    pub fn prepared_images(count: usize, width: u32, height: u32, quality: u8) -> Vec<PreparedImage> {
        (0..count)
            .map(|index| {
                let pixels = FrameSource::synthetic(width, height, index as u64 + 1);
                PreparedImage {
                    url: jpeg_data_url(&pixels.bytes, width, height, quality),
                    width,
                    height,
                    pinned: false,
                    captured_us: 1,
                    annotations: Vec::new(),
                }
            })
            .collect()
    }

    pub fn click_call() -> TransportEvent {
        TransportEvent::FunctionArgsDone {
            call_id: "click_1".to_owned(),
            name: "click".to_owned(),
            arguments: r#"{"x":10,"y":20}"#.to_owned(),
        }
    }

    pub fn completed() -> TransportEvent {
        TransportEvent::Completed { usage: None }
    }

    // ---- driving the host -------------------------------------------------

    fn host_with(
        probe: &Arc<Probe>,
        config: HostConfig,
        programs: ProgramRegistry,
        model: Option<TimedTransport>,
        device: Arc<TimedDevice>,
        bus: EventBus,
    ) -> Host {
        let mut deps = HostDeps::new(device);
        deps.programs = programs;
        deps.model = model.map(|transport| Arc::new(transport) as Arc<dyn ModelTransport + Send + Sync>);
        deps.clock = Arc::new(ProbeClock(probe.clone()));
        deps.bus = bus;
        Host::new(config, deps)
    }

    fn base_config(slots: usize) -> HostConfig {
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = slots;
        config.security.policy = open_policy();
        config
    }

    /// Drive the host the way `Host::run` does — read the generation, step,
    /// take the deadline, wait — until `done` holds or `limit` elapses. The
    /// wait is bounded so a lost wake cannot hang a measurement.
    pub fn drive_until(
        host: &mut Host,
        probe: &Arc<Probe>,
        limit: Duration,
        mut done: impl FnMut(&Host) -> bool,
    ) -> bool {
        let stop = host.stop_handle();
        let deadline = Instant::now() + limit;
        loop {
            let seen = stop.generation();
            let now = probe.now_us();
            host.step(now);
            if done(host) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            let wake = host.next_wake_us();
            let after = probe.now_us();
            let timeout = match wake {
                Some(at) if at > after => Duration::from_micros(at - after),
                Some(_) => Duration::from_micros(50),
                None => Duration::from_millis(1),
            };
            stop.wait(Some(timeout.min(Duration::from_millis(5))), seen);
        }
    }

    fn settled(host: &Host) -> bool {
        host.rounds().is_empty() && host.llm_rounds().is_empty()
    }

    fn settle(host: &mut Host, probe: &Arc<Probe>) {
        assert!(
            drive_until(host, probe, Duration::from_secs(20), settled),
            "the host settled its rounds"
        );
    }

    fn observe_scene(host: &mut Host, probe: &Arc<Probe>) {
        assert!(
            drive_until(host, probe, Duration::from_secs(20), |h| h.scene().observed),
            "the host observed the scene"
        );
    }

    fn external(channel: &str) -> Event {
        Event::ExternalChannel {
            channel: channel.to_owned(),
        }
    }

    // ---- machine load -----------------------------------------------------

    /// Whole-machine CPU load in percent, read once through WMI. `None` when
    /// the platform has no such reading or the helper fails.
    pub fn machine_load() -> Option<f64> {
        #[cfg(windows)]
        {
            for shell in ["powershell", "pwsh"] {
                let output = std::process::Command::new(shell)
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "(Get-CimInstance Win32_Processor | Measure-Object -Property LoadPercentage -Average).Average",
                    ])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output();
                if let Ok(output) = output {
                    let text = String::from_utf8_lossy(&output.stdout);
                    if let Ok(value) = text.trim().parse::<f64>() {
                        return Some(value);
                    }
                }
            }
            None
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// CPU spinners that keep the machine busy for the controlled saturation
    /// tier. They are stopped before a scenario's numbers are reported.
    pub struct Saturator {
        stop: Arc<AtomicBool>,
        threads: Vec<thread::JoinHandle<()>>,
    }

    impl Saturator {
        pub fn start(threads: usize) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let threads = (0..threads)
                .map(|index| {
                    let stop = stop.clone();
                    thread::Builder::new()
                        .name(format!("bench-spinner-{index}"))
                        .spawn(move || {
                            let mut state = index as u64 + 1;
                            while !stop.load(Ordering::Relaxed) {
                                for _ in 0..20_000 {
                                    state = state
                                        .wrapping_mul(6_364_136_223_846_793_005)
                                        .wrapping_add(1_442_695_040_888_963_407);
                                }
                                std::hint::black_box(state);
                            }
                        })
                        .expect("a spinner thread starts")
                })
                .collect();
            Self { stop, threads }
        }

        pub fn stop(self) {
            self.stop.store(true, Ordering::Relaxed);
            for thread in self.threads {
                let _ = thread.join();
            }
        }
    }

    /// Load samples around one scenario. `spinners` is the number of CPU
    /// spinners the run keeps alive; the tier says which arm this is.
    pub fn load_samples(opts: &Options, scenario: &str, spinners: usize) -> Vec<LoadSample> {
        if !opts.load {
            return Vec::new();
        }
        let tier = if spinners > 0 { "controlled saturation" } else { "as measured" };
        let before = machine_load();
        let after = machine_load();
        vec![
            LoadSample {
                scenario: scenario.to_owned(),
                when: "before",
                tier: tier.to_owned(),
                cpu_percent: before,
                spinners,
            },
            LoadSample {
                scenario: scenario.to_owned(),
                when: "after",
                tier: tier.to_owned(),
                cpu_percent: after,
                spinners,
            },
        ]
    }

    // ---- T-PERF2 part 2 end ----

    // ---- joining the record streams ---------------------------------------

    /// One round, with every instant the recorders and the bus carry for it.
    #[derive(Debug, Clone, Default)]
    pub struct RoundTrace {
        pub round: u64,
        pub trigger: Option<Handle>,
        pub started_us: Option<u64>,
        /// `ModelTransport::stream` was called.
        pub request_us: Option<u64>,
        /// The stream produced its first sealed instruction.
        pub seal_us: Option<u64>,
        pub seal_call: Option<String>,
        /// The kernel accepted the call (`effect.queued`).
        pub queued_us: Option<u64>,
        /// The bridge submitted the effect (`effect.dispatched`).
        pub dispatched_us: Option<u64>,
        /// The bridge emitted `round.first_action`: resources held.
        pub first_action_us: Option<u64>,
        /// `Device::send` for the first dispatch, when it was a recorded act.
        pub send_us: Option<u64>,
        pub ticket: Option<u64>,
        /// The device pump polled this ticket, including rejection or uncertainty.
        pub ack_poll_us: Option<u64>,
        /// `effect.applied` for the selected ticket when one was recorded.
        pub applied_us: Option<u64>,
        pub finished_us: Option<u64>,
        pub aborted: Option<String>,
        pub rejected: Option<String>,
        pub input_tokens: Option<u64>,
        pub missing_feeds: usize,
        pub frame_missing: usize,
        pub refused: usize,
    }

    impl RoundTrace {
        /// `end - start`, or `None` when either instant is unknown.
        pub fn span(&self, start: Option<u64>, end: Option<u64>) -> Option<u64> {
            match (start, end) {
                (Some(start), Some(end)) if end >= start => Some(end - start),
                _ => None,
            }
        }

        /// One line for the "slowest rounds" list. Every instant is relative
        /// to the start of the round; `-` marks an instant that was not observed.
        pub fn describe(&self) -> String {
            let rel = |at: Option<u64>| match (self.started_us, at) {
                (Some(start), Some(at)) if at >= start => format!("+{}", at - start),
                _ => "-".to_owned(),
            };
            format!(
                "round {} trigger {:?}: request {} seal {} queued {} dispatched {} first_action {} send {} ack_poll {} applied {} end {}{}{}",
                self.round,
                self.trigger.map(|h| h.slot),
                rel(self.request_us),
                rel(self.seal_us),
                rel(self.queued_us),
                rel(self.dispatched_us),
                rel(self.first_action_us),
                rel(self.send_us),
                rel(self.ack_poll_us),
                rel(self.applied_us),
                rel(self.finished_us),
                self.aborted
                    .as_ref()
                    .map(|reason| format!(" aborted: {reason}"))
                    .unwrap_or_default(),
                self.rejected
                    .as_ref()
                    .map(|reason| format!(" rejected: {reason}"))
                    .unwrap_or_default(),
            )
        }
    }

    /// Per-round traces and the completion accounting of one scenario.
    #[derive(Debug, Default)]
    pub struct Analysis {
        pub rounds: Vec<RoundTrace>,
        pub completion: Completion,
    }

    /// The due instants of one Trigger, from its `trigger.fired` events: the
    /// first configured instant, then each event's `next_due_us`. A jump of
    /// more than one period counts the slots the scheduler skipped.
    pub fn due_chain(
        events: &[ObsEvent],
        handle: Handle,
        first_us: u64,
        period_us: u64,
    ) -> (Vec<u64>, usize) {
        let fired: Vec<u64> = events
            .iter()
            .filter(|e| e.kind == EventKind::TriggerFired && e.trigger == Some(handle))
            .filter_map(|e| e.data["next_due_us"].as_u64())
            .collect();
        let mut due = Vec::with_capacity(fired.len() + 1);
        let mut skipped = 0;
        let mut previous = first_us;
        due.push(first_us);
        for next in &fired {
            if *next > previous && period_us > 0 {
                skipped += ((*next - previous) / period_us).saturating_sub(1) as usize;
            }
            due.push(*next);
            previous = *next;
        }
        (due, skipped)
    }

    /// Why a round ended without a normal finish.
    fn classify(reason: &str) -> &'static str {
        let text = reason.to_ascii_lowercase();
        if text.contains("cancel") || text.contains("revok") || text.contains("withdraw") {
            "cancelled or revoked"
        } else if text.contains("time") || text.contains("deadline") {
            "timeout"
        } else if text.contains("stop") || text.contains("estop") {
            "stopping"
        } else if text.contains("transport") || text.contains("closed") || text.contains("stream") {
            "transport"
        } else if text.contains("protocol") || text.contains("parse") {
            "protocol"
        } else if text.contains("assembly") || text.contains("frame") || text.contains("observation") {
            "input assembly"
        } else {
            "other"
        }
    }

    /// Compatibility path for timestamp-only logs. Requires complete terminal
    /// events in poll order, including rejections. Prefer [`TimedDevice::analyze`]
    /// for partial snapshots and replies with no corresponding terminal.
    pub fn analyze(
        events: &[ObsEvent],
        requests: &[RequestLog],
        stream_events: &[EventLog],
        act_sends: &[SendLog],
        act_acks: &[u64],
    ) -> Analysis {
        let tickets: std::collections::HashSet<_> = act_sends.iter().map(|s| s.ticket).collect();
        let terminals = events.iter()
            .filter(|e| matches!(e.kind,
                EventKind::EffectApplied | EventKind::EffectRejected | EventKind::EffectUncertain))
            .filter_map(|e| e.data["ticket"].as_u64())
            .filter(|ticket| tickets.contains(ticket));
        let polls = if terminals.clone().count() == act_acks.len() {
            terminals.zip(act_acks.iter().copied()).collect()
        } else {
            Vec::new()
        };
        analyze_tickets(events, requests, stream_events, act_sends, &polls)
    }

    fn analyze_tickets(
        events: &[ObsEvent],
        requests: &[RequestLog],
        stream_events: &[EventLog],
        act_sends: &[SendLog],
        polls: &[(u64, u64)],
    ) -> Analysis {
        let sends: HashMap<_, _> = act_sends.iter().map(|s| (s.ticket, s)).collect();
        let mut polled = HashMap::new();
        for &(ticket, at) in polls {
            polled.entry(ticket).or_insert(at);
        }
        let mut rounds: BTreeMap<u64, RoundTrace> = BTreeMap::new();
        let mut assembled: Vec<u64> = Vec::new();
        let mut dispatched = 0;
        let mut applied = 0;
        let mut started = 0usize;
        let mut finished = 0usize;
        let mut aborted = 0usize;
        let mut reasons: BTreeMap<&'static str, usize> = BTreeMap::new();
        for event in events {
            let Some(round) = event.round else {
                continue;
            };
            let trace = rounds.entry(round).or_insert_with(|| RoundTrace {
                round,
                ..Default::default()
            });
            match &event.kind {
                EventKind::RoundStarted => {
                    started += 1;
                    trace.started_us = Some(event.at_us);
                    trace.trigger = event.trigger;
                }
                EventKind::RoundAssembled => {
                    assembled.push(round);
                    trace.input_tokens = event.data["input_tokens"].as_u64();
                    trace.missing_feeds = event.data["missing_feeds"]
                        .as_array()
                        .map_or(0, Vec::len);
                }
                EventKind::EffectQueued => {
                    trace.queued_us.get_or_insert(event.at_us);
                }
                EventKind::EffectDispatched => {
                    dispatched += 1;
                    if trace.dispatched_us.is_none() {
                        trace.dispatched_us = Some(event.at_us);
                        if let Some(ticket) = event.data["ticket"].as_u64() {
                            // A clipped bus can begin with the terminal of an
                            // earlier dispatch in this very same round.
                            trace.applied_us = None;
                            trace.ticket = Some(ticket);
                            trace.send_us = sends.get(&ticket).map(|s| s.at_us);
                            trace.ack_poll_us = polled.get(&ticket).copied();
                        }
                    }
                }
                EventKind::RoundFirstAction => {
                    trace.first_action_us.get_or_insert(event.at_us);
                }
                EventKind::EffectApplied => {
                    applied += 1;
                    if trace.ticket.is_none() || trace.ticket == event.data["ticket"].as_u64() {
                        trace.applied_us.get_or_insert(event.at_us);
                    }
                }
                EventKind::EffectRejected | EventKind::EffectUncertain => {
                    trace.rejected = event.data["reason"].as_str().map(str::to_owned);
                }
                EventKind::RoundFinished => {
                    finished += 1;
                    trace.finished_us = Some(event.at_us);
                }
                EventKind::RoundAborted => {
                    aborted += 1;
                    trace.finished_us = Some(event.at_us);
                    let reason = event.data["reason"].as_str().unwrap_or("(none)").to_owned();
                    *reasons.entry(classify(&reason)).or_default() += 1;
                    trace.aborted = Some(reason);
                }
                EventKind::FrameMissing => {
                    trace.frame_missing += 1;
                }
                EventKind::Other(name) if name == "intent.refused" => {
                    trace.refused += 1;
                }
                _ => {}
            }
        }
        let mut request_round: HashMap<usize, u64> = HashMap::new();
        for (index, round) in assembled.iter().enumerate() {
            request_round.insert(index, *round);
            if let (Some(trace), Some(request)) = (rounds.get_mut(round), requests.get(index)) {
                trace.request_us = Some(request.at_us);
            }
        }
        let mut sealed = 0usize;
        for event in stream_events {
            let Some(round) = request_round.get(&event.request) else {
                continue;
            };
            if !matches!(event.kind, "FunctionArgsDone" | "TextDelta" | "ItemDone") {
                continue;
            }
            let Some(trace) = rounds.get_mut(round) else {
                continue;
            };
            if trace.seal_us.is_none() {
                sealed += 1;
                trace.seal_us = Some(event.at_us);
                trace.seal_call = event.call.clone();
            }
        }
        let rounds: Vec<RoundTrace> = rounds.into_values().collect();
        let in_flight_at_stop = rounds
            .iter()
            .filter(|r| r.started_us.is_some() && r.finished_us.is_none())
            .count();
        Analysis {
            completion: Completion {
                scenario: String::new(),
                planned: started,
                started,
                // From the bus, so an arm with the probe switched off counts
                // the same way as one with it on.
                requests: assembled.len(),
                sealed,
                dispatched,
                applied,
                finished,
                aborted,
                in_flight_at_stop,
                skipped_periods: 0,
                coalesced: 0,
                reasons: reasons.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            },
            rounds,
        }
    }

    /// The `n` rounds with the largest `seal -> send` interval.
    pub fn slowest(rounds: &[RoundTrace], n: usize) -> Vec<String> {
        let mut ranked: Vec<(u64, &RoundTrace)> = rounds
            .iter()
            .filter_map(|r| r.span(r.seal_us, r.send_us).map(|v| (v, r)))
            .collect();
        ranked.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        ranked
            .into_iter()
            .take(n)
            .map(|(v, r)| format!("seal->send {v} us | {}", r.describe()))
            .collect()
    }

    /// The samples of one interval over every round that has both ends.
    pub fn spans(rounds: &[RoundTrace], pick: impl Fn(&RoundTrace) -> Option<u64>) -> Vec<u64> {
        rounds.iter().filter_map(pick).collect()
    }

    /// The completed-scenario accounting of one run, with the scenario name.
    pub fn completion_of(analysis: &Analysis, scenario: &str, planned: usize, skipped: usize) -> Completion {
        let mut completion = analysis.completion.clone();
        completion.scenario = scenario.to_owned();
        completion.planned = planned;
        completion.skipped_periods = skipped;
        completion
    }

    /// The same accounting for a chosen subset of rounds (one Trigger of a
    /// host that also ran other Triggers).
    pub fn completion_of_rounds(
        rounds: &[&RoundTrace],
        scenario: &str,
        planned: usize,
        skipped: usize,
    ) -> Completion {
        let has = |pick: fn(&RoundTrace) -> bool| rounds.iter().filter(|r| pick(r)).count();
        let mut reasons: BTreeMap<&'static str, usize> = BTreeMap::new();
        for round in rounds {
            if let Some(reason) = &round.aborted {
                *reasons.entry(classify(reason)).or_default() += 1;
            }
        }
        Completion {
            scenario: scenario.to_owned(),
            planned,
            started: has(|r| r.started_us.is_some()),
            requests: has(|r| r.request_us.is_some()),
            sealed: has(|r| r.seal_us.is_some()),
            dispatched: has(|r| r.dispatched_us.is_some()),
            applied: has(|r| r.applied_us.is_some()),
            finished: has(|r| r.finished_us.is_some() && r.aborted.is_none()),
            aborted: has(|r| r.aborted.is_some()),
            in_flight_at_stop: has(|r| r.started_us.is_some() && r.finished_us.is_none()),
            skipped_periods: skipped,
            coalesced: 0,
            reasons: reasons.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
        }
    }

    // ---- M1: Trigger due -> scheduling ------------------------------------

    /// M1. The real `Host::run` loop with a real clock, plus a no-wait arm in
    /// which the bench thread steps exactly at the deadline, which separates
    /// the wait mechanism from the scheduler itself.
    pub fn m1(opts: &Options, samples: usize) -> Section {
        let mut section = Section {
            load: load_samples(opts, "M1", 0),
            ..Default::default()
        };
        let period_ms = 20u64;

        // (a) the real loop.
        {
            let probe = Probe::new(true);
            let marks = Arc::new(Mutex::new(Vec::<u64>::new()));
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let bus = EventBus::new(1 << 18);
            let mut host = host_with(
                &probe,
                base_config(4),
                noop_registry(probe.clone(), Some(marks.clone())),
                None,
                device.clone(),
                bus.clone(),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            let first_ms = now / 1_000 + 20;
            let handle = host
                .register(
                    0,
                    Ring::Reactor,
                    Rights::ALL,
                    Arc::new(periodic_program(NOOP_PROGRAM, "noop", first_ms, period_ms)),
                    now,
                )
                .expect("the Trigger is registered");
            let stop = host.stop_handle();
            let watch = marks.clone();
            let watchdog = thread::spawn(move || {
                let started = Instant::now();
                while watch.lock().unwrap_or_else(PoisonError::into_inner).len() < samples
                    && started.elapsed() < Duration::from_secs(420)
                {
                    thread::sleep(Duration::from_millis(2));
                }
                stop.stop();
            });
            host.run();
            let _ = watchdog.join();
            let events = bus.snapshot(0);
            let started_at: Vec<u64> = events
                .iter()
                .filter(|e| e.kind == EventKind::RoundStarted && e.trigger == Some(handle))
                .map(|e| e.at_us)
                .collect();
            let (due, skipped) = due_chain(&events, handle, first_ms * 1_000, period_ms * 1_000);
            let mut latency = Vec::with_capacity(started_at.len());
            let mut backwards = 0;
            for (index, at) in started_at.iter().enumerate() {
                let Some(due) = due.get(index).copied() else {
                    break;
                };
                if *at < due {
                    backwards += 1;
                }
                latency.push(at.saturating_sub(due));
            }
            let analysis = device.analyze(&events, &[], &[]);
            section
                .completions
                .push(completion_of(&analysis, "M1 run loop", started_at.len() + skipped, skipped));
            if let Some(row) = Row::new(
                "M1 到期 → 开始调度",
                "宿主（run() 真实循环 + 真实时钟）",
                "Trigger 到期时刻（首个配置时刻 + k×周期，墙钟微秒）→ 调度它的那一步开始（round.started 的 at_us，即该步开始时读取的宿主时钟）",
                &latency,
            ) {
                section.rows.push(row.note(format!(
                    "≥100 µs: {}/{}；跳期 {}；时钟倒退 {}；周期 {} ms",
                    over(&latency, 100),
                    latency.len(),
                    skipped,
                    backwards,
                    period_ms
                )));
            }
            let reads = probe.clock_reads();
            section.note(format!(
                "M1 run 循环：宿主时钟被读取 {} 次（每遍两次：step 前与取期限前），轮次 {} 个",
                reads.len(),
                started_at.len()
            ));
            host.shutdown();
        }

        // (b) no wait: the bench thread steps exactly at the deadline.
        {
            let probe = Probe::new(true);
            let marks = Arc::new(Mutex::new(Vec::<u64>::new()));
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let bus = EventBus::new(1 << 16);
            let mut host = host_with(
                &probe,
                base_config(4),
                noop_registry(probe.clone(), Some(marks)),
                None,
                device.clone(),
                bus.clone(),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            let first_ms = now / 1_000 + 20;
            host.register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(periodic_program(NOOP_PROGRAM, "noop", first_ms, period_ms)),
                now,
            )
            .expect("the Trigger is registered");
            let mut due = first_ms * 1_000;
            let mut latency = Vec::with_capacity(samples);
            let mut step_cost = Vec::with_capacity(samples);
            let mut skipped = 0usize;
            let mut guard = 0usize;
            while latency.len() < samples && guard < samples * 4 {
                guard += 1;
                while probe.now_us() + 500 < due {
                    thread::sleep(Duration::from_micros(100));
                }
                if !settled(&host) {
                    settle(&mut host, &probe);
                }
                if probe.now_us() >= due {
                    skipped += 1;
                    due += period_ms * 1_000;
                    continue;
                }
                while probe.now_us() < due {
                    std::hint::spin_loop();
                }
                let at = probe.now_us();
                let started = Instant::now();
                let count = host.step(at);
                let cost = started.elapsed().as_micros() as u64;
                if count == 0 {
                    skipped += 1;
                } else {
                    latency.push(at - due);
                    step_cost.push(cost);
                }
                due += period_ms * 1_000;
            }
            let analysis = device.analyze(&bus.snapshot(0), &[], &[]);
            section.completions.push(completion_of(
                &analysis,
                "M1 no-wait arm",
                latency.len() + skipped,
                skipped,
            ));
            if let Some(row) = Row::new(
                "M1 到期 → 开始调度（无等待）",
                "宿主（基准线程在到期瞬间直接 step()，不含等待唤醒）",
                "同一到期时刻 → 基准线程进入 step() 的时刻（自旋到期的过冲）",
                &latency,
            ) {
                section.rows.push(row.note(format!(
                    "≥100 µs: {}/{}；因上一轮未结算而跳过的到期 {}",
                    over(&latency, 100),
                    latency.len(),
                    skipped
                )));
            }
            if let Some(row) = Row::new(
                "step() 自身耗时（调度步）",
                "宿主（到期 Trigger 在这一步被调度）",
                "step(now) 调用入口 → 返回；含设备轮询、调度、轮次开始、入队、运行器出队与线程启动",
                &step_cost,
            ) {
                section.rows.push(row);
            }
            host.shutdown();
        }
        section
    }

    // ---- M2: program event -> execution starts ----------------------------

    /// M2. `deliver` to the first line of a program, for a thread program and
    /// for a Kernel Program; and the pure-kernel arm `deliver -> enqueue ->
    /// next_program`.
    pub fn m2(opts: &Options, samples: usize) -> Section {
        let mut section = Section {
            load: load_samples(opts, "M2", 0),
            ..Default::default()
        };

        // (a) a thread program: the probe is the first line of its body.
        {
            let probe = Probe::new(true);
            let marks = Arc::new(Mutex::new(Vec::<u64>::new()));
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let bus = EventBus::new(1 << 16);
            let mut host = host_with(
                &probe,
                base_config(4),
                noop_registry(probe.clone(), Some(marks.clone())),
                None,
                device.clone(),
                bus.clone(),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            host.register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(external_program(
                    NOOP_PROGRAM,
                    "noop",
                    "bench",
                    Some(samples as u32 + 16),
                )),
                now,
            )
            .expect("the Trigger is registered");
            let mut latency = Vec::with_capacity(samples);
            let mut call_cost = Vec::with_capacity(samples);
            let pool_before = host.program_pool_metrics();
            for _ in 0..samples {
                let before = marks.lock().unwrap_or_else(PoisonError::into_inner).len();
                let t0 = probe.now_us();
                let started = host.deliver(external("bench"), t0);
                let t1 = probe.now_us();
                assert_eq!(started, 1, "one round started");
                settle(&mut host, &probe);
                let guard = marks.lock().unwrap_or_else(PoisonError::into_inner);
                assert_eq!(guard.len(), before + 1, "the program ran once");
                latency.push(guard[before].saturating_sub(t0));
                call_cost.push(t1 - t0);
                drop(guard);
            }
            let analysis = device.analyze(&bus.snapshot(0), &[], &[]);
            section
                .completions
                .push(completion_of(&analysis, "M2 thread program", samples, 0));
            let pool_note = match (pool_before, host.program_pool_metrics()) {
                (Some(before), Some(after)) => format!(
                    "；程序池线程创建 {} → {}，提交 {}，离开任务体 {}",
                    before.threads_created, after.threads_created, after.submitted, after.finished
                ),
                _ => "；程序池不可用".to_owned(),
            };
            if let Some(row) = Row::new(
                "M2 Program 事件 → 开始执行",
                "宿主（deliver() 直接驱动，同一线程）",
                "Host::deliver 入口（墙钟）→ 线程程序体的第一条语句（探针）",
                &latency,
            ) {
                section.rows.push(row.note(format!(
                    "≥100 µs: {}/{}{pool_note}",
                    over(&latency, 100),
                    latency.len()
                )));
            }
            if let Some(row) = Row::new(
                "M2 补充：deliver() 整个调用",
                "宿主（deliver() 直接驱动，同一线程）",
                "Host::deliver 入口 → 返回；含 program.started 的发射，是“开始执行”的上界",
                &call_cost,
            ) {
                section.rows.push(row);
            }
            host.shutdown();
        }

        // (b) a Kernel Program: the first externally visible instant after
        // `program.started` is the device submission.
        {
            let probe = Probe::new(true);
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let bus = EventBus::new(1 << 16);
            let mut host = host_with(
                &probe,
                base_config(4),
                ProgramRegistry::new(),
                None,
                device.clone(),
                bus.clone(),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            host.register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(external_program(
                    KERNEL_PROGRAM_ID,
                    "capture",
                    "bench",
                    Some(samples as u32 + 16),
                )),
                now,
            )
            .expect("the Trigger is registered");
            let sends = device.sends();
            let mut latency = Vec::with_capacity(samples);
            for _ in 0..samples {
                let before = sends.lock().unwrap_or_else(PoisonError::into_inner).len();
                let t0 = probe.now_us();
                let started = host.deliver(external("bench"), t0);
                assert_eq!(started, 1, "one round started");
                settle(&mut host, &probe);
                let guard = sends.lock().unwrap_or_else(PoisonError::into_inner);
                assert!(guard.len() > before, "the builtin reached the device");
                latency.push(guard[before].at_us.saturating_sub(t0));
                drop(guard);
            }
            let analysis = device.analyze(&bus.snapshot(0), &[], &[]);
            section
                .completions
                .push(completion_of(&analysis, "M2 Kernel Program", samples, 0));
            if let Some(row) = Row::new(
                "M2 Program 事件 → 开始执行（Kernel Program）",
                "宿主（deliver() 直接驱动，同一线程）",
                "Host::deliver 入口 → 设备桥提交该轮的内置动作（program.started 之后同一线程内的第一个外部可见时刻）",
                &latency,
            ) {
                section.rows.push(row.note(format!(
                    "≥100 µs: {}/{}",
                    over(&latency, 100),
                    latency.len()
                )));
            }
            host.shutdown();
        }

        // (c) the pure kernel.
        {
            let mut kernel = Kernel::new(4);
            assert!(kernel.install_program(NOOP_PROGRAM, limits(4, 8)));
            assert!(
                kernel
                    .export(
                        NOOP_PROGRAM,
                        "noop",
                        Entry {
                            access: Access::Concurrent(4.try_into().expect("non-zero")),
                            default: Policy::Ordered,
                            rights: Rights::ALL,
                        },
                    )
                    .is_some()
            );
            kernel
                .register_config(
                    0,
                    Ring::Reactor,
                    Rights::ALL,
                    Arc::new(external_program(
                        NOOP_PROGRAM,
                        "noop",
                        "bench",
                        Some(samples as u32 + 16),
                    )),
                    0,
                )
                .expect("the instance is registered");
            let mut latency = Vec::with_capacity(samples);
            for index in 0..samples {
                let now = 1_000 + index as u64;
                let started = Instant::now();
                let mut turns = kernel.deliver(external("bench"), now, |_| true);
                let turn = turns.pop().expect("one turn");
                kernel
                    .enqueue_program(Invocation {
                        turn,
                        event: index as u64,
                    })
                    .expect("the lane takes the invocation");
                let invocation = kernel
                    .next_program(NOOP_PROGRAM, now, |_| {})
                    .expect("the runner dequeues it");
                latency.push(started.elapsed().as_micros() as u64);
                kernel.finish(invocation.turn, Decision::Silent);
            }
            if let Some(row) = Row::new(
                "M2 Program 事件 → 开始执行（纯内核）",
                "纯内核（Kernel 公开 API）",
                "Kernel::deliver 入口 → Kernel::enqueue_program → Kernel::next_program 返回该调用",
                &latency,
            ) {
                section.rows.push(row);
            }
        }
        section
    }

    // ---- M3: prepared input -> model request ------------------------------

    /// M3. A model round with prepared blocks, from the start of the round to
    /// the call of `ModelTransport::stream`. Text only, text plus one image
    /// and text plus eight images, all staged as real JPEG data URLs.
    pub fn m3(opts: &Options, samples: usize) -> Section {
        let mut section = Section {
            load: load_samples(opts, "M3", 0),
            ..Default::default()
        };
        for (label, images) in [("只有文本", 0usize), ("文本 + 1 张图", 1), ("文本 + 8 张图", 8)] {
            let probe = Probe::new(true);
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let transport = TimedTransport::repeating(
                probe.clone(),
                vec![TimedStep::Event(click_call()), TimedStep::Event(completed())],
            );
            let bus = EventBus::new(1 << 16);
            let mut host = host_with(
                &probe,
                base_config(4),
                ProgramRegistry::new(),
                Some(transport.clone()),
                device.clone(),
                bus.clone(),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            let feeds = if images > 0 {
                vec![latest_feed(0)]
            } else {
                Vec::new()
            };
            host.register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(model_trigger(
                    None,
                    "bench",
                    Protocol::Functions,
                    "bench-model",
                    feeds,
                    1,
                    "look at the screen",
                )),
                now,
            )
            .expect("the Trigger is registered");
            if images > 0 {
                host.stage_for_live(staged_block(prepared_images(images, 1280, 720, 90), probe.now_us()));
            }
            let mut latency = Vec::with_capacity(samples);
            for _ in 0..samples {
                let t0 = probe.now_us();
                let started = host.deliver(external("bench"), t0);
                assert_eq!(started, 1, "one round started");
                settle(&mut host, &probe);
                let at = transport.last_request_us().expect("the request reached the transport");
                latency.push(at.saturating_sub(t0));
            }
            let requests = transport.request_logs();
            if images > 0 {
                assert!(
                    requests.iter().all(|request| request.images == images),
                    "every M3 staged request keeps its {images} images"
                );
            }
            let analysis = device.analyze(&bus.snapshot(0), &requests, &transport.event_logs());
            let images_seen = requests.last().map_or(0, |r| r.images);
            let tools = requests.last().map_or(0, |r| r.tools);
            section
                .completions
                .push(completion_of(&analysis, &format!("M3 {label}"), samples, 0));
            if let Some(row) = Row::new(
                &format!("M3 已准备好的输入 → 提交模型请求（{label}）"),
                "宿主（deliver() 直接驱动；不含等待唤醒）",
                "模型轮开始（deliver 入口，墙钟）→ 脚本化传输的 ModelTransport::stream 被调用",
                &latency,
            ) {
                section.rows.push(row.note(format!(
                    "≥1 ms: {}/{}；请求里图片 {} 张、工具 {} 个",
                    over(&latency, 1_000),
                    latency.len(),
                    images_seen,
                    tools
                )));
            }
            host.shutdown();
        }
        section
    }

    // ---- M4: complete instruction -> dispatch -----------------------------

    struct LoopRun {
        analysis: Analysis,
        skipped: usize,
        planned: usize,
    }

    /// One periodic model Trigger in the real loop: the stream waits 3 ms, then
    /// seals one instruction and completes.
    fn m4_loop(samples: usize, symbols: bool, instrumented: bool) -> LoopRun {
        m4_loop_with(samples, symbols, instrumented, 3, 20)
    }

    /// The same loop with the stream's wait and the Trigger's period chosen by
    /// the caller. A wait longer than a step puts the host to sleep before the
    /// instruction is sealed, which is the state a real model round is in.
    fn m4_loop_with(
        samples: usize,
        symbols: bool,
        instrumented: bool,
        wait_ms: u64,
        period_ms: u64,
    ) -> LoopRun {
        let probe = Probe::new(instrumented);
        let device = Arc::new(TimedDevice::recording(probe.clone()));
        let sealing = if symbols {
            TransportEvent::TextDelta("a".to_owned())
        } else {
            click_call()
        };
        let transport = TimedTransport::repeating(
            probe.clone(),
            vec![
                TimedStep::Wait(Duration::from_millis(wait_ms)),
                TimedStep::Event(sealing),
                TimedStep::Event(completed()),
            ],
        );
        let bus = EventBus::new(1 << 18);
        let mut host = host_with(
            &probe,
            base_config(4),
            ProgramRegistry::new(),
            Some(transport.clone()),
            device.clone(),
            bus.clone(),
        );
        observe_scene(&mut host, &probe);
        if symbols {
            host.kernel_mut().define_tool(
                "symbols",
                Offer::Symbol {
                    code: 'a',
                    action: Action::Click { x: 5, y: 6 },
                    label: "click".to_owned(),
                },
            );
        }
        let now = probe.now_us();
        let first_ms = now / 1_000 + 20;
        let protocol = if symbols {
            Protocol::Symbols
        } else {
            Protocol::Functions
        };
        let handle = host
            .register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(model_trigger(
                    Some((first_ms, period_ms)),
                    "",
                    protocol,
                    "bench-model",
                    Vec::new(),
                    1,
                    "look at the screen",
                )),
                now,
            )
            .expect("the Trigger is registered");
        let stop = host.stop_handle();
        let watch = bus.clone();
        let watchdog = thread::spawn(move || {
            let started = Instant::now();
            let mut subscription = watch.subscribe();
            let mut seen = 0usize;
            loop {
                for event in subscription.poll() {
                    if event.kind == EventKind::EffectDispatched {
                        seen += 1;
                    }
                }
                if seen >= samples || started.elapsed() > Duration::from_secs(420) {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            stop.stop();
        });
        host.run();
        let _ = watchdog.join();
        let events = bus.snapshot(0);
        let analysis = device.analyze(&events, &transport.request_logs(), &transport.event_logs());
        let (_due, skipped) = due_chain(&events, handle, first_ms * 1_000, period_ms * 1_000);
        let planned = analysis.completion.started + skipped;
        host.shutdown();
        LoopRun {
            analysis,
            skipped,
            planned,
        }
    }

    /// M4 with the host asleep when the instruction is sealed: the stream
    /// waits 30 ms and the Trigger fires every 40 ms, so the round that starts
    /// the stream has long returned to the wait when the sealing event arrives.
    pub fn m4_asleep(opts: &Options, samples: usize) -> Section {
        let mut section = Section {
            load: load_samples(opts, "M4 host asleep", 0),
            ..Default::default()
        };
        let run = m4_loop_with(samples, false, true, 30, 40);
        let rounds = &run.analysis.rounds;
        let total = spans(rounds, |r| r.span(r.seal_us, r.send_us));
        let wait = spans(rounds, |r| r.span(r.seal_us, r.dispatched_us));
        let in_step = spans(rounds, |r| r.span(r.dispatched_us, r.send_us));
        section
            .completions
            .push(completion_of(&run.analysis, "M4 host asleep", run.planned, run.skipped));
        if let Some(row) = Row::new(
            "M4a 完整流式指令 → 动作派发（宿主已睡）",
            "宿主（run() 真实循环；模型等待 30 ms、周期 40 ms）",
            "封口事件发出 → 设备桥提交（Device::send）",
            &total,
        ) {
            section.rows.push(row.note(format!(
                "≥100 µs: {}/{}；跳期 {}",
                over(&total, 100),
                total.len(),
                run.skipped
            )));
        }
        if let Some(row) = Row::new(
            "M4a 其中：唤醒与等待（宿主已睡）",
            "宿主（run() 真实循环）",
            "封口事件发出 → 派发它的那一步开始",
            &wait,
        ) {
            section.rows.push(row);
        }
        if let Some(row) = Row::new(
            "M4a 其中：步内处理（宿主已睡）",
            "宿主（run() 真实循环）",
            "派发它的那一步开始 → Device::send",
            &in_step,
        ) {
            section.rows.push(row);
        }
        section.slowest.extend(slowest(rounds, 3));
        section
    }

    /// The pure-kernel arm: seal one instruction and take the job out of the
    /// kernel, through `dispatch_next` (the guarded path the host uses) or
    /// through the legacy `next_job`.
    fn m4_kernel(samples: usize, symbols: bool, guarded: bool) -> Vec<u64> {
        let mut kernel = Kernel::new(4);
        kernel.define_tool("click", Offer::Direct(Builtin::Click));
        if symbols {
            kernel.define_tool(
                "symbols",
                Offer::Symbol {
                    code: 'a',
                    action: Action::Click { x: 5, y: 6 },
                    label: "click".to_owned(),
                },
            );
        }
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::External;
        config.source.external = Some(ExternalSpec {
            channel: "bench".to_owned(),
        });
        config.target.kind = TargetKind::Llm;
        config.inference.protocol = if symbols {
            Protocol::Symbols
        } else {
            Protocol::Functions
        };
        config.input.blocks = vec![BlockSpec {
            kind: BlockKind::Text,
            text: "look at the screen".to_owned(),
            ..Default::default()
        }];
        config.input.tools.tail = vec![if symbols { "symbols" } else { "click" }.to_owned()];
        config.lifecycle.renew_mode = RenewMode::Auto;
        config.limits.expires_at_us = Some(u64::MAX / 2);
        let handle = kernel
            .register_config(0, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
            .expect("the instance is registered");
        let protocol = if symbols {
            crate::inference::Protocol::Symbols
        } else {
            crate::inference::Protocol::Functions
        };
        let point = CachePoint::committed(Vec::new(), assembly::core_tools(), protocol)
            .expect("a committed prefix");
        assert!(kernel.bind_config_prompt(handle, point), "the prompt binds");
        let line = r#"{"after":[],"action":{"click":{"x":10,"y":20}}}"#;
        let mut latency = Vec::with_capacity(samples);
        for index in 0..samples {
            let now = 10_000 + index as u64;
            let turn = kernel
                .trigger(handle, external("bench"), now, || true)
                .expect("a round starts");
            let stream = kernel.open_stream(turn, now).expect("the stream opens");
            let started = Instant::now();
            let sealed = if symbols {
                kernel.symbol_delta(stream, 1, "a", now).map(|_| ())
            } else {
                kernel.tool_chunk(stream, 1, line.as_bytes(), true, now)
            };
            sealed.expect("the instruction is accepted");
            let ticket = if guarded {
                kernel
                    .dispatch_next(|| now, |_kernel, _job, _at| Submission::InFlight)
                    .expect("dispatch")
                    .expect("a job")
                    .0
            } else {
                kernel.next_job(now).expect("next_job").expect("a job").ticket
            };
            latency.push(started.elapsed().as_micros() as u64);
            kernel.job_done(ticket, true, now).expect("the receipt settles");
            kernel.close_stream(stream, now).expect("the stream closes");
            let back = kernel
                .collect_stream(stream, &mut Window::new(1))
                .expect("collected")
                .expect("the turn comes back");
            kernel.finish(back, Decision::Silent);
        }
        latency
    }

    /// M4. The real loop for a multi-parameter Functions call and for a
    /// single-character Symbols instruction, plus the pure-kernel arms.
    pub fn m4(opts: &Options, samples: usize) -> Section {
        let mut section = Section {
            load: load_samples(opts, "M4", 0),
            ..Default::default()
        };
        for (label, symbols) in [("多参数指令（Functions click {x,y}）", false), ("单字符指令（Symbols 'a'）", true)] {
            let run = m4_loop(samples, symbols, true);
            let rounds = &run.analysis.rounds;
            let total = spans(rounds, |r| r.span(r.seal_us, r.send_us));
            let wait = spans(rounds, |r| r.span(r.seal_us, r.dispatched_us));
            let in_step = spans(rounds, |r| r.span(r.dispatched_us, r.send_us));
            let ack_poll = spans(rounds, |r| r.span(r.send_us, r.ack_poll_us));
            let applied = spans(rounds, |r| r.span(r.send_us, r.applied_us));
            section
                .completions
                .push(completion_of(&run.analysis, &format!("M4 {label}"), run.planned, run.skipped));
            if let Some(row) = Row::new(
                &format!("M4 完整流式指令 → 动作派发（{label}）"),
                "宿主（run() 真实循环 + 真实时钟）",
                "传输层交付指令最后一个字节（脚本线程发送封口事件，墙钟）→ 设备桥提交（Device::send 被调用）",
                &total,
            ) {
                section.rows.push(row.note(format!(
                    "≥100 µs: {}/{}；跳期 {}",
                    over(&total, 100),
                    total.len(),
                    run.skipped
                )));
            }
            if let Some(row) = Row::new(
                &format!("M4 其中：唤醒与等待（{label}）"),
                "宿主（run() 真实循环）",
                "封口事件发出 → 派发它的那一步开始（effect.dispatched 的 at_us）",
                &wait,
            ) {
                section.rows.push(row);
            }
            if let Some(row) = Row::new(
                &format!("M4 其中：步内处理（{label}）"),
                "宿主（run() 真实循环）",
                "派发它的那一步开始 → Device::send：解析、封口入内核、预留、翻译、最终检查、提交",
                &in_step,
            ) {
                section.rows.push(row);
            }
            if let Some(row) = Row::new(
                &format!("补充：设备提交 → 回执被泵取到（{label}）"),
                "宿主（设备泵线程 + 记录型设备）",
                "Device::send → 设备泵的 poll 取到该 act 的回执",
                &ack_poll,
            ) {
                section.rows.push(row);
            }
            if let Some(row) = Row::new(
                &format!("补充：设备提交 → effect.applied（{label}）"),
                "宿主（设备泵线程 + 记录型设备）",
                "Device::send → 宿主结算回执并发出 effect.applied",
                &applied,
            ) {
                section.rows.push(row);
            }
            section.slowest.extend(slowest(rounds, 3));
        }
        let kernel_functions = m4_kernel(samples, false, true);
        let kernel_symbols = m4_kernel(samples, true, true);
        let kernel_pull = m4_kernel(samples, false, false);
        if let Some(row) = Row::new(
            "M4 完整指令 → 动作派发（纯内核，多参数）",
            "纯内核（Kernel 公开 API）",
            "Kernel::tool_chunk(..., end = true) 入口 → Kernel::dispatch_next 返回已提交的作业",
            &kernel_functions,
        ) {
            section.rows.push(row);
        }
        if let Some(row) = Row::new(
            "M4 完整指令 → 动作派发（纯内核，单字符）",
            "纯内核（Kernel 公开 API）",
            "Kernel::symbol_delta 入口 → Kernel::dispatch_next 返回已提交的作业",
            &kernel_symbols,
        ) {
            section.rows.push(row);
        }
        if let Some(row) = Row::new(
            "M4 完整指令 → 作业出队（纯内核，旧拉取路径）",
            "纯内核（Kernel 公开 API）",
            "Kernel::tool_chunk(..., end = true) 入口 → Kernel::next_job 返回作业",
            &kernel_pull,
        ) {
            section.rows.push(row);
        }
        section
    }

    // ---- T-PERF2 part 3 end ----

    // ---- M5: several Triggers at once -------------------------------------

    struct M5Run {
        light_m1: Vec<u64>,
        light_m2: Vec<u64>,
        light_m4: Vec<u64>,
        heavy: Vec<u64>,
        light_model: Handle,
        light_program: Handle,
        heavy_handles: Vec<Handle>,
        model_skipped: usize,
        program_skipped: usize,
        heavy_skipped: usize,
        analysis: Analysis,
        skipped: usize,
    }

    /// One light model Trigger (single character), one light program Trigger
    /// and `heavy` heavy model Triggers that each assemble a request with eight
    /// prepared images. The heavy rounds seal nothing: their cost is the
    /// assembly, so every act the device sees belongs to the light Trigger.
    fn m5_scenario(
        heavy: usize,
        duration: Duration,
        light_samples: usize,
        require_light_samples: bool,
    ) -> M5Run {
        let probe = Probe::new(true);
        let marks = Arc::new(Mutex::new(Vec::<u64>::new()));
        let device = Arc::new(TimedDevice::recording(probe.clone()));
        let transport = TimedTransport::new(probe.clone());
        transport.for_model(
            "light",
            vec![
                TimedStep::Wait(Duration::from_micros(300)),
                TimedStep::Event(TransportEvent::TextDelta("a".to_owned())),
                TimedStep::Event(completed()),
            ],
        );
        transport.for_model("heavy", vec![TimedStep::Event(completed())]);
        let bus = EventBus::new(1 << 19);
        let mut host = host_with(
            &probe,
            base_config(heavy + 2),
            noop_registry(probe.clone(), Some(marks.clone())),
            Some(transport.clone()),
            device.clone(),
            bus.clone(),
        );
        observe_scene(&mut host, &probe);
        host.kernel_mut().define_tool(
            "symbols",
            Offer::Symbol {
                code: 'a',
                action: Action::Click { x: 5, y: 6 },
                label: "click".to_owned(),
            },
        );
        let now = probe.now_us();
        let first_ms = now / 1_000 + 20;
        let light_model = host
            .register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(model_trigger(
                    Some((first_ms, 4)),
                    "",
                    Protocol::Symbols,
                    "light",
                    Vec::new(),
                    9,
                    "look at the screen",
                )),
                now,
            )
            .expect("the light model Trigger is registered");
        let light_program = host
            .register(
                1,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(periodic_program(NOOP_PROGRAM, "noop", first_ms, 4)),
                now,
            )
            .expect("the light program Trigger is registered");
        let mut heavy_handles = Vec::with_capacity(heavy);
        for index in 0..heavy {
            heavy_handles.push(
                host.register(
                    2 + index,
                    Ring::Reactor,
                    Rights::ALL,
                    Arc::new(model_trigger(
                        Some((first_ms, 10)),
                        "",
                        Protocol::Functions,
                        "heavy",
                        vec![latest_feed(0)],
                        1,
                        "look at the screen",
                    )),
                    now,
                )
                .expect("a heavy Trigger is registered"),
            );
        }
        host.stage_for_live(staged_block(prepared_images(8, 1280, 720, 90), probe.now_us()));
        let stop = host.stop_handle();
        let acts = device.sends();
        let watch_marks = marks.clone();
        let watchdog = thread::spawn(move || {
            let started = Instant::now();
            // A smoke run is short and its heavy=64 tier can sit in one
            // multi-second assembly pass. Stopping on time alone there left
            // the light program Trigger with no first-line mark (and M1/M4
            // with too few rounds), so the report lost a row. In smoke mode
            // keep the minimum duration but wait for one real light-model
            // act and one real program mark before stopping; the hard cap
            // still bounds a genuinely broken host.
            let hard_cap = duration + Duration::from_secs(20);
            loop {
                let count = acts
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .filter(|s| s.kind == "act")
                    .count();
                let elapsed = started.elapsed();
                if count >= light_samples || elapsed > duration {
                    if !require_light_samples || count >= light_samples {
                        break;
                    }
                    let marked = !watch_marks
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_empty();
                    if count > 0 && marked {
                        break;
                    }
                    if elapsed >= hard_cap {
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
            stop.stop();
        });
        host.run();
        let _ = watchdog.join();
        let events = bus.snapshot(0);
        let analysis = device.analyze(&events, &transport.request_logs(), &transport.event_logs());
        if heavy > 0 {
            let request_logs = transport.request_logs();
            let heavy_requests: Vec<_> = request_logs
                .iter()
                .filter(|request| request.model == "heavy")
                .collect();
            assert!(
                !heavy_requests.is_empty(),
                "M5 with {heavy} heavy Triggers measures heavy requests"
            );
            for request in &heavy_requests {
                assert_eq!(
                    request.images, 8,
                    "M5 heavy requests keep all eight prepared images"
                );
            }
        }
        let (model_due, model_skipped) = due_chain(&events, light_model, first_ms * 1_000, 4_000);
        let (program_due, program_skipped) = due_chain(&events, light_program, first_ms * 1_000, 4_000);
        let mut heavy_skipped = 0;
        for handle in &heavy_handles {
            heavy_skipped += due_chain(&events, *handle, first_ms * 1_000, 10_000).1;
        }
        let started_at: Vec<u64> = events
            .iter()
            .filter(|e| e.kind == EventKind::RoundStarted && e.trigger == Some(light_model))
            .map(|e| e.at_us)
            .collect();
        let light_m1: Vec<u64> = started_at
            .iter()
            .enumerate()
            .filter_map(|(index, at)| model_due.get(index).map(|due| at.saturating_sub(*due)))
            .collect();
        let program_started: Vec<u64> = events
            .iter()
            .filter(|e| e.kind == EventKind::RoundStarted && e.trigger == Some(light_program))
            .map(|e| e.at_us)
            .collect();
        let guard = marks.lock().unwrap_or_else(PoisonError::into_inner);
        let light_m2: Vec<u64> = guard
            .iter()
            .enumerate()
            .filter_map(|(index, at)| program_due.get(index).map(|due| at.saturating_sub(*due)))
            .collect();
        drop(guard);
        let _ = program_started;
        let light_m4 = spans(&analysis.rounds, |r| {
            (r.trigger == Some(light_model))
                .then(|| r.span(r.seal_us, r.send_us))
                .flatten()
        });
        let heavy_latency = spans(&analysis.rounds, |r| {
            heavy_handles
                .contains(&r.trigger.unwrap_or(Handle {
                    kernel: 0,
                    slot: usize::MAX,
                    generation: 0,
                }))
                .then(|| r.span(r.started_us, r.request_us))
                .flatten()
        });
        host.shutdown();
        M5Run {
            light_m1,
            light_m2,
            light_m4,
            heavy: heavy_latency,
            light_model,
            light_program,
            heavy_handles,
            model_skipped,
            program_skipped,
            heavy_skipped,
            analysis,
            skipped: model_skipped + program_skipped + heavy_skipped,
        }
    }

    /// M5. The light Trigger's M1, M2 and M4 next to 0, 1, 8 and 64 heavy
    /// Triggers, each of which assembles a request with eight prepared images.
    pub fn m5(opts: &Options) -> Section {
        let mut section = Section {
            load: load_samples(opts, "M5", 0),
            ..Default::default()
        };
        let duration = Duration::from_secs(if opts.repeats > 1 { 6 } else { 2 });
        let mut baseline: Option<(Stats, Stats, Stats)> = None;
        for heavy in [0usize, 1, 8, 64] {
            let run = m5_scenario(
                heavy,
                duration,
                opts.heavy_samples,
                opts.require_light_samples,
            );
            let base = baseline.map(|(a, b, c)| (Some(a), Some(b), Some(c)));
            // One completion line per Trigger class, so that the light
            // Trigger's numbers are not mixed with the heavy ones'.
            let rounds_of = |pick: &dyn Fn(&RoundTrace) -> bool| -> Vec<&RoundTrace> {
                run.analysis.rounds.iter().filter(|r| pick(r)).collect()
            };
            let light_model_rounds = rounds_of(&|r| r.trigger == Some(run.light_model));
            let light_program_rounds = rounds_of(&|r| r.trigger == Some(run.light_program));
            let heavy_rounds = rounds_of(&|r| {
                r.trigger.is_some_and(|h| run.heavy_handles.contains(&h))
            });
            section.completions.push(completion_of_rounds(
                &light_model_rounds,
                &format!("M5 N={heavy} 轻模型"),
                light_model_rounds.len() + run.model_skipped,
                run.model_skipped,
            ));
            section.completions.push(completion_of_rounds(
                &light_program_rounds,
                &format!("M5 N={heavy} 轻程序"),
                light_program_rounds.len() + run.program_skipped,
                run.program_skipped,
            ));
            section.completions.push(completion_of_rounds(
                &heavy_rounds,
                &format!("M5 N={heavy} 重"),
                heavy_rounds.len() + run.heavy_skipped,
                run.heavy_skipped,
            ));
            let delta = |samples: &[u64], reference: Option<Stats>| match (stats(samples), reference) {
                (Some(now), Some(reference)) => format!(
                    "相对无干扰 P50 {:+} µs / P99 {:+} µs",
                    now.p50_us as i64 - reference.p50_us as i64,
                    now.p99_us as i64 - reference.p99_us as i64
                ),
                _ => "无干扰基线".to_owned(),
            };
            if let Some(row) = Row::new(
                &format!("M5 轻 Trigger M1（N={heavy}）"),
                "宿主（run() 真实循环）",
                "轻模型 Trigger 到期 → 调度它的那一步开始",
                &run.light_m1,
            ) {
                section.rows.push(row.note(delta(&run.light_m1, base.as_ref().and_then(|b| b.0))));
            }
            if let Some(row) = Row::new(
                &format!("M5 轻 Trigger M2（N={heavy}）"),
                "宿主（run() 真实循环）",
                "轻程序 Trigger 到期 → 程序线程的第一条语句（到期事件 + 出队 + 线程启动）",
                &run.light_m2,
            ) {
                section.rows.push(row.note(delta(&run.light_m2, base.as_ref().and_then(|b| b.1))));
            }
            if let Some(row) = Row::new(
                &format!("M5 轻 Trigger M4（N={heavy}）"),
                "宿主（run() 真实循环）",
                "轻模型指令封口 → 设备桥提交（Device::send）",
                &run.light_m4,
            ) {
                section.rows.push(row.note(format!(
                    "{}；跳期 {}",
                    delta(&run.light_m4, base.as_ref().and_then(|b| b.2)),
                    run.skipped
                )));
            }
            if heavy > 0
                && let Some(row) = Row::new(
                    &format!("M5 重 Trigger 组装（N={heavy}）"),
                    "宿主（run() 真实循环）",
                    "重轮开始（round.started）→ ModelTransport::stream：每次组装带 8 张已准备图片的请求",
                    &run.heavy,
                )
            {
                section.rows.push(row);
            }
            if heavy == 0 {
                baseline = Some((
                    stats(&run.light_m1).unwrap_or_default(),
                    stats(&run.light_m2).unwrap_or_default(),
                    stats(&run.light_m4).unwrap_or_default(),
                ));
            }
            section.slowest.extend(slowest(&run.analysis.rounds, 2));
        }
        section.note(
            "M5：重轮只组装请求、不封口指令，所以设备上的每个 act 都属于轻 Trigger；重轮的动作派发不计入轻 Trigger 的 M4。",
        );
        section
    }

    // ---- M6: a long-context round next to a light one ---------------------

    fn big_text(bytes: usize) -> String {
        const WORDS: &[&str] = &[
            "screen", "target", "window", "button", "cursor", "region", "frame", "action", "state",
            "result", "history", "context", "prefix", "suffix", "budget", "token", "round",
            "trigger", "effect", "device",
        ];
        let mut text = String::with_capacity(bytes + 16);
        let mut index = 0;
        while text.len() < bytes {
            text.push_str(WORDS[index % WORDS.len()]);
            text.push(' ');
            index += 1;
        }
        text
    }

    /// Split the light Trigger's sealed→sent spans by whether the seal time
    /// falls inside any heavy round's started→stream window. The third vector
    /// is the matching seal timestamp for each outside sample; the live
    /// watchdog uses it to avoid treating a seal during a still-open heavy
    /// assembly as permanently outside (that window may close later).
    fn m6_light_categories(analysis: &Analysis, heavy: Handle, light: Handle) -> (Vec<u64>, Vec<u64>, Vec<u64>) {
        let windows: Vec<(u64, u64)> = analysis
            .rounds
            .iter()
            .filter(|r| r.trigger == Some(heavy))
            .filter_map(|r| Some((r.started_us?, r.request_us?)))
            .collect();
        let mut inside = Vec::new();
        let mut outside = Vec::new();
        let mut outside_seals = Vec::new();
        for round in analysis.rounds.iter().filter(|r| r.trigger == Some(light)) {
            let Some(sample) = round.span(round.seal_us, round.send_us) else {
                continue;
            };
            let seal = round.seal_us.unwrap_or(0);
            if windows.iter().any(|(start, end)| seal >= *start && seal <= *end) {
                inside.push(sample);
            } else {
                outside.push(sample);
                outside_seals.push(seal);
            }
        }
        (inside, outside, outside_seals)
    }
    /// M6. One heavy Trigger whose prefix carries about 100K tokens and whose
    /// request carries eight prepared images, next to a light Trigger that
    /// seals a single character. The light M4 is split by whether the sealing
    /// event landed inside a heavy round's assembly window.
    pub fn m6(opts: &Options) -> Section {
        let mut section = Section {
            load: load_samples(opts, "M6", 0),
            ..Default::default()
        };
        let duration = Duration::from_secs(if opts.repeats > 1 { 8 } else { 3 });
        let probe = Probe::new(true);
        let device = Arc::new(TimedDevice::recording(probe.clone()));
        let transport = TimedTransport::new(probe.clone());
        transport.for_model(
            "light",
            vec![
                TimedStep::Wait(Duration::from_micros(300)),
                TimedStep::Event(TransportEvent::TextDelta("a".to_owned())),
                TimedStep::Event(completed()),
            ],
        );
        transport.for_model("heavy", vec![TimedStep::Event(completed())]);
        let bus = EventBus::new(1 << 19);
        let mut host = host_with(
            &probe,
            base_config(4),
            ProgramRegistry::new(),
            Some(transport.clone()),
            device.clone(),
            bus.clone(),
        );
        observe_scene(&mut host, &probe);
        host.kernel_mut().define_tool(
            "symbols",
            Offer::Symbol {
                code: 'a',
                action: Action::Click { x: 5, y: 6 },
                label: "click".to_owned(),
            },
        );
        let now = probe.now_us();
        let first_ms = now / 1_000 + 20;
        // A configuration string is limited to 64 KiB, so the long context is
        // four text blocks of 60 KB: about 100K tokens at the estimator's 2.5
        // ASCII bytes per token. The warm-up round carries the text alone and
        // follows its own branch, so the text becomes the immutable prefix.
        let mut heavy_config = model_trigger(
            Some((first_ms, 50)),
            "",
            Protocol::Functions,
            "heavy",
            Vec::new(),
            1,
            "look at the screen",
        );
        heavy_config.context.follow = true;
        heavy_config.input.blocks = (0..4)
            .map(|index| BlockSpec {
                kind: BlockKind::Text,
                text: big_text(60_000 + index),
                ..Default::default()
            })
            .collect();
        let heavy = host
            .register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(heavy_config),
                now,
            )
            .expect("the heavy Trigger is registered");
        let light = host
            .register(
                1,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(model_trigger(
                    Some((first_ms, 4)),
                    "",
                    Protocol::Symbols,
                    "light",
                    Vec::new(),
                    9,
                    "look at the screen",
                )),
                now,
            )
            .expect("the light Trigger is registered");
        // Warm-up: the first heavy round commits the long text, so every later
        // round carries it as its immutable prefix. Wait for a commit of this
        // heavy Trigger only, while its configuration is still the initial
        // version and no heavy round remains in flight. Requiring the whole
        // host to be idle instead lets light rounds keep the host busy until
        // several heavy rounds have appended the long text again (each extra
        // warm round inflates every later prefix by another 68,597 tokens).
        let warm = bus.clone();
        let warm_version = host
            .kernel()
            .state(heavy)
            .map(|state| state.version())
            .expect("the heavy Trigger has a state");
        assert!(
            drive_until(&mut host, &probe, Duration::from_secs(20), |h| {
                h.kernel().state(heavy).map(|state| state.version()) == Some(warm_version)
                    && !h.rounds().iter().any(|round| round.source == heavy)
                    && warm.snapshot(0).iter().any(|event| {
                        event.kind == EventKind::RoundCommitted && event.trigger == Some(heavy)
                    })
            }),
            "the warm-up round of the heavy Trigger committed under its initial configuration"
        );
        let version = host
            .kernel()
            .state(heavy)
            .map(|state| state.version())
            .and_then(|version| version.next())
            .expect("a next configuration version");
        let mut short = model_trigger(
            Some((first_ms, 50)),
            "",
            Protocol::Functions,
            "heavy",
            vec![latest_feed(0)],
            1,
            "look at the screen",
        );
        // From here on the prefix stays as the warm-up left it: every round
        // sends the same 100K-token prefix plus eight prepared images.
        short.context.follow = false;
        short.limits.expires_at_us = Some(u64::MAX / 2);
        host.kernel_mut()
            .replace_config(heavy, Arc::new(short), version, probe.now_us())
            .expect("the short suffix replaces the long one");
        // The v2 configuration owns the feed: stage under its new scope after
        // the replacement, before the measured heavy rounds start.
        host.stage_for_live(staged_block(prepared_images(8, 1280, 720, 90), probe.now_us()));
        let stop = host.stop_handle();
        let acts = device.sends();
        let light_target = opts.heavy_samples * 4;
        let require_m6_samples = opts.require_light_samples;
        let watch_acts = acts.clone();
        let watch_device = device.clone();
        let watch_bus = bus.clone();
        let watch_transport = transport.clone();
        let watchdog = thread::spawn(move || {
            let started = Instant::now();
            // A fixed stop at the nominal window, or at a small act count,
            // can lose a whole M6 category under external load: a slow heavy
            // assembly may swallow every light seal, or heavy rounds may be
            // starved so no light seal lands inside a window. Smoke mode keeps
            // the real measurement running until both inside/outside have a
            // genuine sealed→sent sample, with a hard cap so a broken host
            // still terminates explicitly.
            let hard_cap = duration + Duration::from_secs(20);
            loop {
                let count = watch_acts
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .filter(|s| s.kind == "act")
                    .count();
                let elapsed = started.elapsed();
                if count >= light_target || elapsed > duration {
                    if !require_m6_samples {
                        break;
                    }
                    let events = watch_bus.snapshot(0);
                    let requests = watch_transport.request_logs();
                    let stream_events = watch_transport.event_logs();
                    let analysis = watch_device.analyze(&events, &requests, &stream_events);
                    let (inside, _, outside_seals) =
                        m6_light_categories(&analysis, heavy, light);
                    // A seal seen during a still-open heavy round could become
                    // inside once that round reaches ModelTransport::stream.
                    // Only count an outside sample whose seal predates every
                    // open heavy window (or there is no open window).
                    let earliest_open = analysis
                        .rounds
                        .iter()
                        .filter(|r| {
                            r.trigger == Some(heavy)
                                && r.started_us.is_some()
                                && r.request_us.is_none()
                                && r.finished_us.is_none()
                                && r.aborted.is_none()
                        })
                        .filter_map(|r| r.started_us)
                        .min();
                    let outside_stable = outside_seals
                        .iter()
                        .any(|seal| earliest_open.is_none_or(|start| *seal < start));
                    if !inside.is_empty() && outside_stable {
                        break;
                    }
                    if elapsed >= hard_cap {
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
            stop.stop();
        });
        host.run();
        let _ = watchdog.join();
        let events = bus.snapshot(0);
        let analysis = device.analyze(&events, &transport.request_logs(), &transport.event_logs());
        let tokens: Vec<u64> = analysis
            .rounds
            .iter()
            .filter(|r| r.trigger == Some(heavy))
            .filter_map(|r| r.input_tokens)
            .collect();
        // The replacement is the only configuration change; any heavy commit
        // at or before it would have appended the long text more than once.
        let changed_at = events
            .iter()
            .find(|event| {
                event.kind == EventKind::TriggerConfigChanged && event.trigger == Some(heavy)
            })
            .map(|event| event.at_us);
        let warm_commits = events
            .iter()
            .filter(|event| {
                event.kind == EventKind::RoundCommitted
                    && event.trigger == Some(heavy)
                    && changed_at.is_some_and(|at| event.at_us <= at)
            })
            .count();
        assert_eq!(
            warm_commits, 1,
            "exactly one heavy round may commit before its configuration is replaced"
        );
        let changed_at_us = changed_at.expect("the replacement emits a configuration change event");
        let requests_after = transport.request_logs();
        let heavy_requests_after: Vec<_> = requests_after
            .iter()
            .filter(|request| request.model == "heavy" && request.at_us >= changed_at_us)
            .collect();
        assert!(!heavy_requests_after.is_empty(), "M6 measures post-replacement heavy requests");
        for request in &heavy_requests_after {
            assert_eq!(request.images, 8, "every post-warmup M6 heavy request keeps its eight prepared images");
        }
        for round in analysis.rounds.iter().filter(|round| {
            round.trigger == Some(heavy) && round.request_us.is_some_and(|at| at >= changed_at_us)
        }) {
            assert_eq!(round.missing_feeds, 0, "post-warmup M6 heavy rounds report no missing feed");
        }
        let heavy_latency = spans(&analysis.rounds, |r| {
            (r.trigger == Some(heavy))
                .then(|| r.span(r.started_us, r.request_us))
                .flatten()
        });
        let (inside, outside, _) = m6_light_categories(&analysis, heavy, light);
        if opts.require_light_samples {
            assert!(
                !inside.is_empty(),
                "M6 smoke bounded wait hit its hard cap with no light seal inside a heavy assembly window (nominal {:?} + 20s; light rounds {}, heavy rounds {})",
                duration,
                analysis.rounds.iter().filter(|r| r.trigger == Some(light)).count(),
                analysis.rounds.iter().filter(|r| r.trigger == Some(heavy)).count(),
            );
            assert!(
                !outside.is_empty(),
                "M6 smoke bounded wait hit its hard cap with no light seal outside a heavy assembly window (nominal {:?} + 20s; light rounds {}, heavy rounds {})",
                duration,
                analysis.rounds.iter().filter(|r| r.trigger == Some(light)).count(),
                analysis.rounds.iter().filter(|r| r.trigger == Some(heavy)).count(),
            );
        }
        let mut all = inside.clone();
        all.extend(outside.iter().copied());
        let light_skipped = due_chain(&events, light, first_ms * 1_000, 4_000).1;
        let heavy_skipped = due_chain(&events, heavy, first_ms * 1_000, 50_000).1;
        let light_rounds: Vec<&RoundTrace> = analysis
            .rounds
            .iter()
            .filter(|r| r.trigger == Some(light))
            .collect();
        let heavy_rounds: Vec<&RoundTrace> = analysis
            .rounds
            .iter()
            .filter(|r| r.trigger == Some(heavy))
            .collect();
        section.completions.push(completion_of_rounds(
            &light_rounds,
            "M6 轻",
            light_rounds.len() + light_skipped,
            light_skipped,
        ));
        section.completions.push(completion_of_rounds(
            &heavy_rounds,
            "M6 重",
            heavy_rounds.len() + heavy_skipped,
            heavy_skipped,
        ));
        if let Some(row) = Row::new(
            "M6 重轮次组装（长前缀 + 8 张图）",
            "宿主（run() 真实循环）",
            "重轮开始（round.started）→ ModelTransport::stream",
            &heavy_latency,
        ) {
            let token_stats = stats(&tokens);
            section.rows.push(row.note(format!(
                "估算输入 token P50 {}（min {} / max {}；round.assembled 的 input_tokens）；配置切换前目标重轮提交 {} 次",
                token_stats.map_or(0, |s| s.p50_us),
                token_stats.map_or(0, |s| s.min_us),
                token_stats.map_or(0, |s| s.max_us),
                warm_commits
            )));
        }
        if let Some(row) = Row::new(
            "M6 轻 Trigger M4（全部）",
            "宿主（run() 真实循环）",
            "轻模型指令封口 → 设备桥提交（Device::send）",
            &all,
        ) {
            section.rows.push(row);
        }
        if let Some(row) = Row::new(
            "M6 轻 Trigger M4（封口落在重轮组装窗口内）",
            "宿主（run() 真实循环）",
            "同上；封口事件落在某个重轮的 round.started 与 ModelTransport::stream 之间",
            &inside,
        ) {
            section.rows.push(row.note(format!(
                "≥100 µs: {}/{}",
                over(&inside, 100),
                inside.len()
            )));
        }
        if let Some(row) = Row::new(
            "M6 轻 Trigger M4（封口在重轮组装窗口外）",
            "宿主（run() 真实循环）",
            "同上；封口事件不在任何重轮的组装窗口内",
            &outside,
        ) {
            section.rows.push(row);
        }
        section.slowest.extend(slowest(&analysis.rounds, 3));
        host.shutdown();
        section
    }

    // ---- M7: pre-roll encoding after the trigger --------------------------

    struct PreRollRun {
        /// Rounds that received a prepared block at the trigger.
        with_block: Vec<u64>,
        /// Rounds that found no block and sent a degraded, text-only request.
        without_block: Vec<u64>,
        rounds: usize,
        /// The model Trigger, so the completion counts only its rounds.
        handle: Handle,
        analysis: Analysis,
        skipped: usize,
        diagnostics: String,
    }

    /// One periodic model Trigger with a pre-roll window, in the real loop.
    /// `keep_awake` adds a 2 ms program Trigger, so that the loop steps between
    /// the encode and the deadline and collects the prepared block.
    #[allow(clippy::too_many_arguments)]
    fn preroll_run(
        samples: usize,
        lead_us: u64,
        idle_wake_us: u64,
        period_ms: u64,
        preroll_ms: u64,
        fps: f64,
        keep_awake: bool,
    ) -> PreRollRun {
        let probe = Probe::new(true);
        let scene = adapter::SceneInfo {
            url: "https://example.com/app".to_owned(),
            title: "Recording".to_owned(),
            foreground: true,
            visible: true,
            viewport: adapter::Viewport {
                w: 1280,
                h: 720,
                dpr: 1.0,
            },
            epoch: 1,
            revision: 1,
        };
        let device = Arc::new(
            TimedDevice::wrap(probe.clone(), Arc::new(RecordingDevice::new(scene)))
                .with_frames(FrameSource::synthetic(1280, 720, 7))
                // The device reports the region of its frames, as a real
                // adapter does: a block whose frames carry no geometry is
                // never handed to a round that expects one.
                .with_geometry(
                    ImageGeometry::new(
                        Rect {
                            x: 0,
                            y: 0,
                            width: 1280,
                            height: 720,
                        },
                        0,
                        0,
                        Scale::Device,
                        1.0,
                        1280,
                        720,
                        1280,
                        720,
                    )
                    .expect("the geometry is valid"),
                ),
        );
        let transport = TimedTransport::repeating(
            probe.clone(),
            vec![TimedStep::Event(click_call()), TimedStep::Event(completed())],
        );
        let mut config = base_config(4);
        config.preroll.lead_us = lead_us;
        config.clock.idle_wake_us = idle_wake_us;
        config.device.capture_quality = 90;
        let bus = EventBus::new(1 << 17);
        let mut host = host_with(
            &probe,
            config,
            noop_registry(probe.clone(), None),
            Some(transport.clone()),
            device.clone(),
            bus.clone(),
        );
        observe_scene(&mut host, &probe);
        let now = probe.now_us();
        let first_ms = now / 1_000 + 60;
        let handle = host
            .register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(model_trigger(
                    Some((first_ms, period_ms)),
                    "",
                    Protocol::Functions,
                    "preroll-model",
                    vec![preroll_feed(0, preroll_ms, fps)],
                    1,
                    "look at the screen",
                )),
                now,
            )
            .expect("the Trigger is registered");
        if keep_awake {
            host.register(
                1,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(periodic_program(NOOP_PROGRAM, "noop", first_ms, 2)),
                now,
            )
            .expect("the wake-up Trigger is registered");
        }
        let stop = host.stop_handle();
        let watch = bus.clone();
        let watchdog = thread::spawn(move || {
            let started = Instant::now();
            let mut subscription = watch.subscribe();
            let mut seen = 0usize;
            loop {
                for event in subscription.poll() {
                    if event.kind == EventKind::RoundStarted && event.trigger == Some(handle) {
                        seen += 1;
                    }
                }
                if seen >= samples || started.elapsed() > Duration::from_secs(180) {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            stop.stop();
        });
        host.run();
        let _ = watchdog.join();
        let events = bus.snapshot(0);
        let analysis = device.analyze(&events, &transport.request_logs(), &transport.event_logs());
        let model_rounds: Vec<&RoundTrace> = analysis
            .rounds
            .iter()
            .filter(|r| r.trigger == Some(handle))
            .collect();
        let with_block: Vec<u64> = model_rounds
            .iter()
            .filter(|r| r.missing_feeds == 0)
            .filter_map(|r| r.span(r.started_us, r.request_us))
            .collect();
        let without_block: Vec<u64> = model_rounds
            .iter()
            .filter(|r| r.missing_feeds > 0)
            .filter_map(|r| r.span(r.started_us, r.request_us))
            .collect();
        let skipped = due_chain(&events, handle, first_ms * 1_000, period_ms * 1_000).1;
        let rounds = model_rounds.len();
        let mut captured = 0usize;
        let mut selected = 0usize;
        let mut frame_missing = 0usize;
        let mut dropped: Vec<String> = Vec::new();
        let mut selected_data: Vec<String> = Vec::new();
        let mut missing_data: Vec<String> = Vec::new();
        for event in &events {
            match &event.kind {
                EventKind::FrameCaptured => captured += 1,
                EventKind::FrameSelected => {
                    selected += 1;
                    if selected_data.len() < 3 {
                        selected_data.push(format!("{}@{}", event.data, event.at_us));
                    }
                }
                EventKind::FrameMissing => {
                    frame_missing += 1;
                    if missing_data.len() < 4 {
                        missing_data.push(format!("{}@{} round {:?}", event.data, event.at_us, event.round));
                    }
                }
                EventKind::FrameDropped if dropped.len() < 4 => {
                    dropped.push(event.data.to_string());
                }
                _ => {}
            }
        }
        let diagnostics = format!(
            "预卷诊断：frame.captured {captured}，frame.selected {selected}，frame.missing {frame_missing}，frame.dropped {}；已选块 {}；缺帧事件 {}；停止时已提交 {} 块、已准备 {} 块",
            dropped.join(" / "),
            selected_data.join(" / "),
            missing_data.join(" / "),
            host.preroll().submitted(),
            host.preroll().prepared().len()
        );
        host.shutdown();
        PreRollRun {
            with_block,
            without_block,
            rounds,
            handle,
            analysis,
            skipped,
            diagnostics,
        }
    }

    /// M7. The cost of encoding after the trigger, measured three ways: the
    /// two calls `image_url` makes, a real pre-roll block delivered at the
    /// trigger, and how often a block is ready at all under the default and
    /// the tuned pre-roll settings.
    pub fn m7(opts: &Options) -> Section {
        let mut section = Section {
            load: load_samples(opts, "M7", 0),
            ..Default::default()
        };
        #[cfg(feature = "browser-host")]
        {
            for (width, height) in [(640u32, 480u32), (1280, 720)] {
                let pixels = FrameSource::synthetic(width, height, 3);
                let repeats = if width > 700 { 60 } else { 200 };
                let mut jpeg = Vec::with_capacity(repeats);
                let mut url = Vec::with_capacity(repeats);
                let mut bytes = 0;
                for index in 0..repeats + 4 {
                    let started = Instant::now();
                    let encoded =
                        crate::media::codec::encode_jpeg(&pixels.bytes, width, height, 90).expect("the frame encodes");
                    let first = started.elapsed().as_micros() as u64;
                    let started = Instant::now();
                    let text = format!("data:image/jpeg;base64,{}", crate::adapter::base64_encode(&encoded));
                    let second = started.elapsed().as_micros() as u64;
                    std::hint::black_box(&text);
                    bytes = encoded.len();
                    if index >= 4 {
                        jpeg.push(first);
                        url.push(second);
                    }
                }
                let mut total = jpeg.clone();
                for (index, value) in url.iter().enumerate() {
                    total[index] += value;
                }
                if let Some(row) = Row::new(
                    &format!("M7 预卷编码（{width}×{height}，质量 90）"),
                    "宿主（image_url 的两次调用，单独计时）",
                    "encode_jpeg(RGBA 像素) + base64 与 data URL 拼接；与 host/mod.rs 的 image_url 相同",
                    &total,
                ) {
                    section.rows.push(row.note(format!(
                        "JPEG {} 字节；JPEG P50 {} µs；Base64 与 URL P50 {} µs",
                        bytes,
                        stats(&jpeg).map_or(0, |s| s.p50_us),
                        stats(&url).map_or(0, |s| s.p50_us)
                    )));
                }
            }
        }
        #[cfg(not(feature = "browser-host"))]
        {
            section.untested(
                "M7 预卷编码（微基准）",
                "本构建没有 browser-host 特性，encode_jpeg 不可用",
            );
        }
        // The window is 200 ms at 10 fps (three instants) with the host's
        // default lead of 50 ms: the last instant is captured 50 ms before the
        // deadline, the block is handed to the encoder as soon as every
        // instant settled, and the encoder pool wakes the host when it is
        // done.
        let run = preroll_run(opts.heavy_samples.min(100), 50_000, 0, 200, 200, 10.0, false);
        // Only the model Trigger's rounds count: the wake-up Trigger's program
        // rounds share the bus and the round table.
        let model_rounds: Vec<&RoundTrace> = run
            .analysis
            .rounds
            .iter()
            .filter(|r| r.trigger == Some(run.handle))
            .collect();
        section.completions.push(completion_of_rounds(
            &model_rounds,
            "M7 pre-roll block",
            run.rounds + run.skipped,
            run.skipped,
        ));
        if let Some(row) = Row::new(
            "M7 预卷块已就绪 → 触发后到提交模型请求（有块）",
            "宿主（run() 真实循环；默认 lead_us 50000、200 ms 窗口 10 fps）",
            "模型轮开始（round.started）→ ModelTransport::stream；块由预卷线程池编码并完成 JPEG 与 Base64，触发时从就绪存储取 URL",
            &run.with_block,
        ) {
            section.rows.push(row.note(format!(
                "拿到块的轮次 {}/{}；块的 deadline 时点由提前捕获、在半个帧周期内的帧服务",
                run.with_block.len(),
                run.rounds
            )));
        }
        if let Some(row) = Row::new(
            "M7 对照：触发时没有块（降级为纯文本）",
            "宿主（run() 真实循环；同一配置）",
            "模型轮开始（round.started）→ ModelTransport::stream；没有块可取，组装降级并在请求里说明",
            &run.without_block,
        ) {
            section.rows.push(row);
        }
        section.note(run.diagnostics);
        for (label, lead, idle, awake) in [
            ("默认（lead_us 50000、idle_wake_us 0）", 50_000u64, 0u64, false),
            ("lead_us 0", 0, 0, false),
            ("lead_us 30000", 30_000, 0, false),
            ("默认 + idle_wake_us 500", 50_000, 500, false),
            ("默认 + 2 ms 唤醒 Trigger", 50_000, 0, true),
        ] {
            let check = preroll_run(12, lead, idle, 200, 200, 10.0, awake);
            section.note(format!(
                "M7 块就绪检查，{label}：{} 轮里 {} 轮在触发时拿到块",
                check.rounds,
                check.with_block.len()
            ));
        }
        // The lead is capped at half a frame period, so the frame rate decides
        // how much time the encoder has before the deadline.
        for fps in [10.0f64, 20.0, 30.0, 50.0] {
            let check = preroll_run(12, 50_000, 0, 200, 200, fps, false);
            section.note(format!(
                "M7 帧率检查，{fps} fps（lead 上限半个帧周期 {} µs）：{} 轮里 {} 轮在触发时拿到块",
                (1_000_000.0 / fps / 2.0) as u64,
                check.rounds,
                check.with_block.len()
            ));
        }
        section
    }

    // ---- the audit's stress scenarios -------------------------------------

    /// The audit's `chain` scenario: a periodic model Trigger whose stream
    /// waits 3 ms, emits `bursts` reasoning fragments, seals one click and
    /// completes. With `bursts = 0` this is the audit's `loop`, with
    /// `bursts = 32` its `burst`.
    pub fn stress(opts: &Options, bursts: usize, count: usize, period_ms: u64) -> Section {
        let name = format!("stress bursts={bursts} period={period_ms}ms count={count}");
        let mut section = Section {
            load: load_samples(opts, &name, 0),
            ..Default::default()
        };
        let probe = Probe::new(true);
        let device = Arc::new(TimedDevice::recording(probe.clone()));
        let mut script = vec![TimedStep::Wait(Duration::from_millis(3))];
        for _ in 0..bursts {
            script.push(TimedStep::Event(TransportEvent::ReasoningDelta("x".to_owned())));
        }
        script.push(TimedStep::Event(click_call()));
        script.push(TimedStep::Event(completed()));
        let transport = TimedTransport::repeating(probe.clone(), script);
        let bus = EventBus::new(1 << 17);
        let mut host = host_with(
            &probe,
            base_config(8),
            ProgramRegistry::new(),
            Some(transport.clone()),
            device.clone(),
            bus.clone(),
        );
        observe_scene(&mut host, &probe);
        let now = probe.now_us();
        let first_ms = now / 1_000 + 50;
        let mut config = model_trigger(
            Some((first_ms, period_ms)),
            "",
            Protocol::Functions,
            "stress-model",
            Vec::new(),
            1,
            "look at the screen",
        );
        config.limits.max_fires = Some(count as u32);
        let handle = host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), now)
            .expect("the Trigger is registered");
        let stop = host.stop_handle();
        let watch = bus.clone();
        let limit = Duration::from_millis(count as u64 * period_ms + 2_200);
        let watchdog = thread::spawn(move || {
            let started = Instant::now();
            let mut subscription = watch.subscribe();
            let mut seen = 0usize;
            while started.elapsed() < limit {
                for event in subscription.poll() {
                    if event.kind == EventKind::RoundStarted {
                        seen += 1;
                    }
                }
                if seen >= count {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_millis(30));
            stop.stop();
        });
        host.run();
        let _ = watchdog.join();
        let events = bus.snapshot(0);
        let analysis = device.analyze(&events, &transport.request_logs(), &transport.event_logs());
        let (due, skipped) = due_chain(&events, handle, first_ms * 1_000, period_ms * 1_000);
        let started_at: Vec<u64> = events
            .iter()
            .filter(|e| e.kind == EventKind::RoundStarted && e.trigger == Some(handle))
            .map(|e| e.at_us)
            .collect();
        let due_to_step: Vec<u64> = started_at
            .iter()
            .enumerate()
            .filter_map(|(index, at)| due.get(index).map(|due| at.saturating_sub(*due)))
            .collect();
        section
            .completions
            .push(completion_of(&analysis, &name, count, skipped));
        if let Some(row) = Row::new(
            &format!("压力（{bursts} 个推理片段）：到期 → 调度步"),
            "宿主（run() 真实循环）",
            "Trigger 到期 → 调度它的那一步开始",
            &due_to_step,
        ) {
            section.rows.push(row);
        }
        if let Some(row) = Row::new(
            &format!("压力（{bursts} 个推理片段）：调度步 → 提交模型请求"),
            "宿主（run() 真实循环）",
            "round.started → ModelTransport::stream",
            &spans(&analysis.rounds, |r| r.span(r.started_us, r.request_us)),
        ) {
            section.rows.push(row);
        }
        if let Some(row) = Row::new(
            &format!("压力（{bursts} 个推理片段）：完整指令 → 动作派发"),
            "宿主（run() 真实循环）",
            "封口事件发出 → Device::send",
            &spans(&analysis.rounds, |r| r.span(r.seal_us, r.send_us)),
        ) {
            section.rows.push(row.note(format!(
                "≥100 µs: {}/{}",
                over(&spans(&analysis.rounds, |r| r.span(r.seal_us, r.send_us)), 100),
                analysis.completion.dispatched
            )));
        }
        if let Some(row) = Row::new(
            &format!("压力（{bursts} 个推理片段）：设备提交 → 回执被泵取到"),
            "宿主（设备泵线程 + 记录型设备）",
            "Device::send → 设备泵的 poll 取到该 act 的回执",
            &spans(&analysis.rounds, |r| r.span(r.send_us, r.ack_poll_us)),
        ) {
            section.rows.push(row);
        }
        section.slowest.extend(slowest(&analysis.rounds, 5));
        let unfinished: Vec<String> = analysis
            .rounds
            .iter()
            .filter(|r| r.finished_us.is_none() || r.aborted.is_some())
            .map(RoundTrace::describe)
            .collect();
        if !unfinished.is_empty() {
            section.note(format!("压力（{bursts}）：未正常结束的轮次：{}", unfinished.join(" | ")));
        }
        host.shutdown();
        section
    }

    // ---- T-PERF2 part 4 end ----

    // ---- step stage attribution -------------------------------------------

    fn timed_steps(
        host: &mut Host,
        n: usize,
        mut clock: impl FnMut(usize) -> u64,
    ) -> Vec<u64> {
        let mut out = Vec::with_capacity(n);
        for index in 0..n {
            let now = clock(index);
            let started = Instant::now();
            host.step(now);
            out.push(started.elapsed().as_micros() as u64);
        }
        out
    }

    /// Steps on a manual clock until the host has no round left; returns the
    /// clock value the next step may use.
    fn settle_manual(host: &mut Host, mut now: u64) -> u64 {
        for _ in 0..400 {
            now += 100;
            host.step(now);
            if settled(host) {
                break;
            }
            thread::sleep(Duration::from_micros(50));
        }
        now
    }

    fn scene_of(width: u32, height: u32) -> adapter::SceneInfo {
        adapter::SceneInfo {
            url: "https://example.com/app".to_owned(),
            title: "Recording".to_owned(),
            foreground: true,
            visible: true,
            viewport: adapter::Viewport {
                w: width,
                h: height,
                dpr: 1.0,
            },
            epoch: 1,
            revision: 1,
        }
    }

    struct Workload {
        stage: &'static str,
        workload: &'static str,
        samples: Vec<u64>,
        note: String,
    }

    /// The `step()` cost of workloads that each contain one kind of work, and
    /// the spread of each workload over repeated groups. The difference
    /// against the idle step is deliberately not computed: under a loaded
    /// machine it is smaller than the spread between groups.
    pub fn stages(opts: &Options) -> Section {
        let mut section = Section {
            load: load_samples(opts, "stages", 0),
            ..Default::default()
        };
        let n = opts.samples.min(500);
        let mut groups: Vec<Vec<Workload>> = Vec::new();
        for _ in 0..opts.stage_repeats.max(1) {
        let mut workloads: Vec<Workload> = Vec::new();

        // Idle: nothing registered.
        {
            let probe = Probe::new(true);
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let mut host = host_with(
                &probe,
                base_config(8),
                ProgramRegistry::new(),
                None,
                device,
                EventBus::new(1 << 12),
            );
            observe_scene(&mut host, &probe);
            let started_before = crate::host::preroll::encode_threads_started();
            let joined_before = crate::host::preroll::encode_threads_joined();
            let samples = timed_steps(&mut host, n, |_| probe.now_us());
            workloads.push(Workload {
                stage: "空载",
                workload: "8 个槽位、无 Trigger、无在途工作",
                samples,
                note: format!(
                    "参考基准：停止句柄检查、设备泵取数、调度扫描、预卷规划与回收、配置事件、运行器、派发、发布最新帧；本组 {n} 步里编码线程启动 +{}、join +{}（进程累计 {} / {}）",
                    crate::host::preroll::encode_threads_started() - started_before,
                    crate::host::preroll::encode_threads_joined() - joined_before,
                    crate::host::preroll::encode_threads_started(),
                    crate::host::preroll::encode_threads_joined()
                ),
            });
            host.shutdown();
        }

        // Device events only.
        {
            let probe = Probe::new(true);
            let recording = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
            let device = Arc::new(TimedDevice::wrap(probe.clone(), recording.clone()));
            let mut config = base_config(8);
            config.device.idle_poll_us = 200;
            let mut host = host_with(
                &probe,
                config,
                ProgramRegistry::new(),
                None,
                device,
                EventBus::new(1 << 12),
            );
            observe_scene(&mut host, &probe);
            let mut samples = Vec::with_capacity(n);
            for index in 0..n {
                recording.push(DeviceMessage::Event(adapter::Event {
                    kind: adapter::EventKind::Scene,
                    epoch: None,
                    revision: None,
                    data: serde_json::json!({"probe": index}),
                }));
                thread::sleep(Duration::from_millis(1));
                let now = probe.now_us();
                let started = Instant::now();
                host.step(now);
                samples.push(started.elapsed().as_micros() as u64);
            }
            workloads.push(Workload {
                stage: "只有设备事件",
                workload: "每步前设备泵已取到一条主动事件",
                samples,
                note: "含 poll_device、场景折算与代际失效".to_owned(),
            });
            host.shutdown();
        }

        // Scheduling only: a due Trigger, its round starts and is queued.
        {
            let probe = Probe::new(true);
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let mut host = host_with(
                &probe,
                base_config(8),
                noop_registry(probe.clone(), None),
                None,
                device,
                EventBus::new(1 << 14),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            let first_ms = now / 1_000 + 20;
            let handle = host
                .register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(periodic_program(NOOP_PROGRAM, "noop", first_ms, 20)),
                now,
            )
            .expect("the Trigger is registered");
            let mut samples = Vec::with_capacity(n);
            let mut manual = now;
            let mut late = 0usize;
            for _ in 0..n {
                manual = settle_manual(&mut host, manual);
                let Some(due) = host.kernel().next_due_us(handle) else {
                    break;
                };
                let at = due.max(manual);
                let started = Instant::now();
                let count = host.step(at);
                samples.push(started.elapsed().as_micros() as u64);
                if count == 0 {
                    late += 1;
                }
                manual = at;
            }
            workloads.push(Workload {
                stage: "只有调度",
                workload: "每一步恰有一个到期的程序 Trigger",
                samples,
                note: format!(
                    "含到期扫描、ready、轮次开始、入队、运行器出队与线程启动；调度本身 ≈ 本行 − “线程启动”一行 − 空载行；未调度 {} 步",
                    late
                ),
            });
            host.shutdown();
        }

        // Thread start, the same operation the runner performs per round.
        {
            let mut samples = Vec::with_capacity(n);
            for _ in 0..n {
                let started = Instant::now();
                let handle = thread::Builder::new()
                    .name("bench-spawn".to_owned())
                    .spawn(|| {})
                    .expect("the thread starts");
                samples.push(started.elapsed().as_micros() as u64);
                let _ = handle.join();
            }
            workloads.push(Workload {
                stage: "线程启动（微基准）",
                workload: "std::thread::Builder::spawn 一个空闭包",
                samples,
                note: "调度本身 ≈ “只有调度”一行 − 本行 − 空载行".to_owned(),
            });
        }

        // Pre-roll planning and collection.
        for count in [1usize, 8, 64] {
            let probe = Probe::new(true);
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let mut host = host_with(
                &probe,
                base_config(count + 2),
                noop_registry(probe.clone(), None),
                None,
                device,
                EventBus::new(1 << 12),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            let first_ms = now / 1_000 + 10_000;
            for index in 0..count {
                let mut config = periodic_program(NOOP_PROGRAM, "noop", first_ms, 10_000);
                config.capture.feeds = vec![preroll_feed(0, 100, 80.0)];
                host.register(index, Ring::Reactor, Rights::ALL, Arc::new(config), now)
                    .expect("the Trigger is registered");
            }
            let mut manual = now;
            manual += 1;
            let started = Instant::now();
            host.step(manual);
            let first_plan = started.elapsed().as_micros() as u64;
            let samples = timed_steps(&mut host, n, |index| manual + index as u64 + 1);
            workloads.push(Workload {
                stage: "只有预卷规划",
                workload: match count {
                    1 => "K=1 个带预卷窗口（100 ms @ 80 fps，9 个时刻）的 Trigger，期限未到",
                    8 => "K=8 个带预卷窗口（100 ms @ 80 fps，9 个时刻）的 Trigger，期限未到",
                    _ => "K=64 个带预卷窗口（100 ms @ 80 fps，9 个时刻）的 Trigger，期限未到",
                },
                samples,
                note: format!("K = {count}；首次规划（建 {count}×9 个采集时刻）{first_plan} µs"),
            });
            host.shutdown();
        }

        // Pre-roll results arriving from the encoder pool.
        {
            let count = 64usize;
            let probe = Probe::new(true);
            let device = Arc::new(
                TimedDevice::wrap(
                    probe.clone(),
                    Arc::new(RecordingDevice::new(scene_of(320, 180))),
                )
                .with_frames(FrameSource::synthetic(320, 180, 1)),
            );
            let mut config = base_config(count + 2);
            config.preroll.lead_us = 5_000;
            config.clock.idle_wake_us = 500;
            let mut host = host_with(
                &probe,
                config,
                noop_registry(probe.clone(), None),
                None,
                device,
                EventBus::new(1 << 14),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            let first_ms = now / 1_000 + 100;
            for index in 0..count {
                let mut trigger = periodic_program(NOOP_PROGRAM, "noop", first_ms, 40);
                trigger.capture.feeds = vec![preroll_feed(0, 20, 50.0)];
                host.register(index, Ring::Reactor, Rights::ALL, Arc::new(trigger), now)
                    .expect("the Trigger is registered");
            }
            let mut manual = now;
            let mut samples = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(8);
            while samples.len() < n.min(400) && Instant::now() < deadline {
                manual += 500;
                let before = host.preroll().prepared().len();
                let started = Instant::now();
                host.step(manual);
                let cost = started.elapsed().as_micros() as u64;
                if host.preroll().prepared().len() > before {
                    samples.push(cost);
                }
                thread::sleep(Duration::from_micros(300));
            }
            workloads.push(Workload {
                stage: "只有预卷结果",
                workload: "64 个 Trigger 的预卷块陆续从编码线程池返回",
                samples,
                note: "只计已准备块数增加的那些步；帧为 320×180，格式 raw".to_owned(),
            });
            host.shutdown();
        }

        // Configuration events only.
        {
            let probe = Probe::new(true);
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let mut host = host_with(
                &probe,
                base_config(8),
                noop_registry(probe.clone(), None),
                None,
                device,
                EventBus::new(1 << 12),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            let first_ms = now / 1_000 + 10_000;
            let mut config = periodic_program(NOOP_PROGRAM, "noop", first_ms, 10_000);
            config.input.blocks = vec![BlockSpec {
                kind: BlockKind::Text,
                text: "v0".to_owned(),
                ..Default::default()
            }];
            let handle = host
                .register(0, Ring::Reactor, Rights::ALL, Arc::new(config.clone()), now)
                .expect("the Trigger is registered");
            let mut version = host
                .kernel()
                .state(handle)
                .map(|state| state.version())
                .expect("a version");
            let mut manual = now;
            let mut samples = Vec::with_capacity(n);
            for index in 0..n {
                let mut next = config.clone();
                next.input.blocks[0].text = format!("v{}", index + 1);
                version = version.next().expect("a next version");
                manual += 1;
                host.kernel_mut()
                    .replace_config(handle, Arc::new(next), version, manual)
                    .expect("the replacement is accepted");
                let started = Instant::now();
                host.step(manual);
                samples.push(started.elapsed().as_micros() as u64);
            }
            workloads.push(Workload {
                stage: "只有配置事件",
                workload: "每步前 replace_config 改一个文本块",
                samples,
                note: "含 drain_config_events 与 trigger.config_changed 的发射".to_owned(),
            });
            host.shutdown();
        }

        // The waiting queue: invocations a full lane handed back.
        for (label, retry_us, advance, steps) in [
            ("重试列表未到期（retry_us 1 s）", 1_000_000u64, 1u64, n),
            ("重试到期（retry_us 1 µs，每步 +10 µs）", 1, 10, n.min(200)),
        ] {
            let gate = Arc::new(AtomicBool::new(false));
            let probe = Probe::new(true);
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let mut config = base_config(8);
            config.programs.retry_us = retry_us;
            let mut host = host_with(
                &probe,
                config,
                blocking_registry(gate.clone()),
                None,
                device,
                EventBus::new(1 << 14),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            let mut trigger = external_program(BLOCK_PROGRAM, "block", "bench", Some(256));
            trigger.schedule.max_inflight = Some(128);
            host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), now)
                .expect("the Trigger is registered");
            for _ in 0..64 {
                host.deliver(external("bench"), now);
            }
            let manual = now;
            let samples = timed_steps(&mut host, steps, |index| {
                manual + (index as u64 + 1) * advance
            });
            workloads.push(Workload {
                stage: "只有等待队列",
                workload: match retry_us {
                    1 => "64 个调用：1 个在跑、1 个待出队、62 个被满队列退回（重试到期）",
                    _ => "64 个调用：1 个在跑、1 个待出队、62 个被满队列退回（重试未到期）",
                },
                samples,
                note: format!("{label}；步数 {}", steps),
            });
            gate.store(true, Ordering::Relaxed);
            host.shutdown();
        }

        // The model stream: one event per step.
        for (label, events) in [
            (
                "只有模型流（文本增量）",
                (0..n)
                    .map(|_| TimedStep::Event(TransportEvent::TextDelta("x".to_owned())))
                    .collect::<Vec<_>>(),
            ),
            (
                "模型流 + 动作派发（封口一条 speak）",
                (0..n)
                    .map(|index| {
                        TimedStep::Event(TransportEvent::FunctionArgsDone {
                            call_id: format!("s{index}"),
                            name: "speak".to_owned(),
                            arguments: r#"{"text":"x"}"#.to_owned(),
                        })
                    })
                    .collect::<Vec<_>>(),
            ),
        ] {
            let probe = Probe::new(true);
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let mut script = events;
            script.push(TimedStep::Event(completed()));
            let transport = TimedTransport::repeating(probe.clone(), script);
            let mut host = host_with(
                &probe,
                base_config(8),
                ProgramRegistry::new(),
                Some(transport),
                device,
                EventBus::new(1 << 14),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            let mut trigger = model_trigger(
                None,
                "bench",
                Protocol::Functions,
                "bench-model",
                Vec::new(),
                1,
                "look at the screen",
            );
            trigger.input.tools.tail = vec!["click".to_owned(), "speak".to_owned()];
            trigger.limits.max_fires = Some(1);
            host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), now)
                .expect("the Trigger is registered");
            let mut manual = now;
            host.deliver(external("bench"), manual);
            let mut samples = Vec::with_capacity(n);
            let deadline = Instant::now() + Duration::from_secs(120);
            while samples.len() < n && Instant::now() < deadline {
                let before = host.llm_rounds().first().map(|r| r.seq);
                manual += 100;
                let started = Instant::now();
                host.step(manual);
                let cost = started.elapsed().as_micros() as u64;
                let after = host.llm_rounds().first().map(|r| r.seq);
                match (before, after) {
                    (Some(before), Some(after)) if after > before => samples.push(cost),
                    (_, None) => break,
                    _ => {}
                }
                if settled(&host) {
                    break;
                }
            }
            workloads.push(Workload {
                stage: label,
                workload: "一轮已打开的模型流，每步恰好取走一个事件",
                samples,
                note: "只计取走事件的那一步".to_owned(),
            });
            host.shutdown();
        }

        // The program executor: requests a program thread sends to the host.
        for (program, function, label) in [
            (TEXT_PROGRAM, "text", "只有程序执行器（文本请求）"),
            (EFFECT_PROGRAM, "effect", "程序执行器 + 动作派发（effect 请求）"),
        ] {
            let probe = Probe::new(true);
            let device = Arc::new(TimedDevice::recording(probe.clone()));
            let mut host = host_with(
                &probe,
                base_config(8),
                chatter_registry(n),
                None,
                device,
                EventBus::new(1 << 14),
            );
            observe_scene(&mut host, &probe);
            let now = probe.now_us();
            host.register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(external_program(program, function, "bench", Some(1))),
                now,
            )
            .expect("the Trigger is registered");
            let mut manual = now;
            host.deliver(external("bench"), manual);
            let mut samples = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(120);
            while samples.len() < n && Instant::now() < deadline {
                let before = (
                    host.rounds().iter().map(|r| r.text.len()).sum::<usize>(),
                    host.bus().latest_seq(),
                );
                manual += 100;
                let started = Instant::now();
                host.step(manual);
                let cost = started.elapsed().as_micros() as u64;
                let after = (
                    host.rounds().iter().map(|r| r.text.len()).sum::<usize>(),
                    host.bus().latest_seq(),
                );
                if after.0 > before.0 || after.1 > before.1 {
                    samples.push(cost);
                }
                if settled(&host) {
                    break;
                }
            }
            workloads.push(Workload {
                stage: label,
                workload: "程序线程连续发请求，宿主每步处理",
                samples,
                note: "只计事件序号增加的步".to_owned(),
            });
            host.shutdown();
        }

        // Publishing the latest frame: a pointer copy behind a mutex.
        {
            let store = FrameStore::new();
            let frame = Arc::new(StoredFrame {
                id: 1,
                width: 4,
                height: 4,
                pixels: vec![0; 64],
                encoded: false,
                captured_us: 0,
                sequence: 1,
                scene: 1,
                geometry: Roi::new(0, 0, 4, 4).expect("a region"),
            });
            let mut nanos = Vec::with_capacity(n);
            for _ in 0..n {
                let started = Instant::now();
                store.publish(frame.clone());
                nanos.push(started.elapsed().as_nanos() as u64);
            }
            let median = stats(&nanos).map_or(0, |s| s.p50_us);
            workloads.push(Workload {
                stage: "只有发布最新帧（微基准）",
                workload: "FrameStore::publish(Arc 克隆)",
                samples: nanos.iter().map(|v| v / 1_000).collect(),
                note: format!("中位数 {median} ns；与 publish_latest 的指针复制同量级"),
            });
        }

        groups.push(workloads);
        }
        // Pool the samples of every group and report the median and the range
        // of the per-group P50. A share of the idle step is not reported.
        let mut order: Vec<(String, String)> = Vec::new();
        let mut pooled: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let mut p50s: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let mut p99s: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let mut notes: BTreeMap<String, String> = BTreeMap::new();
        for group in &groups {
            for workload in group {
                let key = format!("{}\u{1}{}", workload.stage, workload.workload);
                if !order.iter().any(|(stage, work)| stage == workload.stage && work == workload.workload) {
                    order.push((workload.stage.to_owned(), workload.workload.to_owned()));
                }
                pooled.entry(key.clone()).or_default().extend(workload.samples.iter().copied());
                if let Some(stats) = stats(&workload.samples) {
                    p50s.entry(key.clone()).or_default().push(stats.p50_us);
                    p99s.entry(key.clone()).or_default().push(stats.p99_us);
                }
                notes.entry(key).or_insert_with(|| workload.note.clone());
            }
        }
        for (stage, workload) in &order {
            let key = format!("{}\u{1}{}", stage, workload);
            let Some(pooled_stats) = stats(pooled.get(&key).map_or(&[][..], Vec::as_slice)) else {
                section.untested(stage, "没有取到样本");
                continue;
            };
            let p50 = stats(p50s.get(&key).map_or(&[][..], Vec::as_slice)).unwrap_or_default();
            let p99 = stats(p99s.get(&key).map_or(&[][..], Vec::as_slice)).unwrap_or_default();
            section.stages.push(StageRow {
                stage: stage.clone(),
                workload: workload.clone(),
                stats: pooled_stats,
                repeats: p50.count,
                p50_median_us: p50.p50_us,
                p50_min_us: p50.min_us,
                p50_max_us: p50.max_us,
                p99_median_us: p99.p50_us,
                note: notes.get(&key).cloned().unwrap_or_default(),
            });
        }
        section.note(
            "阶段归因：每个负载只含一类工作，每组重跑，表中是各组 P50 的中位与范围。差值法（相对空载步的增量与占比）在开发负载下不可用：组间波动大于阶段之间的差，所以不给占比。",
        );
        section.note(
            "“只有动作派发”没有独立负载：公开 API 下就绪的作业总在同一步里被派发，只能量“模型流 + 派发”与“程序执行器 + 派发”两条合并负载。",
        );
        section
    }

    // ---- the real adapter boundary ----------------------------------------

    fn browser_channel<'a>(args: &mut Vec<String>, channel: Option<&'a std::ffi::OsStr>) -> Option<&'a str> {
        let Some(channel) = channel.filter(|s| !s.is_empty()) else {
            // Keep the default invocation compatible with older adapters.
            return Some("chrome");
        };
        let name = channel.to_str().filter(|s| !s.trim().is_empty())?;
        args.extend(["--channel".to_owned(), name.to_owned()]);
        Some(name)
    }

    fn browser_note(requested: &str, caps: &Caps) -> String {
        // Only include short identifiers in the table, never arbitrary hello data.
        fn label(value: Option<&str>) -> &str {
            value.filter(|s| {
                !s.is_empty() && s.len() <= 128
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-/+".contains(&b))
            }).unwrap_or("?")
        }
        let engine = &caps.raw["engine"];
        format!(
            "requested={} channel={} product={} version={}",
            label(Some(requested)), label(engine["channel"].as_str()),
            label(engine["product"].as_str()), label(engine["version"].as_str()),
        )
    }

    #[test]
    fn cross_process_browser_channel_and_report_stay_distinct() {
        let mut args = vec!["--headless".to_owned()];
        assert_eq!(browser_channel(&mut args, None), Some("chrome"));
        assert_eq!(browser_channel(&mut args, Some("".as_ref())), Some("chrome"));
        assert_eq!(browser_channel(&mut args, Some("  ".as_ref())), None);
        assert_eq!(args, ["--headless"]);
        let requested = browser_channel(&mut args, Some("msedge".as_ref())).unwrap();
        assert_eq!(args, ["--headless", "--channel", "msedge"]);
        let mut caps = Caps::default();
        assert_eq!(browser_note(requested, &caps), "requested=msedge channel=? product=? version=?");
        caps.raw = serde_json::json!({"engine":{
            "channel":"other", "product":"Example/123.4", "version":"123.4"
        }});
        assert_eq!(browser_note(requested, &caps),
            "requested=msedge channel=other product=Example/123.4 version=123.4");
        caps.raw["engine"] = serde_json::json!({"channel":42,"product":"row|break\n","version":""});
        assert_eq!(browser_note(requested, &caps), "requested=msedge channel=? product=? version=?");
    }

    /// The cross-process boundary uses the selected headless Chromium channel
    /// and the fixture page, driven by the same host.
    pub fn cross_process(opts: &Options) -> Section {
        let mut section = Section {
            load: load_samples(opts, "cross-process", 0),
            ..Default::default()
        };
        // The adapter imports `playwright-core`, which Node resolves from the
        // script's own directory upwards. A worktree without `node_modules`
        // needs `HR_BENCH_BROWSER_DIR` to point at a `browser/` that has it.
        let dir = std::env::var_os("HR_BENCH_BROWSER_DIR")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .map(|root| root.join("browser"))
            });
        let (Some(dir), true) = (dir, opts.cross_process) else {
            section.untested("跨进程边界", "本次运行关闭了真实适配器");
            return section;
        };
        let adapter = dir.join("adapter.mjs");
        let fixture = dir.join("adapter-fixture.html");
        if !adapter.is_file() || !fixture.is_file() {
            section.untested(
                "跨进程边界",
                format!("找不到 {} 或 {}", adapter.display(), fixture.display()),
            );
            return section;
        }
        let probe = Probe::new(true);
        let url = match crate::adapter::local_file_url(&fixture) {
            Ok(url) => url,
            Err(error) => {
                section.untested("跨进程边界", format!("无法解析页面路径 {error}"));
                return section;
            }
        };
        let mut args = vec![
            adapter.to_string_lossy().into_owned(),
            "--url".to_owned(),
            url,
            "--headless".to_owned(),
        ];
        let channel = std::env::var_os("HRT_TEST_CHANNEL");
        let Some(requested) = browser_channel(&mut args, channel.as_deref()) else {
            section.untested("跨进程边界", "HRT_TEST_CHANNEL 必须是非空白的 Unicode 通道名");
            return section;
        };
        let spawned = crate::adapter::StdioAdapter::spawn_with(
            "node",
            &args,
            crate::adapter::StdioOptions {
                hello_timeout: Duration::from_secs(60),
                shutdown_timeout: Duration::from_secs(20),
                ..crate::adapter::StdioOptions::default()
            },
            probe.now_us(),
        );
        let adapter = match spawned {
            Ok(adapter) => Arc::new(adapter),
            Err(error) => {
                section.untested("跨进程边界", format!("适配器没有起来：{error}"));
                return section;
            }
        };
        let engine = browser_note(requested, &adapter.caps());
        let device = Arc::new(TimedDevice::wrap(probe.clone(), adapter.clone()));
        let transport = TimedTransport::repeating(
            probe.clone(),
            vec![
                TimedStep::Wait(Duration::from_millis(3)),
                TimedStep::Event(click_call()),
                TimedStep::Event(completed()),
            ],
        );
        let bus = EventBus::new(1 << 16);
        // The fixture page is a local file, and the default policy refuses the
        // `file:` scheme (S01). The cross-process arm measures the device
        // boundary, so it switches that one rule off and says so.
        let mut config = base_config(4);
        config.security.policy.set(Rule::UrlScheme, Mode::Off);
        let mut host = host_with(
            &probe,
            config,
            ProgramRegistry::new(),
            Some(transport.clone()),
            device.clone(),
            bus.clone(),
        );
        if !drive_until(&mut host, &probe, Duration::from_secs(60), |h| h.scene().observed) {
            section.untested("跨进程边界", "真实适配器没有回答场景请求");
            host.shutdown();
            adapter.shutdown();
            return section;
        }
        let now = probe.now_us();
        let first_ms = now / 1_000 + 20;
        host.register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(
                Some((first_ms, 50)),
                "",
                Protocol::Functions,
                "bench-model",
                Vec::new(),
                1,
                "look at the screen",
            )),
            now,
        )
        .expect("the Trigger is registered");
        let stop = host.stop_handle();
        let acts = device.sends();
        let samples = opts.heavy_samples.min(200);
        let watchdog = thread::spawn(move || {
            let started = Instant::now();
            loop {
                let count = acts
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .filter(|s| s.kind == "act")
                    .count();
                if count >= samples || started.elapsed() > Duration::from_secs(180) {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            stop.stop();
        });
        host.run();
        let _ = watchdog.join();
        let events = bus.snapshot(0);
        let analysis = device.analyze(&events, &transport.request_logs(), &transport.event_logs());
        section
            .completions
            .push(completion_of(&analysis, "cross-process", analysis.completion.started, 0));
        let refusals: Vec<String> = events
            .iter()
            .filter(|e| e.kind == EventKind::EffectRejected)
            .take(3)
            .map(|e| e.data.to_string())
            .collect();
        if !refusals.is_empty() {
            section.note(format!(
                "跨进程：{} 个效果被拒绝，前三条原因：{}；场景 foreground={} visible={} epoch={}",
                events
                    .iter()
                    .filter(|e| e.kind == EventKind::EffectRejected)
                    .count(),
                refusals.join(" / "),
                host.scene().foreground,
                host.scene().visible,
                host.scene().epoch
            ));
        }
        if let Some(row) = Row::new(
            "M4 完整流式指令 → 动作派发（跨进程）",
            "跨进程（node + headless browser + adapter-fixture.html）",
            "封口事件发出 → Device::send（写入适配器管道之前）",
            &spans(&analysis.rounds, |r| r.span(r.seal_us, r.send_us)),
        ) {
            section.rows.push(row.note(&engine));
        }
        if let Some(row) = Row::new(
            "设备提交 → 回执被泵取到（跨进程）",
            "跨进程（node + headless browser）",
            "Device::send → 设备泵的 poll 取到该 act 的回执",
            &spans(&analysis.rounds, |r| r.span(r.send_us, r.ack_poll_us)),
        ) {
            section.rows.push(row.note(&engine));
        }
        if let Some(row) = Row::new(
            "设备提交 → effect.applied（跨进程）",
            "跨进程（node + headless browser）",
            "Device::send → 宿主结算回执并发出 effect.applied",
            &spans(&analysis.rounds, |r| r.span(r.send_us, r.applied_us)),
        ) {
            section.rows.push(row.note(&engine));
        }
        if section.rows.is_empty() {
            section.note(engine);
        }
        section.slowest.extend(slowest(&analysis.rounds, 3));
        host.shutdown();
        adapter.shutdown();
        section
    }

    // ---- instrumentation overhead -----------------------------------------

    /// The same scenario with the recorders on and off. The two rows are
    /// computed from the event bus alone, so both arms measure the same thing.
    pub fn overhead(opts: &Options) -> Section {
        let mut section = Section {
            load: load_samples(opts, "overhead", 0),
            ..Default::default()
        };
        for on in [true, false] {
            let run = m4_loop(opts.samples.min(600), false, on);
            let rounds = &run.analysis.rounds;
            let lifetime = spans(rounds, |r| r.span(r.started_us, r.finished_us));
            if let Some(row) = Row::new(
                if on {
                    "埋点开销：轮次存续（埋点开）"
                } else {
                    "埋点开销：轮次存续（埋点关）"
                },
                "宿主（run() 真实循环）",
                "round.started → round.finished；两个分支都只读事件总线",
                &lifetime,
            ) {
                section.rows.push(row);
            }
            section.note(format!(
                "埋点{}：请求 {}、封口 {}、派发 {}、应用 {}",
                if on { "开" } else { "关" },
                run.analysis.completion.requests,
                run.analysis.completion.sealed,
                run.analysis.completion.dispatched,
                run.analysis.completion.applied
            ));
        }
        section
    }

    // ---- the whole run ----------------------------------------------------

    /// Every section of one run, in the order the report prints them. Short
    /// scenarios are repeated in interleaved groups.
    pub fn run_all(opts: &Options) -> Vec<(String, Section)> {
        let mut out: Vec<(String, Section)> = Vec::new();
        let spinners = if opts.saturate {
            std::thread::available_parallelism().map_or(4, |n| n.get())
        } else {
            0
        };
        let saturator = (spinners > 0).then(|| Saturator::start(spinners));
        let wanted = |name: &str| opts.only.as_ref().is_none_or(|prefix| name.starts_with(prefix.as_str()));
        let long = if opts.long_samples > 0 {
            opts.long_samples
        } else {
            opts.samples
        };
        if wanted("M1") {
            out.push(timed_section("M1", || m1(opts, long)));
        }
        if wanted("M2") {
            out.push(timed_section("M2", || m2(opts, long)));
        }
        if wanted("M3") {
            out.push(timed_section("M3", || m3(opts, long)));
        }
        if wanted("M4") {
            out.push(timed_section("M4", || m4(opts, long)));
        }
        if wanted("host-asleep") {
            out.push(timed_section("host-asleep", || m4_asleep(opts, long)));
        }
        for group in 0..opts.repeats.max(1) {
            let label = |name: &str| {
                if opts.repeats > 1 {
                    format!("{name} [组 {}]", group + 1)
                } else {
                    name.to_owned()
                }
            };
            if wanted("M5") {
                out.push(timed_section(&label("M5"), || m5(opts)));
            }
            if wanted("M6") {
                out.push(timed_section(&label("M6"), || m6(opts)));
            }
            if wanted("M7") {
                out.push(timed_section(&label("M7"), || m7(opts)));
            }
            if wanted("stress") {
                out.push(timed_section(&label("stress loop"), || {
                    stress(opts, 0, opts.stress_count, 100)
                }));
                out.push(timed_section(&label("stress burst"), || {
                    stress(opts, 32, opts.stress_count, 100)
                }));
            }
        }
        if wanted("stages") {
            out.push(timed_section("stages", || stages(opts)));
        }
        if wanted("overhead") {
            out.push(timed_section("overhead", || overhead(opts)));
        }
        if wanted("cross-process") {
            out.push(timed_section("cross-process", || cross_process(opts)));
        }
        if let Some(saturator) = saturator {
            saturator.stop();
        }
        if opts.first_only {
            out.truncate(1);
        }
        out
    }

    /// Runs one section and says on stderr when it starts and how long it took,
    /// so a long run shows its progress while the tables wait for the end.
    fn timed_section(name: &str, run: impl FnOnce() -> Section) -> (String, Section) {
        eprintln!("[perf] {name}: start");
        let started = Instant::now();
        let section = run();
        eprintln!("[perf] {name}: done in {:.1} s", started.elapsed().as_secs_f64());
        (name.to_owned(), section)
    }
}
