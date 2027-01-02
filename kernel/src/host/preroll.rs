//! Pre-roll: prepare the inputs of a round before its trigger deadline.
//!
//! The scheduler says when preparation starts (`Kernel::next_pre_roll_us`).
//! From there the host issues one `capture` request per instant of every
//! pre-roll window, stores the frames in the `media::Timeline`, and hands the
//! selected frames to an encoder thread pool — never to the scheduling thread.
//! The result is a [`PreparedBlock`] keyed by trigger, configuration version
//! and deadline. A round that finds a matching block uses it; a round that
//! does not samples live and reports what is missing. History that was not
//! captured is reported as missing and never synthesized.
//!
//! Three rules keep a block trustworthy:
//!
//! - **Geometry comes from the device.** A frame carries the region the device
//!   reported it covers. A device that reports none leaves its frames
//!   unlabelled: they are kept in a region of their own that no feed can name,
//!   and a block built from them is handed out only to a reader that says it
//!   accepts an unknown geometry.
//! - **A block's content is the specification of its version.** [`PreRoll::plan`]
//!   snapshots the feed; [`PreRoll::submit`] samples with the snapshot, never
//!   with the configuration that happens to be in effect when the block is
//!   built.
//! - **A capture that started after the deadline does not serve it.** The frame
//!   is kept for the next round, the instant is reported as missing with that
//!   reason, an event says so, and the instant is captured for once more.
use crate::{
    Handle, Kernel, Rights,
    adapter::{self, CaptureReply, CaptureRequest, Caret, Scale as AdapterScale},
    contract::config::{FeedSpec as ContractFeed, FeedWindow as ContractWindow},
    host::{
        Host,
        config::PreRollConfig,
        program::FrameStore,
        scene::SceneState,
    },
    media::{
        self,
        encode::{EncodeParams, EncodeRequest, Encoding},
        frame::{FrameView, InteractionEvent, InteractionKind, StoredFrame},
        ready::{
            FrameKind, InsertError, Invalidation, Payload, ReadyBlock, ReadyKey, ReadyStore,
            interaction_generation,
        },
        timeline::{self, Timeline},
    },
    obs::{EventBus, EventKind},
    roi::Roi,
};
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicUsize, Ordering},
    mpsc::{Receiver, Sender, channel},
};
use std::thread::JoinHandle;
use std::time::Duration;

mod geometry;
pub(crate) use geometry::feed_geometry;
pub use geometry::{BlockRequest, FrameGeometry, UnknownEncoding, key_of, media_feed};
use geometry::{
    adapter_scale, capture_region, expected_ready_geometry, is_reserved, key_of_parts, live_step,
    matches_requested, physical, ready_geometry, rect_of, snapped, snapshot_of, step_us,
};

/// Reason of an instant whose capture started after the deadline of its block.
const LATE_CAPTURE: &str = "LateCapture";
/// Reason of an instant whose frame carries no device-reported geometry.
const UNKNOWN_GEOMETRY: &str = "GeometryUnknown";
/// Reason of an instant whose capture reply was a device failure.
const CAPTURE_FAILED: &str = "CaptureFailed";
/// Reason of an instant whose capture reply never arrived.
const CAPTURE_TIMEOUT: &str = "CaptureTimeout";
const UNREPRESENTABLE_ROI: &str = "capture ROI cannot be represented in CSS pixels";
/// How long after its deadline a missing capture reply is still awaited. A
/// reply that has not arrived by then settles the instant as missing, so one
/// lost reply cannot starve the whole window.
const CAPTURE_REPLY_GRACE_US: u64 = 1_000_000;
/// Most rejected-frame diagnostics retained for the host inspector.
const DROPPED_DIAGNOSTICS: usize = 64;
/// Most interaction events kept in the host log. Older ones are dropped; they
/// are the ones farthest outside any glyph window.
const MAX_INTERACTION_RECORDS: usize = 4096;
/// Longest text kept for one key or text event, in characters, before the
/// glyph encoder's own 24-character display limit is applied.
const MAX_INTERACTION_TEXT: usize = 64;

/// One interaction observed by the trusted host, in the viewport coordinate
/// space of the device (`css_x`, `css_y` are CSS pixels, like adapter user
/// input). A voice span has no position. The scene generation lets the log
/// keep old-scene input out of a new scene's image.
#[derive(Debug, Clone, PartialEq)]
struct RecordedInteraction {
    kind: InteractionKind,
    /// Host monotonic microsecond instant the event was observed.
    at_us: u64,
    /// Scene generation at the instant of observation.
    scene: u64,
    /// Viewport CSS coordinates, when the event has a position (or a key
    /// event has a known pointer position to anchor its badge at).
    css: Option<(f64, f64)>,
    text: Option<String>,
    until_us: Option<u64>,
    /// True for a Voice record delivered with an explicit `until_us`. Such
    /// an end is authoritative and is never changed by span normalization;
    /// an ongoing (or automatically closed) span has `explicit_end == false`
    /// and its derived end is recomputed whenever a Voice record is added.
    explicit_end: bool,
}

/// One prepared input block: the encoded images of one feed for one deadline.
#[derive(Debug, Clone)]
pub struct PreparedBlock {
    pub trigger: Handle,
    /// Configuration version the block was prepared from.
    pub version: u64,
    pub deadline_us: u64,
    pub feed_id: String,
    /// Scene generation the frames belong to.
    pub scene_generation: u64,
    /// Physical-pixel region the frames of the block cover, as the device
    /// reported it. `None` when the device reported no geometry.
    pub geometry: Option<Roi>,
    /// Device pixel ratio the frames were captured at; `None` with an unknown
    /// geometry.
    pub dpr: Option<f64>,
    /// Scale the frames were captured at; `None` with an unknown geometry.
    pub scale: Option<AdapterScale>,
    /// Timeline frame ids, oldest first.
    pub frames: Vec<u64>,
    /// Encoded images, one per requested format, in the order of `formats`.
    pub images: Vec<media::frame::EncodedImage>,
    pub formats: Vec<String>,
    /// Positions without a frame, with the reason.
    pub missing: Vec<(String, String)>,
    pub truncated: bool,
    /// Positions the window asked for (the theoretical grid, or the latest slots).
    pub planned: usize,
    /// Positions that got a frame.
    pub filled: usize,
    /// Every planned position got a unique frame and nothing was missing or cut.
    pub complete: bool,
    /// Positions served by a frame that also served another position.
    pub duplicates: usize,
    /// Capture instants of the block's distinct frames, oldest first.
    pub frame_times_us: Vec<u64>,
    /// The formats the feed asked for, in configuration order.
    pub skipped_formats: Vec<(String, String)>,
    /// The image formats of this block, in the order of `images`.
    pub image_formats: Vec<String>,
    pub prepared_us: u64,
    /// Name of the thread the block was encoded on. Never the host thread.
    pub encoded_on: String,
    /// Fingerprint of the interaction events baked into a `glyph` image, or 0
    /// when the block has no glyph image or its glyph had no events. Part of
    /// the ready key so two overlays of the same frames never share a URL.
    pub interaction: u64,
    /// The JPEG quality actually used for this block's images and ready key:
    /// the declared `capture.feeds[*].quality` of the snapshot this block was
    /// sampled with. A view feed carries the host device capture quality in
    /// its snapshot; staged input blocks are not `PreparedBlock`s.
    pub quality: u8,
}

/// One capture the host planned for an instant of a pre-roll window.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Slot {
    trigger: Handle,
    version: u64,
    deadline_us: u64,
    feed: u32,
    instant_us: u64,
    geometry: Option<Roi>,
    scale: AdapterScale,
    /// How early before the instant the capture is requested: the configured
    /// lead, never more than half a frame period.
    lead_us: u64,
    /// Adapter ticket once the request was made.
    ticket: Option<adapter::Ticket>,
    /// Scene generation in which the capture request was issued. A reply
    /// that arrives after the scene moved belongs to the old scene and is
    /// never stored or published as the new scene's frame.
    generation: u64,
    settled: bool,
    /// The capture of this instant started after the deadline.
    late: bool,
    /// A remedial capture was already requested for this instant.
    remedial: bool,
    /// Waiting for the remedial capture.
    rearm: bool,
    /// Physical-pixel region the reply is expected to cover, computed from the
    /// request the host actually sent.
    expected: Option<Roi>,
    /// What the device reported about that frame, when the region it reported
    /// is the region that was requested.
    report: Option<FrameGeometry>,
    /// Label of that frame when the device reported no geometry.
    unknown: Option<Roi>,
    /// Why this instant has no frame although a capture was requested.
    failure: Option<&'static str>,
    /// A live sampling instant: its frame only feeds the timeline, never a
    /// prepared block of its own.
    live: bool,
}

/// One block whose frames are being encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BlockKey {
    trigger: Handle,
    version: u64,
    deadline_us: u64,
    feed: u32,
}

/// The frames of one trigger, version and feed whose device reported no
/// geometry. They share a region of their own, never a requested one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BucketKey {
    trigger: Handle,
    version: u64,
    feed: u32,
}

/// One continuous (live) sampling stream of a feed: the frames feed the shared
/// timeline for rounds that have no predictable deadline, or whose window is
/// not a pre-roll window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LiveKey {
    trigger: Handle,
    version: u64,
    feed: u32,
}

/// The sampling specification of one feed, as it was when its block was
/// planned. A block is sampled with this, whatever the configuration says
/// when the frames are in.
#[derive(Debug, Clone, PartialEq)]
struct FeedSnapshot {
    /// Configuration version the feed was read at.
    version: u64,
    /// Physical-pixel region the captures of the feed were requested for.
    requested: Option<Roi>,
    /// The feed as the timeline samples it.
    spec: timeline::FeedSpec,
    /// The formats the encoder is asked for.
    encodings: Vec<Encoding>,
}

struct EncodeJob {
    key: BlockKey,
    frames: Vec<Arc<StoredFrame>>,
    formats: Vec<Encoding>,
    params: EncodeParams,
    events: Vec<InteractionEvent>,
    scene_generation: u64,
    geometry: Option<Roi>,
    dpr: Option<f64>,
    scale: Option<AdapterScale>,
    /// What the device reported about the first frame of the block. A block
    /// whose frames carry no report is not put into the ready store.
    report: Option<FrameGeometry>,
    /// The quality passed to `encode_jpeg` for this block: the declared
    /// `capture.feeds[*].quality` from the snapshot (never the device's
    /// global capture-request quality).
    quality: u8,
    missing: Vec<(String, String)>,
    truncated: bool,
    planned: usize,
    filled: usize,
    complete: bool,
    duplicates: usize,
    frame_times_us: Vec<u64>,
    skipped_formats: Vec<(String, String)>,
    image_formats: Vec<String>,
    feed_id: String,
    prepared_us: u64,
    snapshot: Arc<FeedSnapshot>,
}

struct EncodeResult {
    key: BlockKey,
    images: Vec<media::frame::EncodedImage>,
    /// The same images, already JPEG + Base64, as ready blocks. Empty when the
    /// frames carry no device report.
    ready: Vec<ReadyBlock>,
    encoded_on: String,
    error: Option<String>,
    feed_id: String,
    scene_generation: u64,
    geometry: Option<Roi>,
    dpr: Option<f64>,
    scale: Option<AdapterScale>,
    frames: Vec<u64>,
    missing: Vec<(String, String)>,
    truncated: bool,
    planned: usize,
    filled: usize,
    complete: bool,
    duplicates: usize,
    frame_times_us: Vec<u64>,
    skipped_formats: Vec<(String, String)>,
    image_formats: Vec<String>,
    prepared_us: u64,
    formats: Vec<Encoding>,
    snapshot: Arc<FeedSnapshot>,
    interaction: u64,
}

struct EncodeTask {
    index: usize,
    format: Encoding,
    batch: Arc<EncodeBatch>,
    frames: Vec<Arc<StoredFrame>>,
    params: EncodeParams,
    events: Vec<InteractionEvent>,
    key: BlockKey,
    report: Option<FrameGeometry>,
    quality: u8,
    ids: Vec<u64>,
    feed_id: String,
    scene_generation: u64,
    captured_us: u64,
    interaction: u64,
}

struct BatchMeta {
    key: BlockKey,
    formats: Vec<Encoding>,
    scene_generation: u64,
    geometry: Option<Roi>,
    dpr: Option<f64>,
    scale: Option<AdapterScale>,
    missing: Vec<(String, String)>,
    truncated: bool,
    planned: usize,
    filled: usize,
    complete: bool,
    duplicates: usize,
    frame_times_us: Vec<u64>,
    skipped_formats: Vec<(String, String)>,
    image_formats: Vec<String>,
    feed_id: String,
    prepared_us: u64,
    ids: Vec<u64>,
    snapshot: Arc<FeedSnapshot>,
    interaction: u64,
}

struct BatchState {
    outcomes: Vec<Option<FormatOutcome>>,
    meta: Option<BatchMeta>,
}

/// All formats of one submitted block. Each format is one work item on the
/// pool; the worker that completes the last format hands the merged result to
/// the host. This uses the configured pool threads (including the second one
/// while the first is busy) without creating a thread per block.
struct EncodeBatch {
    state: Mutex<BatchState>,
    remaining: AtomicUsize,
    results: Sender<EncodeResult>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl EncodeBatch {
    fn finish(&self, index: usize, outcome: FormatOutcome) {
        let finished = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.outcomes[index] = Some(outcome);
            self.remaining.fetch_sub(1, Ordering::AcqRel) == 1
        };
        if !finished {
            return;
        }
        let (outcomes, meta) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                std::mem::take(&mut state.outcomes),
                state.meta.take().expect("the last format takes the batch metadata"),
            )
        };
        let encoded_on = std::thread::current().name().unwrap_or("unnamed").to_owned();
        let result = merge_outcomes(meta, outcomes, encoded_on);
        if self.results.send(result).is_ok() {
            if let Some(wake) = &self.wake {
                wake();
            }
        }
    }
}

/// A small pool of encoder threads. Encoding never runs on the host thread.
pub struct EncodePool {
    jobs: Sender<EncodeTask>,
    /// Dedicated lane for tiny reply-driven blocks: never shares FIFO with a
    /// slow/large general job, even when `preroll.encode_threads == 1`.
    tiny_jobs: Sender<EncodeTask>,
    results: Receiver<EncodeResult>,
    results_tx: Sender<EncodeResult>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    threads: Vec<JoinHandle<()>>,
    tiny_thread: Option<JoinHandle<()>>,
    /// Threads this pool joined when it was dropped. Shared with the pre-roll
    /// that owns the pool, so an owner can be told what was reclaimed.
    joined: Arc<AtomicUsize>,
}

/// Encoder threads started since the process began, and encoder threads
/// joined. A host that never submits an encode starts none; a host whose
/// pool is persistent starts them once and joins them when it is dropped.
static ENCODE_THREADS_STARTED: AtomicUsize = AtomicUsize::new(0);
static ENCODE_THREADS_JOINED: AtomicUsize = AtomicUsize::new(0);

/// Encoder threads started since the process began.
pub fn encode_threads_started() -> usize {
    ENCODE_THREADS_STARTED.load(Ordering::Relaxed)
}

/// Encoder threads joined since the process began.
pub fn encode_threads_joined() -> usize {
    ENCODE_THREADS_JOINED.load(Ordering::Relaxed)
}

impl EncodePool {
    pub fn new(threads: usize) -> Self {
        Self::with_counter(threads, Arc::new(AtomicUsize::new(0)), None)
    }

    /// The same pool, counting its joins in `joined` and waking the host's
    /// loop after every result it hands over.
    pub fn with_counter(
        threads: usize,
        joined: Arc<AtomicUsize>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let (jobs, job_rx) = channel::<EncodeTask>();
        let (tiny_jobs, tiny_job_rx) = channel::<EncodeTask>();
        let (result_tx, results) = channel::<EncodeResult>();
        let shared = Arc::new(Mutex::new(job_rx));
        // Warm-start barrier: the constructor returns only after every worker
        // thread has actually started. Pool prewarming runs during the capture
        // request step, so this scheduling cost is outside the reply->prepared
        // latency window and the workers are already schedulable when the job
        // arrives.
        let ready = Arc::new((Mutex::new(0usize), std::sync::Condvar::new()));
        let mut handles = Vec::new();
        for index in 0..threads.max(1) {
            let shared = shared.clone();
            let ready = ready.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("hr-encode-{index}"))
                .spawn(move || {
                    {
                        let (lock, cv) = &*ready;
                        let mut started = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        *started += 1;
                        cv.notify_all();
                    }
                    loop {
                        let task = {
                            let guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                            guard.recv()
                        };
                        let Ok(task) = task else { break };
                        let batch = task.batch.clone();
                        let format_index = task.index;
                        let outcome = run_format(task);
                        batch.finish(format_index, outcome);
                    }
                });
            if let Ok(handle) = spawned {
                ENCODE_THREADS_STARTED.fetch_add(1, Ordering::Relaxed);
                handles.push(handle);
            }
        }
        let tiny_thread = {
            let tiny_ready = ready.clone();
            std::thread::Builder::new()
                .name("hr-encode-tiny-0".to_owned())
                .spawn(move || {
                    {
                        let (lock, cv) = &*tiny_ready;
                        let mut started = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        *started += 1;
                        cv.notify_all();
                    }
                    loop {
                        let Ok(task) = tiny_job_rx.recv() else { break };
                        let batch = task.batch.clone();
                        let format_index = task.index;
                        let outcome = run_format(task);
                        batch.finish(format_index, outcome);
                    }
                })
                .ok()
        };
        if tiny_thread.is_some() {
            ENCODE_THREADS_STARTED.fetch_add(1, Ordering::Relaxed);
        }
        let ready_target = handles.len() + usize::from(tiny_thread.is_some());
        {
            let (lock, cv) = &*ready;
            let started = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let _started = cv.wait_while(started, |count| *count < ready_target)
                .unwrap_or_else(PoisonError::into_inner);
        }
        Self {
            jobs,
            tiny_jobs,
            results,
            results_tx: result_tx,
            wake,
            threads: handles,
            tiny_thread,
            joined,
        }
    }

    fn submit(&self, job: EncodeJob) -> bool {
        self.submit_to(job, false)
    }

    /// Tiny reply-driven blocks use the dedicated lane, never the general FIFO.
    fn submit_tiny(&self, job: EncodeJob) -> bool {
        self.submit_to(job, true)
    }

    fn submit_to(&self, job: EncodeJob, tiny: bool) -> bool {
        let EncodeJob {
            key, frames, formats, params, events, scene_generation, geometry, dpr, scale, report, quality,
            missing, truncated, planned, filled, complete, duplicates, frame_times_us, skipped_formats,
            image_formats, feed_id, prepared_us, snapshot,
        } = job;
        let ids: Vec<u64> = frames.iter().map(|frame| frame.id).collect();
        let captured_us = frames.last().map(|frame| frame.captured_us).unwrap_or(0);
        let interaction = if formats.contains(&Encoding::Glyph) {
            PreRoll::interaction_fingerprint(&events, captured_us)
        } else {
            0
        };
        let meta = BatchMeta {
            key, formats: formats.clone(), scene_generation, geometry, dpr, scale, missing, truncated,
            planned, filled, complete, duplicates, frame_times_us, skipped_formats, image_formats,
            feed_id: feed_id.clone(), prepared_us, ids: ids.clone(), snapshot, interaction,
        };
        if formats.is_empty() {
            let encoded_on = std::thread::current().name().unwrap_or("host").to_owned();
            let result = merge_outcomes(meta, Vec::new(), encoded_on);
            if self.results_tx.send(result).is_ok() {
                if let Some(wake) = &self.wake {
                    wake();
                }
                return true;
            }
            return false;
        }
        let batch = Arc::new(EncodeBatch {
            state: Mutex::new(BatchState {
                outcomes: (0..formats.len()).map(|_| None).collect(),
                meta: Some(meta),
            }),
            remaining: AtomicUsize::new(formats.len()),
            results: self.results_tx.clone(),
            wake: self.wake.clone(),
        });
        for (index, &format) in formats.iter().enumerate() {
            let task = EncodeTask {
                index,
                format,
                batch: batch.clone(),
                frames: frames.clone(),
                params: params.clone(),
                events: events.clone(),
                key,
                report: report.clone(),
                quality,
                ids: ids.clone(),
                feed_id: feed_id.clone(),
                scene_generation,
                captured_us,
                interaction,
            };
            let sent = if tiny { self.tiny_jobs.send(task) } else { self.jobs.send(task) };
            if sent.is_err() {
                return false;
            }
        }
        true
    }

    fn poll(&self) -> Vec<EncodeResult> {
        let mut out = Vec::new();
        while let Ok(result) = self.results.try_recv() {
            out.push(result);
        }
        out
    }
}

impl Drop for EncodePool {
    fn drop(&mut self) {
        // Dropping the sender ends every worker; the pool joins them.
        let (dead, _) = channel::<EncodeTask>();
        let _ = std::mem::replace(&mut self.jobs, dead.clone());
        let _ = std::mem::replace(&mut self.tiny_jobs, dead);
        if let Some(thread) = self.tiny_thread.take() {
            ENCODE_THREADS_JOINED.fetch_add(1, Ordering::Relaxed);
            let _ = thread.join();
        }
        for thread in self.threads.drain(..) {
            ENCODE_THREADS_JOINED.fetch_add(1, Ordering::Relaxed);
            self.joined.fetch_add(1, Ordering::Relaxed);
            let _ = thread.join();
        }
    }
}

/// Encoder parameter tag stored on `ReadyBlock` as provenance (the JPEG layout
/// changed from 4:4:4 to 4:2:0 at quality >= 90). Bump it when the algorithm
/// or its parameters change so diagnostics can tell which builder produced a
/// payload. It is **not** part of `ReadyKey`; `ReadyStore::insert/get/is_stale`
/// do not read it and changing this constant does not invalidate running
/// blocks. `ReadyStore` is in-process memory owned by one `Host`: a new Host
/// (and a restarted process running a new binary) starts empty, and within a
/// process this compile-time constant cannot produce mixed old/new layouts.
/// `Invalidation::All` remains the explicit emergency-stop/clear path; there
/// is no runtime migration or version-triggered eviction of old blocks.
const ENCODER_VERSION: u32 = 2;

/// The ready block of one encoded image: JPEG + Base64, made on the encoder
/// thread.
#[allow(clippy::too_many_arguments)]
fn ready_block(
    key: &BlockKey,
    feed_id: &str,
    ids: &[u64],
    report: &FrameGeometry,
    image: &media::frame::EncodedImage,
    format: Encoding,
    quality: u8,
    scene_generation: u64,
    captured_us: u64,
    interaction: u64,
) -> Result<ReadyBlock, String> {
    let jpeg = media::codec::encode_jpeg(&image.pixels, image.width, image.height, quality)
        .map_err(|cause| format!("{cause:?}"))?;
    let url = format!(
        "data:image/jpeg;base64,{}",
        crate::adapter::base64_encode(&jpeg)
    );
    let ready_key = key_of_parts(
        key.trigger,
        key.version,
        feed_id,
        ids,
        report,
        format.name(),
        quality,
        scene_generation,
        interaction,
    )
    .ok_or_else(|| format!("the ready key of format {} is not usable", format.name()))?;
    ReadyBlock::new(
        ready_key,
        FrameKind::Planned,
        Payload::Field(Arc::from(url)),
        [key.trigger],
        captured_us,
        key.deadline_us,
        ENCODER_VERSION,
    )
    .map_err(|cause| cause.to_string())
}

/// Result of one requested format in an encoder job.
enum FormatOutcome {
    Done {
        image: media::frame::EncodedImage,
        ready: Option<ReadyBlock>,
        name: &'static str,
    },
    Skipped { name: &'static str, reason: String },
    Failed(String),
}

fn run_format(task: EncodeTask) -> FormatOutcome {
    let EncodeTask {
        format, frames, params, events, key, report, quality, ids, feed_id, scene_generation,
        captured_us, interaction, ..
    } = task;
    // Decode/borrow this format's frames on this worker; stored raw frames are
    // borrowed, so no RGBA clone is needed before validation/encoding.
    let mut pixel_buffers: Vec<std::borrow::Cow<'_, [u8]>> = Vec::with_capacity(frames.len());
    for frame in &frames {
        match media::codec::rgba8(frame) {
            Ok(pixels) => pixel_buffers.push(pixels),
            Err(cause) => return FormatOutcome::Failed(format!("{cause:?}")),
        }
    }
    let views: Vec<FrameView<'_>> = frames
        .iter()
        .zip(pixel_buffers.iter())
        .filter_map(|(frame, pixels)| {
            FrameView::new(frame.width, frame.height, pixels.as_ref(), frame.captured_us, frame.sequence)
        })
        .collect();
    let request = EncodeRequest {
        frames: &views,
        format,
        params,
        events: &events,
    };
    match media::encode::encode(&request) {
        Ok(image) => {
            // Still on an encoder worker: the JPEG and the Base64 of the request
            // URL are made here, so the host thread never does them for a block
            // that was prepared in time.
            let ready = report.as_ref().and_then(|report| {
                ready_block(
                    &key,
                    &feed_id,
                    &ids,
                    report,
                    &image,
                    format,
                    quality,
                    scene_generation,
                    captured_us,
                    if format == Encoding::Glyph { interaction } else { 0 },
                )
                .ok()
            });
            FormatOutcome::Done {
                image,
                ready,
                name: format.name(),
            }
        }
        // One dynamic format that asks for more frames than the window offers
        // is reported on its own; the other formats of the same feed stay usable.
        Err(cause @ media::encode::EncodeError::TooFewFrames { .. }) => FormatOutcome::Skipped {
            name: format.name(),
            reason: format!("{cause:?}: {cause}"),
        },
        Err(cause) => FormatOutcome::Failed(format!("{cause}")),
    }
}

/// Merge per-format outcomes in configuration order, exactly like the former
/// sequential loop: the first fatal format ends assembly and keeps only the
/// images/ready blocks of earlier formats.
fn merge_outcomes(meta: BatchMeta, outcomes: Vec<Option<FormatOutcome>>, encoded_on: String) -> EncodeResult {
    let BatchMeta {
        key, formats, scene_generation, geometry, dpr, scale, missing, truncated, planned, filled,
        complete, duplicates, frame_times_us, skipped_formats, image_formats, feed_id, prepared_us,
        ids, snapshot, interaction,
    } = meta;
    let mut images = Vec::new();
    let mut ready = Vec::new();
    let mut error = None;
    let mut skipped_formats = skipped_formats;
    let mut image_formats = image_formats;
    for (index, outcome) in outcomes.into_iter().enumerate() {
        match outcome {
            Some(FormatOutcome::Done { image, ready: made, name }) => {
                if let Some(block) = made {
                    ready.push(block);
                }
                // A block that could not be built is no loss: the image itself
                // is sound, the block is delivered without a ready entry and the
                // host encodes it.
                images.push(image);
                image_formats.push(name.to_owned());
            }
            Some(FormatOutcome::Skipped { name, reason }) => skipped_formats.push((name.to_owned(), reason)),
            Some(FormatOutcome::Failed(cause)) => {
                error = Some(cause);
                break;
            }
            None => {
                error = Some(format!("encoder returned no outcome for format {index}"));
                break;
            }
        }
    }
    EncodeResult {
        key,
        images,
        ready,
        encoded_on,
        error,
        feed_id,
        scene_generation,
        geometry,
        dpr,
        scale,
        frames: ids,
        missing,
        truncated,
        planned,
        filled,
        complete,
        duplicates,
        frame_times_us,
        skipped_formats,
        image_formats,
        prepared_us,
        formats,
        snapshot,
        interaction,
    }
}

/// Wall-clock bound for the reply-driven readiness wait introduced by Round117.
/// The host may briefly wait for an encoder worker that is already running a
/// dependency-free JPEG/flow job of a fresh reply block due now; it never waits
/// for a device, model, network, or a job without a bounded wall deadline.
/// 250 ms is deliberately much larger than the measured ordinary 640x360 raw /
/// 1280x720 raw+flow encode so normal fresh replies complete deterministically,
/// while a stop/budget expiry returns bounded and fails closed with diagnostics.
pub const REPLY_READINESS_WALL_BUDGET: Duration = Duration::from_millis(250);

/// Pixel-format work units below which a submitted block is tiny: the
/// reply-driven same-instant wait may finish it before returning. Units are
/// `sum(frame pixels) * formats`; 64x48 x 11 frames x raw+flow = 67,584 < budget.
const TINY_ENCODE_UNITS: u64 = 128 * 1024;

/// Overflow-safe tiny classification. Any checked pixel/format overflow is
/// non-tiny (never wraps into a false tiny classification; no panic).
fn encode_work_is_tiny(frames: &[Arc<StoredFrame>], formats: usize) -> bool {
    let mut units = 0u64;
    for frame in frames {
        let Some(pixels) = u64::from(frame.width).checked_mul(u64::from(frame.height)) else { return false; };
        let Some(next) = units.checked_add(pixels) else { return false; };
        units = next;
    }
    units
        .checked_mul(formats as u64)
        .is_some_and(|total| total <= TINY_ENCODE_UNITS)
}

/// Round117 dependency predicate: only a non-tiny fresh-reply job whose
/// block deadline is due now AND whose own Trigger is startable due at this
/// instant can block the bounded wait. Earlier jobs, abandoned jobs, and an
/// unrelated slow/large job of another not-startable Trigger do not count.
fn due_reply_dependency(key: &BlockKey, now: u64, due_triggers: &[Handle], abandoned: &HashSet<BlockKey>) -> bool {
    key.deadline_us <= now
        && due_triggers.contains(&key.trigger)
        && !abandoned.contains(key)
}

fn due_reply_keys(inflight: &HashSet<BlockKey>, now: u64, due_triggers: &[Handle], abandoned: &HashSet<BlockKey>) -> Vec<BlockKey> {
    let mut keys: Vec<BlockKey> = inflight.iter().copied()
        .filter(|key| due_reply_dependency(key, now, due_triggers, abandoned))
        .collect();
    keys.sort_unstable_by_key(|key| (key.deadline_us, key.trigger.slot, key.feed));
    keys
}

/// The pre-roll state of one host.
pub struct PreRoll {
    config: PreRollConfig,
    frames: Arc<FrameStore>,
    timeline: Timeline,
    slots: Vec<Slot>,
    /// The first frame's CSS viewport at submission. The block can outlive
    /// the source pixels and their timeline reports, even during encoding.
    submitted: HashMap<BlockKey, Option<(u32, u32)>>,
    /// Blocks handed to the encoder whose result has not been collected yet.
    inflight: HashSet<BlockKey>,
    /// Snapshot identity of the job that owns each `inflight` key. A newer
    /// submission for the same key replaces it, so a stale result cannot clear
    /// the newer job's tracking.
    inflight_owners: HashMap<BlockKey, Arc<FeedSnapshot>>,
    /// Submitted tiny jobs whose result has not been collected yet. The
    /// deterministic same-instant finish waits only on this set, not on slow
    /// jobs or pending capture tickets.
    tiny_inflight: HashSet<BlockKey>,
    /// Non-tiny reply-driven jobs: they were submitted at the host instant a
    /// fresh capture reply was ingested. Only those whose deadline is due now
    /// participate in the bounded readiness wait; earlier/asynchronous jobs do
    /// not block a host step.
    reply_inflight: HashSet<BlockKey>,
    /// Keys for which the single bounded readiness wait already expired or was
    /// interrupted by Stop. Repeated same-instant steps must not wait again;
    /// the job remains in `inflight` and may still finish for a later round.
    readiness_abandoned: HashSet<BlockKey>,
    /// Blocks that were handled without an encode: a reader that lost VIEW, or
    /// a specification that is gone.
    skipped: HashSet<BlockKey>,
    prepared: Vec<PreparedBlock>,
    /// The encoder threads, created by the first block that is submitted and
    /// kept for the life of the host. A host that never encodes — no capture
    /// feed, no pre-roll window, nothing planned — starts no thread, and a
    /// host that does encode starts them once, not once per step.
    pool: Option<EncodePool>,
    /// How many times this pre-roll created an encoder pool. One for a host
    /// that encodes; zero for a host that never does.
    pools_created: usize,
    /// True when the pool was only warmed after its block's final capture
    /// ticket was issued and no block has been submitted yet. An emergency
    /// stop/clear before any submission discards that unused prewarm and
    /// rolls the logical pool count back, so a host that never encoded still
    /// ends with no encoder pool (old no-pool-on-estop invariant).
    prewarmed_unused: bool,
    /// Threads the pool joined when it was dropped. The pool is reclaimed
    /// with the host, never by a step, an emergency stop or a scene change.
    pool_joined: Arc<AtomicUsize>,
    next_frame: u64,
    /// Last frame id issued before the current host scene generation.
    /// The device epoch may stay the same across a viewport change.
    invalidated_through: u64,
    /// Frames by id. Each entry shares its immutable allocation with the
    /// timeline and any readers of that capture.
    shared: HashMap<u64, Arc<StoredFrame>>,
    /// Newest ordinary capture eligible for the program publisher. Watcher
    /// samples share the timeline but never enter this slot.
    latest: Option<Arc<StoredFrame>>,
    /// The id of the frame the host last published to program threads.
    published: Option<u64>,
    /// Scene generation the stored frames belong to.
    generation: u64,
    /// Frames the host received but could not store, oldest first.
    dropped: VecDeque<(u32, String)>,
    /// Capture tickets for slots this PreRoll discarded before the host could
    /// observe their timeout. The Host drains and forgets them in the bridge.
    forgotten_captures: Vec<adapter::Ticket>,
    /// The specification every planned block is sampled with.
    specs: HashMap<BlockKey, Arc<FeedSnapshot>>,
    /// Planned blocks whose feed names an encoding the media module does not
    /// know. Reported once, never captured for.
    unusable: HashSet<BlockKey>,
    /// What the device reported about a stored frame, by frame id.
    reported: HashMap<u64, FrameGeometry>,
    /// Stored frames whose device reported no geometry.
    unknown: HashSet<u64>,
    /// The reserved region of every unknown-geometry bucket, by owner.
    buckets: HashMap<BucketKey, i32>,
    /// How many buckets were ever reserved.
    bucket_seq: u64,
    /// The host's own stop handle: the encoder pool wakes it when a result is
    /// ready to be collected. `None` for the inert object a step takes out.
    wake: Option<super::StopHandle>,
    /// Blocks whose JPEG and Base64 the encoder pool already made, keyed by
    /// everything that isolates them (`docs/READY-BLOCKS.md`).
    ready: ReadyStore,
    /// Triggers that have a ready block, so that a reader which lost VIEW can
    /// be dropped from the store even when no configuration event says so.
    ready_readers: HashSet<Handle>,
    /// The next sampling instant of every continuous feed stream.
    live_due: HashMap<LiveKey, u64>,
    /// The physical region the device reported for the newest accepted frame
    /// of each continuous feed stream. An adapter snaps a capture request to
    /// the device pixel grid, so this region can sit up to one device pixel
    /// away from the requested ROI; live sampling matches the frames the
    /// stream actually produced, just as prepared blocks sample the region
    /// their own frames report.
    live_region: HashMap<LiveKey, Roi>,
    /// The view reservation token whose plans are currently held, per Trigger.
    /// A token change drops every slot, snapshot, prepared block and ready block
    /// of the reserved `VIEW_FEED_ID` for that Trigger before re-planning.
    view_seen: HashMap<Handle, u64>,
    /// Trusted interaction observations (adapter user input, voice spans),
    /// oldest first. Read only when a `glyph` image is built for a reader
    /// that holds VIEW; coordinates are mapped to that image's geometry.
    interactions: VecDeque<RecordedInteraction>,
    /// Last pointer position and the scene generation it was observed in.
    /// A key event has no coordinates of its own and anchors its badge here.
    last_pointer: Option<(u64, f64, f64)>,
    /// Host instant at which the last pre-roll capture reply was ingested.
    /// Used only to keep the tiny fast-finish grace on reply-driven blocks.
    last_ingest_us: Option<u64>,
}

impl Default for PreRoll {
    fn default() -> Self {
        Self::new(
            crate::host::config::HostConfig::default(),
            Arc::new(FrameStore::new()),
            None,
        )
    }
}

impl PreRoll {
    pub fn new(
        config: crate::host::config::HostConfig,
        frames: Arc<FrameStore>,
        wake: Option<super::StopHandle>,
    ) -> Self {
        let ready_capacity = config.preroll.capacity_bytes;
        Self {
            config: config.preroll,
            frames,
            timeline: Timeline::new(config.preroll.capacity_bytes, config.preroll.retention_us),
            slots: Vec::new(),
            submitted: HashMap::new(),
            inflight: HashSet::new(),
            inflight_owners: HashMap::new(),
            tiny_inflight: HashSet::new(),
            reply_inflight: HashSet::new(),
            readiness_abandoned: HashSet::new(),
            skipped: HashSet::new(),
            prepared: Vec::new(),
            pool: None,
            pools_created: 0,
            prewarmed_unused: false,
            pool_joined: Arc::new(AtomicUsize::new(0)),
            next_frame: 0,
            invalidated_through: 0,
            shared: HashMap::new(),
            latest: None,
            published: None,
            generation: 0,
            dropped: VecDeque::new(),
            forgotten_captures: Vec::new(),
            specs: HashMap::new(),
            unusable: HashSet::new(),
            reported: HashMap::new(),
            unknown: HashSet::new(),
            buckets: HashMap::new(),
            bucket_seq: 0,
            wake,
            ready: ReadyStore::new(ready_capacity),
            ready_readers: HashSet::new(),
            live_due: HashMap::new(),
            live_region: HashMap::new(),
            view_seen: HashMap::new(),
            interactions: VecDeque::new(),
            last_pointer: None,
            last_ingest_us: None,
        }
    }

    /// Drop everything planned, prepared and stored. An emergency stop leaves
    /// no capture behind. The encoder pool stays: its threads are idle, and
    /// the host reclaims them when it is dropped.
    pub fn clear(&mut self) {
        let forgotten: Vec<adapter::Ticket> = self.slots.iter().filter_map(|slot| slot.ticket).collect();
        self.forgotten_captures.extend(forgotten);
        if self.prewarmed_unused && self.submitted.is_empty() {
            // Drop and join the unused warm pool; nothing was ever encoded.
            self.pool = None;
            self.pools_created = 0;
        }
        self.prewarmed_unused = false;
        self.slots.clear();
        self.submitted.clear();
        self.inflight.clear();
        self.inflight_owners.clear();
        self.tiny_inflight.clear();
        self.reply_inflight.clear();
        self.readiness_abandoned.clear();
        self.skipped.clear();
        self.prepared.clear();
        self.shared.clear();
        self.latest = None;
        self.published = None;
        self.frames.clear();
        self.specs.clear();
        self.unusable.clear();
        self.reported.clear();
        self.unknown.clear();
        self.buckets.clear();
        self.ready.invalidate(Invalidation::All);
        self.ready_readers.clear();
        self.live_due.clear();
        self.live_region.clear();
        self.view_seen.clear();
        self.interactions.clear();
        self.dropped.clear();
        self.last_pointer = None;
        self.last_ingest_us = None;
    }

    /// Forget what can no longer be used: slots of a deadline that has passed,
    /// of a Trigger that stopped firing or was taken out of service, and
    /// prepared blocks older than the retention window.
    fn gc(&mut self, host: &Host, now: u64) {
        let retention = self.config.retention_us;
        // Ready blocks live as long as prepared blocks do.
        self.ready.invalidate(Invalidation::Expired {
            now_us: now.saturating_sub(retention),
        });
        let slots = std::mem::take(&mut self.slots);
        self.slots = slots
            .into_iter()
            .filter(|slot| {
                let live = host.kernel().config(slot.trigger).is_some();
                if slot.live {
                    // A live sampling instant lives only until its reply (or
                    // timeout) settles it; it is not a prepared block.
                    return (live || slot.ticket.is_some())
                        && (slot.ticket.is_some() || !slot.settled);
                }
                let kept = slot.deadline_us.saturating_add(retention) >= now;
                let firing = host.kernel().next_due_us(slot.trigger).is_some()
                    || slot.settled
                    || slot.ticket.is_some()
                    || slot.rearm;
                // A capture already on the wire is awaited even when its
                // Trigger retires meanwhile; its reply or the reply timeout
                // settles it and reports the result.
                // An unanswered capture must stay visible to the poll timeout
                // loop even when its short retention window has elapsed;
                // otherwise the slot disappears without forgetting its ticket.
                let keep = slot.ticket.is_some() || (kept && live && firing);
                if !keep && slot.rearm {
                    // The instant was waiting for a second capture that will
                    // not come: say so instead of dropping it silently.
                    emit_late_frame_missing(host, now, slot);
                }
                keep
            })
            .collect();
        self.live_region.retain(|key, _| {
            let version_matches = host
                .kernel()
                .state(key.trigger)
                .is_some_and(|state| state.version().get() == key.version);
            let feed_known = key.feed == crate::prompt::VIEW_FEED_ID
                || host
                    .kernel()
                    .config(key.trigger)
                    .is_some_and(|config| config.capture.feeds.iter().any(|feed| feed.id == key.feed));
            version_matches && feed_known
        });
        self.submitted
            .retain(|key, _| key.deadline_us.saturating_add(retention) >= now);
        self.skipped
            .retain(|key| key.deadline_us.saturating_add(retention) >= now);
        let prepared = std::mem::take(&mut self.prepared);
        self.prepared = prepared
            .into_iter()
            .filter(|block| block.deadline_us.saturating_add(retention) >= now)
            .collect();
        self.specs
            .retain(|key, _| key.deadline_us.saturating_add(retention) >= now);
        self.unusable
            .retain(|key| key.deadline_us.saturating_add(retention) >= now);
        // Keep the unknown-geometry bucket of the effective configuration and
        // of any old-version slot that may still receive a reply. Other
        // versions are unreachable and would otherwise accumulate forever
        // across configuration edits.
        let slot_versions: HashSet<(Handle, u64)> =
            self.slots.iter().map(|slot| (slot.trigger, slot.version)).collect();
        self.buckets.retain(|key, _| {
            slot_versions.contains(&(key.trigger, key.version))
                || (host.kernel().config(key.trigger).is_some()
                    && host
                        .kernel()
                        .state(key.trigger)
                        .is_some_and(|state| state.version().get() == key.version))
        });
        let expired = self.timeline.expire(now);
        let _ = expired;
        // Frames the timeline dropped are no longer shared either.
        let live: HashSet<u64> = self.timeline.frames().map(|frame| frame.id).collect();
        self.shared.retain(|id, _| live.contains(id));
        self.reported.retain(|id, _| live.contains(id));
        self.unknown.retain(|id| live.contains(id));
        // Interaction observations older than the frame retention can never
        // fall inside a glyph window of a stored frame again.
        let keep_interactions = retention.saturating_add(2_000_000);
        self.interactions
            .retain(|record| record.at_us.saturating_add(keep_interactions) >= now);
        self.last_pointer = self
            .last_pointer
            .filter(|(scene, _, _)| *scene == self.generation);
    }

    pub fn timeline(&self) -> &Timeline {
        &self.timeline
    }

    pub fn prepared(&self) -> &[PreparedBlock] {
        &self.prepared
    }

    /// What the device reported about a stored frame. `None` for a frame whose
    /// device reported no geometry, and for an id the timeline does not hold.
    pub fn frame_geometry(&self, id: u64) -> Option<&FrameGeometry> {
        self.reported.get(&id)
    }

    /// Whether a stored frame carries no device-reported geometry.
    pub fn geometry_is_unknown(&self, id: u64) -> bool {
        self.unknown.contains(&id)
    }

    /// Host instant of the most recently ingested pre-roll capture reply.
    pub fn last_ingest_us(&self) -> Option<u64> {
        self.last_ingest_us
    }

    /// Tiny encoder jobs still outstanding (the deterministic fast-finish set).
    pub fn tiny_inflight(&self) -> usize {
        self.tiny_inflight.len()
    }

    /// Non-tiny jobs submitted on a fresh-reply instant (observable diagnostic).
    pub fn reply_inflight(&self) -> usize {
        self.reply_inflight.len()
    }

    /// Tiny jobs this same-instant wait is still allowed to wait for. A key
    /// already abandoned at its wall deadline is not waited on again.
    pub(crate) fn pending_tiny_wait(&self) -> usize {
        self.tiny_inflight.iter().filter(|key| !self.readiness_abandoned.contains(key)).count()
    }

    /// Ordinary reply-driven jobs whose deadline is due now, whose Trigger has
    /// a startable due item at this instant (the exact `due_triggers` returned
    /// by Host), and which have not exhausted their single bounded wait. An
    /// unrelated slow/large Trigger's job is never a dependency of a fast due.
    pub(crate) fn due_reply_inflight(&self, now: u64, due_triggers: &[Handle]) -> usize {
        due_reply_keys(&self.reply_inflight, now, due_triggers, &self.readiness_abandoned).len()
    }

    /// Expire/interruption settlement for the bounded wait. Each pending key is
    /// abandoned once and gets an explicit fail-closed diagnostic; the encoder
    /// result is still allowed to finish asynchronously later. Returns the
    /// number of keys abandoned. The caller must not claim these are prepared.
    pub(crate) fn abandon_readiness_wait(
        &mut self,
        host: &Host,
        now: u64,
        wait_tiny: bool,
        wait_due_reply: bool,
        due_triggers: &[Handle],
        budget: Duration,
        why: &str,
    ) -> usize {
        let mut keys: Vec<BlockKey> = Vec::new();
        if wait_tiny {
            keys.extend(self.tiny_inflight.iter().copied()
                .filter(|key| !self.readiness_abandoned.contains(key)));
        }
        if wait_due_reply {
            keys.extend(due_reply_keys(&self.reply_inflight, now, due_triggers, &self.readiness_abandoned));
        }
        keys.sort_unstable_by_key(|key| (key.deadline_us, key.feed));
        keys.dedup();
        for key in &keys {
            self.readiness_abandoned.insert(*key);
            host.bus().emit(
                now,
                EventKind::FrameMissing,
                Some(key.trigger),
                None,
                json!({
                    "feed": key.feed.to_string(),
                    "deadline_us": key.deadline_us,
                    "reason": "pre-roll encoder was not ready within the bounded fresh-reply readiness wait; the due round fails closed and no stale frame is used",
                    "readiness_outcome": why,
                    "budget_us": budget.as_micros() as u64,
                    "remedy": "the encode continues asynchronously and may serve a later fresh round",
                }),
            );
        }
        keys.len()
    }

    /// How many capture instants are planned right now.
    pub fn planned(&self) -> usize {
        self.slots.len()
    }

    /// How many blocks were handed to the encoder.
    pub fn submitted(&self) -> usize {
        self.submitted.len()
    }

    /// Work in flight at this instant: capture requests still waiting for a
    /// reply plus blocks handed to the encoder whose result has not arrived.
    /// Reported when the host stops so in-flight work is counted separately.
    pub fn inflight(&self) -> usize {
        self.slots.iter().filter(|slot| slot.ticket.is_some()).count() + self.inflight.len()
    }

    /// How many times this pre-roll created an encoder pool.
    pub fn pools_created(&self) -> usize {
        self.pools_created
    }

    /// Encoder threads this pre-roll currently owns. Zero until the first
    /// block is submitted.
    pub fn pool_threads(&self) -> usize {
        self.pool.as_ref().map_or(0, |pool| pool.threads.len())
    }

    /// The ready block of one image of a prepared block, for `reader`.
    pub fn ready_get(&mut self, key: &ReadyKey, reader: Handle) -> Option<Arc<ReadyBlock>> {
        self.ready.get(key, reader)
    }

    /// Drop ready blocks for a reason the host observed outside the pre-roll:
    /// a configuration version that changed, a reader that lost VIEW.
    pub fn ready_invalidate(&mut self, reason: Invalidation) -> usize {
        self.ready.invalidate(reason)
    }

    /// What the ready store holds and what it has done.
    pub fn ready_stats(&self) -> crate::media::ready::Stats {
        self.ready.stats()
    }

    /// Encoder threads this pre-roll's pool joined when it was dropped. Zero
    /// while the host owns the pool.
    pub fn pool_joined(&self) -> usize {
        self.pool_joined.load(Ordering::Relaxed)
    }

    /// The counter behind [`PreRoll::pool_joined`], for an owner that has to
    /// read it after the pre-roll itself is gone.
    pub fn pool_joined_counter(&self) -> Arc<AtomicUsize> {
        self.pool_joined.clone()
    }

    /// Plan the captures of every trigger whose deadline is known. Planning
    /// does not touch the device; it only records which instants need a frame
    /// and which specification the block they belong to is sampled with.
    /// Drop everything planned, prepared or ready for the reserved view feed of
    /// one Trigger. No other feed or Trigger is touched.
    pub(super) fn purge_view(&mut self, trigger: Handle) {
        let feed = crate::prompt::VIEW_FEED_ID;
        let feed_id = feed.to_string();
        let forgotten: Vec<adapter::Ticket> = self
            .slots
            .iter()
            .filter(|slot| slot.trigger == trigger && slot.feed == feed)
            .filter_map(|slot| slot.ticket)
            .collect();
        self.forgotten_captures.extend(forgotten);
        self.slots.retain(|slot| !(slot.trigger == trigger && slot.feed == feed));
        self.submitted
            .retain(|key, _| !(key.trigger == trigger && key.feed == feed));
        self.skipped
            .retain(|key| !(key.trigger == trigger && key.feed == feed));
        self.unusable
            .retain(|key| !(key.trigger == trigger && key.feed == feed));
        self.prepared
            .retain(|block| !(block.trigger == trigger && block.feed_id == feed_id));
        self.specs
            .retain(|key, _| !(key.trigger == trigger && key.feed == feed));
        self.live_due
            .retain(|key, _| !(key.trigger == trigger && key.feed == feed));
        self.live_region
            .retain(|key, _| !(key.trigger == trigger && key.feed == feed));
        let id: Arc<str> = Arc::from(feed_id.as_str());
        self.ready.invalidate(Invalidation::Feed { trigger, feed_id: id });
    }

    /// Keep the per-Trigger view plans aligned with the host's current armed
    /// view token. A replaced, expired or revoked view drops only its own
    /// view feed's slots, snapshots, prepared and ready blocks.
    fn sync_view_tokens(&mut self, host: &Host) {
        let handles: Vec<Handle> = self.view_seen.keys().copied().collect();
        for handle in handles {
            let desired = host.pending_view(handle).map(|view| view.token);
            if self.view_seen.get(&handle).copied() != desired {
                self.purge_view(handle);
                match desired {
                    Some(token) => {
                        self.view_seen.insert(handle, token);
                    }
                    None => {
                        self.view_seen.remove(&handle);
                    }
                }
            }
        }
        for handle in host.live_handles() {
            if let Some(view) = host.pending_view(handle)
                && !self.view_seen.contains_key(&handle)
            {
                self.purge_view(handle);
                self.view_seen.insert(handle, view.token);
            }
        }
    }

    pub fn plan(&mut self, host: &Host, now: u64) {
        self.sync_view_tokens(host);
        let scene = host.scene();
        let Some(viewport) = scene.viewport_roi() else {
            return;
        };
        self.timeline.set_viewport(viewport, scene.dpr());
        let mut live_keep: HashSet<LiveKey> = HashSet::new();
        for handle in host.live_handles() {
            let Some(config) = host.kernel().config(handle) else {
                continue;
            };
            // A reader without VIEW is not captured for.
            if !host.kernel().permits(handle, Rights::VIEW) {
                continue;
            }
            // A stopped, paused, exhausted, expired or revoked instance emits
            // nothing any more: it is not sampled, and its pending wake-ups
            // expire below.
            if host.kernel().is_stopped(handle)
                || host.kernel().state(handle).is_none_or(|state| {
                    matches!(
                        state.status().as_str(),
                        "paused" | "revoked" | "exhausted" | "expired"
                    )
                })
            {
                continue;
            }
            let deadline = host.kernel().next_due_us(handle);
            // Only event-driven sources have no predictable deadline on
            // purpose. A periodic or one-shot Trigger whose timer is gone
            // (stopped, exhausted, expired) is not sampled at all.
            // FrameChange is event-driven but its local watcher (not the
            // pre-roll live stream) owns sampling its capture feed. Treating it
            // as a pre-roll event source would issue a second, JPEG capture
            // stream every step beside the watcher and starve its replies.
            let event_driven = !matches!(
                config.source.kind,
                crate::contract::config::SourceKind::Once
                    | crate::contract::config::SourceKind::Periodic
                    | crate::contract::config::SourceKind::FrameChange
            );
            let version = host
                .kernel()
                .state(handle)
                .map(|state| state.version().get())
                .unwrap_or(1);
            // The accepted ephemeral view (if any) is planned through exactly
            // the same window/preroll/live-sampling code as a configured feed,
            // under the reserved feed id `VIEW_FEED_ID`.
            let view_feed: Option<ContractFeed> = host
                .pending_view(handle)
                .cloned()
                .filter(|view| {
                    view.version == version
                        && view.scene_generation == host.scene().generation
                        && now < view.expires_at_us
                        && config.view.enabled
                        && (config.view.modes.is_empty()
                            || config.view.modes.iter().any(|m| m == view.spec.mode.name()))
                        && match (&view.spec.feed.window, deadline) {
                            (
                                ContractWindow {
                                    preroll_ms: Some(_),
                                    fps: Some(_),
                                    ..
                                },
                                Some(due),
                            ) => due < view.expires_at_us,
                            (
                                ContractWindow {
                                    preroll_ms: Some(_),
                                    fps: Some(_),
                                    ..
                                },
                                None,
                            ) => false,
                            _ => deadline.is_some() || event_driven,
                        }
                })
                .map(|view| view.spec.feed);
            let mut feeds: Vec<ContractFeed> = config.capture.feeds.clone();
            if let Some(feed) = &view_feed {
                feeds.push(feed.clone());
            }
            for feed in &feeds {
                let ContractWindow {
                    preroll_ms: Some(preroll_ms),
                    fps: Some(fps),
                    ..
                } = &feed.window
                else {
                    // Every other window, and every feed of an event-driven
                    // Trigger without a deadline, is served by a continuous
                    // sampling stream into the shared timeline.
                    if deadline.is_some() || event_driven {
                        live_keep.insert(LiveKey { trigger: handle, version, feed: feed.id });
                        self.plan_live_feed(host, handle, version, feed, viewport, now);
                    }
                    continue;
                };
                let Some(deadline) = deadline else {
                    if event_driven {
                        live_keep.insert(LiveKey { trigger: handle, version, feed: feed.id });
                        self.plan_live_feed(host, handle, version, feed, viewport, now);
                    }
                    continue;
                };
                let key = BlockKey {
                    trigger: handle,
                    version,
                    deadline_us: deadline,
                    feed: feed.id,
                };
                let snapshot = match self.specs.get(&key) {
                    Some(snapshot) => snapshot.clone(),
                    None => match snapshot_of(feed, version, viewport) {
                        Ok(snapshot) => {
                            self.unusable.remove(&key);
                            let snapshot = Arc::new(snapshot);
                            self.specs.insert(key, snapshot.clone());
                            snapshot
                        }
                        Err(unknown) => {
                            if self.unusable.insert(key) {
                                host.bus().emit(
                                    now,
                                    EventKind::FrameMissing,
                                    Some(handle),
                                    None,
                                    json!({"feed": feed.id, "reason": unknown.to_string()}),
                                );
                            }
                            continue;
                        }
                    },
                };
                let geometry = snapshot.requested;
                let step = step_us(*fps).max(1);
                // A capture is requested early enough for the device to start
                // sampling at the instant, and never so early that the frame
                // would fall out of the half period the kernel accepts.
                let lead_us = self.config.lead_us.min(step / 2);
                let span = i128::from(*preroll_ms) * 1000;
                let start = (i128::from(deadline) - span).max(0);
                let count = ((i128::from(deadline) - start) / i128::from(step)) + 1;
                if count > timeline::MAX_INSTANTS as i128 {
                    if self.unusable.insert(key) {
                        host.bus().emit(
                            now,
                            EventKind::FrameMissing,
                            Some(handle),
                            None,
                            json!({
                                "feed": feed.id,
                                "reason": format!(
                                    "preroll window requests {count} instants (limit {})",
                                    timeline::MAX_INSTANTS
                                ),
                            }),
                        );
                    }
                    continue;
                }
                let existing: HashSet<u64> = self
                    .slots
                    .iter()
                    .filter(|slot| {
                        slot.trigger == handle
                            && slot.version == version
                            && slot.deadline_us == deadline
                            && slot.feed == feed.id
                    })
                    .map(|slot| slot.instant_us)
                    .collect();
                let mut instant = i128::from(deadline);
                while instant >= start {
                    let at = u64::try_from(instant).unwrap_or(0);
                    if !existing.contains(&at) {
                        self.slots.push(Slot {
                            trigger: handle,
                            version,
                            deadline_us: deadline,
                            feed: feed.id,
                            instant_us: at,
                            geometry,
                            scale: adapter_scale(feed),
                            lead_us,
                            ticket: None,
                            generation: 0,
                            settled: false,
                            late: false,
                            remedial: false,
                            rearm: false,
                            expected: None,
                            report: None,
                            unknown: None,
                            failure: None,
                            live: false,
                        });
                    }
                    instant -= i128::from(step);
                }
            }
        }
        // A stream of an old version, a removed feed or a Trigger that stopped
        // or lost VIEW no longer keeps a wake-up.
        self.live_due.retain(|key, _| live_keep.contains(key));
    }

    /// Keep one continuous capture stream of a feed alive: while the Trigger
    /// is live and may VIEW, plan one capture per sampling period. The frames
    /// only feed the shared timeline; a round samples them when it actually
    /// starts (deadline or event instant). A stream never has more than one
    /// capture in flight, so a slow device cannot pile work up.
    fn plan_live_feed(
        &mut self,
        host: &Host,
        trigger: Handle,
        version: u64,
        feed: &ContractFeed,
        viewport: Roi,
        now: u64,
    ) {
        if let Err(unknown) = media_feed(feed) {
            if self.unusable.insert(BlockKey {
                trigger,
                version,
                deadline_us: 0,
                feed: feed.id,
            }) {
                host.bus().emit(
                    now,
                    EventKind::FrameMissing,
                    Some(trigger),
                    None,
                    json!({"feed": feed.id, "reason": unknown.to_string()}),
                );
            }
            return;
        }
        let key = LiveKey {
            trigger,
            version,
            feed: feed.id,
        };
        let pending = self.slots.iter().any(|slot| {
            slot.live
                && slot.trigger == trigger
                && slot.version == version
                && slot.feed == feed.id
                && (slot.ticket.is_some() || !slot.settled)
        });
        if pending {
            return;
        }
        let step = live_step(feed);
        let due = *self.live_due.entry(key).or_insert(now);
        if due > now {
            return;
        }
        // A late tick is not replayed as a burst: sample at the current
        // instant and continue from there.
        let instant = now;
        self.live_due.insert(key, instant.saturating_add(step));
        self.slots.push(Slot {
            trigger,
            version,
            deadline_us: instant,
            feed: feed.id,
            instant_us: instant,
            geometry: feed_geometry(feed).or(Some(viewport)),
            scale: adapter_scale(feed),
            lead_us: 0,
            ticket: None,
            generation: 0,
            settled: false,
            late: false,
            remedial: false,
            rearm: false,
            expected: None,
            report: None,
            unknown: None,
            failure: None,
            live: true,
        });
    }

    /// Issue the captures that are due and collect finished encodes.
    pub fn poll(&mut self, host: &mut Host, now: u64) {
        self.gc(host, now);
        // A reader that lost VIEW keeps nothing in the ready store, whether or
        // not a configuration event said so.
        let mut readers = std::mem::take(&mut self.ready_readers);
        readers.retain(|trigger| {
            let view = host.kernel().permits(*trigger, Rights::VIEW);
            if !view {
                self.ready
                    .invalidate(Invalidation::Revoked { reader: *trigger });
            }
            view
        });
        self.ready_readers = readers;
        // An instant that is waiting for its remedial capture cannot be
        // captured for when the Trigger stopped firing or lost VIEW: it
        // settles as late, so that the block it belongs to can be built.
        for slot in &mut self.slots {
            if slot.rearm && slot.ticket.is_none() && !slot.settled {
                let firing = host.kernel().next_due_us(slot.trigger).is_some();
                let view = host.kernel().permits(slot.trigger, Rights::VIEW);
                if !firing || !view {
                    slot.rearm = false;
                    slot.settled = true;
                    emit_late_frame_missing(host, now, slot);
                }
            }
        }
        // A reader that lost VIEW in the middle of a window: the instants that
        // were not requested never will be. They settle, so that the block can
        // say why it was not prepared instead of waiting for a capture that
        // will not come.
        for slot in &mut self.slots {
            if slot.ticket.is_none()
                && !slot.settled
                && !host.kernel().permits(slot.trigger, Rights::VIEW)
            {
                slot.rearm = false;
                slot.settled = true;
            }
        }
        // A capture reply that never arrives must not hold its window open
        // forever: after a short grace past the instant, settle it as missing
        // and say why. For a planned window the grace runs from the deadline;
        // for a live stream from the instant itself.
        let mut timed_out = Vec::new();
        for slot in &mut self.slots {
            let Some(ticket) = slot.ticket else { continue };
            let limit = if slot.live {
                slot.instant_us.saturating_add(CAPTURE_REPLY_GRACE_US)
            } else {
                slot.deadline_us.saturating_add(CAPTURE_REPLY_GRACE_US)
            };
            if now >= limit {
                slot.ticket = None;
                slot.settled = true;
                slot.failure = Some(CAPTURE_TIMEOUT);
                // The host abandoned this capture request: forget its bridge
                // ticket so it no longer keeps the device pump active. A late
                // reply then finds no slot here and is ignored.
                host.bridge.forget_capture_request(ticket);
                timed_out.push((slot.trigger, slot.feed, slot.instant_us, slot.deadline_us, slot.live, ticket));
            }
        }
        for (trigger, feed, instant_us, deadline_us, live, ticket) in timed_out {
            host.bus().emit(
                now,
                EventKind::FrameMissing,
                Some(trigger),
                None,
                json!({
                    "feed": feed,
                    "instant_us": instant_us,
                    "deadline_us": deadline_us,
                    "ticket": format!("{ticket:?}"),
                    "live": live,
                    "reason": "capture reply timed out; the instant is reported missing",
                }),
            );
        }
        let mut due = Vec::new();
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.ticket.is_some() || slot.settled {
                continue;
            }
            // A Trigger that paused, stopped firing or was taken out of
            // service must not keep the host capturing for it. A Trigger that
            // simply moved on to its next slot keeps its finished window.
            if !slot.live && host.kernel().next_due_us(slot.trigger).is_none() {
                continue;
            }
            // A reader that lost VIEW is not captured for either.
            if !host.kernel().permits(slot.trigger, Rights::VIEW) {
                continue;
            }
            if now.saturating_add(slot.lead_us) >= slot.instant_us {
                due.push(index);
            }
        }
        for index in due {
            let slot = self.slots[index];
            let Some((roi, expected)) = capture_region(slot.geometry, slot.scale, host.scene()) else {
                // A null wire ROI means the entire viewport. A failed conversion
                // must settle this instant without sending that broader request.
                let current = &mut self.slots[index];
                current.settled = true;
                current.rearm = false;
                current.failure = Some(UNREPRESENTABLE_ROI);
                host.bus().emit(
                    now,
                    EventKind::FrameMissing,
                    Some(slot.trigger),
                    None,
                    json!({
                        "feed": slot.feed, "instant_us": slot.instant_us,
                        "deadline_us": slot.deadline_us, "live": slot.live,
                        "reason": UNREPRESENTABLE_ROI,
                    }),
                );
                continue;
            };
            let request = CaptureRequest {
                roi,
                scale: slot.scale,
                format: host.config().device.capture_format.clone(),
                quality: host.config().device.capture_quality,
                caret: Caret::Initial,
            };
            let ticket = host.bridge_mut().request_capture(request, now);
            self.slots[index].ticket = Some(ticket);
            self.slots[index].expected = Some(expected);
            self.slots[index].generation = host.scene().generation;
        }
        // Once every instant of an unsubmitted block has a capture ticket
        // (only the last reply is outstanding), warm the persistent pool.
        // Thread startup/readiness therefore happens during the capture
        // request step, outside the reply->prepared latency window; the old
        // tests still see no pool before that final ticket step. An estop/clear
        // before any actual submission discards this unused prewarm and rolls
        // pools_created back (see clear).
        self.prewarm_pool_for_pending_block();
        self.submit_settled_blocks(host, now);
        self.collect_finished(host, now);
    }

    /// Hand every non-live block whose capture instants are all settled to the
    /// encoder. Idempotent: submitted/skipped keys are retained and never
    /// submitted twice. This is the submission half of poll, also called
    /// immediately after a fresh reply settles the last ticket and before the
    /// scheduler dispatches a due round. It does not plan, issue captures,
    /// time out pending tickets, run gc or collect finished jobs itself.
    pub fn submit_settled_blocks(&mut self, host: &Host, now: u64) {
        let mut keys: Vec<BlockKey> = Vec::new();
        for slot in &self.slots {
            if slot.live {
                continue;
            }
            let key = block_of(slot);
            if !keys.contains(&key)
                && !self.submitted.contains_key(&key)
                && !self.skipped.contains(&key)
            {
                keys.push(key);
            }
        }
        for key in keys {
            let ready = self
                .slots
                .iter()
                .filter(|slot| !slot.live && block_of(slot) == key)
                .all(|slot| slot.settled || slot.ticket.is_none());
            let all_requested = self
                .slots
                .iter()
                .filter(|slot| !slot.live && block_of(slot) == key)
                .all(|slot| slot.ticket.is_some() || slot.settled);
            // The block is handed to the encoder as soon as every instant
            // settled, before the deadline: the anchor's own frame was
            // captured early, and the prepared sampling serves it now. An
            // instant that has no frame in tolerance is still reported as
            // missing.
            if ready && all_requested {
                self.submit(host, key, now);
            }
        }
    }

    /// Collect **only** encoder jobs that have already finished: drain the
    /// pool's result channel and call `finish` for each result. This does not
    /// run `gc`, expire ready blocks/readers, settle or time out capture
    /// slots, issue capture requests, plan, or submit new blocks; those stay
    /// in `poll` after configuration events have been drained and the normal
    /// scheduler pass has run. The host calls this immediately before routing
    /// due rounds so a block whose encode finished since the previous step is
    /// already in `prepared` for the round at its deadline.
    ///
    /// Returns the number of finished results handed to `finish`.
    pub fn collect_finished(&mut self, host: &Host, now: u64) -> usize {
        let results = self.pool.as_ref().map(EncodePool::poll).unwrap_or_default();
        let collected = results.len();
        for result in results {
            self.finish(host, result, now);
        }
        collected
    }

    /// Create the persistent pool once, when a block is about to encode.
    fn ensure_pool(&mut self) {
        if self.pool.is_some() { return; }
        let threads = self.config.encode_threads;
        let joined = self.pool_joined.clone();
        let wake = self.wake.clone().map(|stop| {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || stop.wake());
            wake
        });
        self.pools_created += 1;
        self.pool = Some(EncodePool::with_counter(threads, joined, wake));
    }

    fn prewarm_pool_for_pending_block(&mut self) {
        if self.pool.is_some() { return; }
        let mut wanted = false;
        for slot in &self.slots {
            if slot.live { continue; }
            let key = block_of(slot);
            if self.submitted.contains_key(&key)
                || self.skipped.contains(&key)
                || !self.specs.contains_key(&key)
            {
                continue;
            }
            let mut all_requested = true;
            let mut pending = false;
            for other in &self.slots {
                if other.live || block_of(other) != key { continue; }
                if other.ticket.is_some() { pending = true; }
                if !(other.settled || other.ticket.is_some()) { all_requested = false; break; }
            }
            if all_requested && pending { wanted = true; break; }
        }
        if wanted { self.ensure_pool(); self.prewarmed_unused = true; }
    }

    /// Retained history can contain frames from before a viewport change
    /// even at the same device epoch. Keep fresh positions in a mixed window
    /// and report every rejected position without publishing its timestamp.
    fn current_frames(
        &self,
        selection: &timeline::Selection<'_>,
        deadline: Option<u64>,
        missing: &mut Vec<(String, String)>,
    ) -> (Vec<Arc<StoredFrame>>, usize) {
        let rejection = |frame: &StoredFrame| {
            if frame.id <= self.invalidated_through {
                Some("SceneChanged")
            } else if deadline.is_some_and(|due| frame.captured_us > due) {
                Some(LATE_CAPTURE)
            } else {
                None
            }
        };
        let mut filled = 0;
        for sample in &selection.samples {
            if let Some(frame) = sample.frame {
                if let Some(reason) = rejection(frame) {
                    missing.push((format!("{:?}", sample.position), reason.to_owned()));
                } else {
                    filled += 1;
                }
            }
        }
        let frames = selection.frames.iter()
            .filter(|frame| rejection(frame).is_none())
            .filter_map(|frame| self.shared.get(&frame.id).cloned())
            .collect();
        (frames, filled)
    }

    fn submit(&mut self, host: &Host, key: BlockKey, now: u64) {
        let feed_id = key.feed.to_string();
        if !host.kernel().permits(key.trigger, Rights::VIEW) {
            // The block is handled once, whatever the outcome below.
            self.skipped.insert(key);
            host.bus().emit(
                now,
                EventKind::FrameMissing,
                Some(key.trigger),
                None,
                json!({"feed": feed_id, "reason": "view revoked"}),
            );
            return;
        }
        let Some(snapshot) = self.specs.get(&key).cloned() else {
            self.skipped.insert(key);
            host.bus().emit(
                now,
                EventKind::FrameDropped,
                Some(key.trigger),
                None,
                json!({"feed": feed_id, "reason": "the specification of the planned version is gone"}),
            );
            return;
        };
        let slots: Vec<Slot> = self
            .slots
            .iter()
            .filter(|slot| block_of(slot) == key)
            .copied()
            .collect();
        let scene = host.scene();
        if slots.iter().all(|slot| {
            slot.generation != scene.generation || slot.failure == Some(UNREPRESENTABLE_ROI)
        }) {
            self.skipped.insert(key);
            return;
        }
        // The kernel matches a frame to a feed by the region the frame carries,
        // so the block is sampled for the region its own frames carry: the one
        // the device reported, or the bucket of the frames it reported nothing
        // about. A report that is not the requested region never became a
        // candidate in the first place.
        let known = slots
            .iter()
            .filter(|slot| slot.generation == scene.generation)
            .filter_map(|slot| slot.report)
            .map(|report| report.region)
            .next_back();
        let unknown = slots.iter()
            .filter(|slot| slot.generation == scene.generation)
            .filter_map(|slot| slot.unknown)
            .next_back();
        let (query, bucket) = match (known, unknown) {
            (Some(region), _) => (Some(region), false),
            (None, Some(label)) => (Some(label), true),
            (None, None) => (snapshot.requested, false),
        };
        if let Some(region) = query
            && !bucket
            && is_reserved(region)
        {
            self.skipped.insert(key);
            host.bus().emit(
                now,
                EventKind::FrameDropped,
                Some(key.trigger),
                None,
                json!({"feed": feed_id, "reason": "the requested region names an unknown-geometry bucket"}),
            );
            return;
        }
        let mut spec = snapshot.spec.clone();
        spec.roi = query;
        let selection = self
            .timeline
            .select_prepared(&spec, key.deadline_us, now);
        let mut missing: Vec<(String, String)> = selection
            .missing
            .iter()
            .map(|entry| {
                let reason = host_reason(&slots, &entry.position)
                    .unwrap_or_else(|| format!("{:?}", entry.reason));
                (format!("{:?}", entry.position), reason)
            })
            .collect();
        let (frames, filled) = self.current_frames(&selection, Some(key.deadline_us), &mut missing);
        // The block's geometry is the geometry its frames carry. One frame
        // without a device report makes the whole block unknown.
        let unknown_any = frames.iter().any(|frame| self.unknown.contains(&frame.id));
        let first = frames.first().map(|frame| (frame.id, frame.geometry));
        // What the device reported about the first frame: the ready key takes
        // its geometry from here, never from the planned region.
        let report = first.and_then(|(id, _)| self.reported.get(&id).copied());
        // The declared per-feed quality is part of the planned snapshot. The
        // device capture request uses device.capture_quality; this value is
        // the host JPEG/ready payload quality for this feed only.
        let quality = snapshot.spec.quality;
        let geometry = if unknown_any {
            None
        } else {
            first.map(|(_, region)| region)
        };
        let dpr = if unknown_any {
            None
        } else {
            first
                .and_then(|(id, _)| self.reported.get(&id))
                .map(|report| report.dpr)
        };
        let scale = if unknown_any {
            None
        } else {
            first
                .and_then(|(id, _)| self.reported.get(&id))
                .map(|report| report.scale)
        };
        // The selected frames are named by their timeline ids, so a request
        // block can be traced back to the exact frames it was built from.
        let frame_ids: Vec<u64> = frames.iter().map(|frame| frame.id).collect();
        // The theoretical positions are the hit positions plus the missing
        // positions: a selection only lists a Sample for a position that got
        // a frame, and reports every other position in `missing`.
        let planned = selection.samples.len() + selection.missing.len();
        // A duplicate is a selected frame whose capture instant repeats an
        // earlier selected frame: a distinct id that is a duplicate sample of
        // the same moment. (The timeline never serves one id to two positions,
        // so counting filled - unique would always be zero.)
        let duplicates = frames
            .iter()
            .enumerate()
            .filter(|(index, frame)| {
                frames[..*index]
                    .iter()
                    .any(|earlier| earlier.captured_us == frame.captured_us)
            })
            .count();
        let complete = missing.is_empty() && !selection.truncated && filled == planned;
        let frame_times_us = frames.iter().map(|frame| frame.captured_us).collect();
        let skipped_formats = Vec::new();
        let image_formats = Vec::new();
        host.bus().emit(
            now,
            EventKind::FrameSelected,
            Some(key.trigger),
            None,
            json!({
                "feed": spec.id,
                "count": frames.len(),
                "version": key.version,
                "deadline_us": key.deadline_us,
                "frame_ids": frame_ids,
                "planned": planned,
                "filled": filled,
                "unique": frames.len(),
                "complete": complete,
                "duplicates": duplicates,
                "truncated": selection.truncated,
            }),
        );
        if !missing.is_empty() {
            host.bus().emit(
                now,
                EventKind::FrameMissing,
                Some(key.trigger),
                None,
                json!({"feed": spec.id, "count": missing.len()}),
            );
        }
        let scene_generation = host.scene().generation;
        let events = if snapshot.encodings.contains(&Encoding::Glyph) {
            self.interactions_for(host, key.trigger, scene_generation, report.as_ref())
        } else {
            Vec::new()
        };
        let job = EncodeJob {
            key,
            frames,
            formats: snapshot.encodings.clone(),
            params: EncodeParams::default(),
            events,
            scene_generation,
            geometry,
            dpr,
            scale,
            report,
            quality,
            missing,
            truncated: selection.truncated,
            planned,
            filled,
            complete,
            duplicates,
            frame_times_us,
            skipped_formats,
            image_formats,
            feed_id: spec.id.clone(),
            prepared_us: now,
            snapshot: snapshot.clone(),
        };
        self.submitted.insert(key, report.map(|r| r.viewport));
        // A new submission for the same key is a fresh attempt: drop the
        // previous attempt's per-wait markers before classifying this one.
        self.tiny_inflight.remove(&key);
        self.reply_inflight.remove(&key);
        self.readiness_abandoned.remove(&key);
        self.inflight.insert(key);
        self.inflight_owners.insert(key, snapshot.clone());
        // The pool is created by the first block that needs it, and kept for
        // the host's life (no thread exists while only planning/capturing).
        let tiny = encode_work_is_tiny(&job.frames, job.formats.len());
        let reply_driven = self.last_ingest_us == Some(now);
        self.ensure_pool();
        self.prewarmed_unused = false;
        let queued = self.pool.as_mut().is_some_and(|pool| {
            if tiny { pool.submit_tiny(job) } else { pool.submit(job) }
        });
        if !queued {
            // No encoder result can ever arrive for a refused submission. Roll
            // back every tracking entry, handle the key once as skipped, and
            // make the failure visible instead of leaving a permanent ghost.
            self.submitted.remove(&key);
            self.inflight.remove(&key);
            self.inflight_owners.remove(&key);
            self.tiny_inflight.remove(&key);
            self.reply_inflight.remove(&key);
            self.readiness_abandoned.remove(&key);
            self.skipped.insert(key);
            host.bus().emit(
                now,
                EventKind::FrameDropped,
                Some(key.trigger),
                None,
                json!({"feed": feed_id, "reason": "encoder pool unavailable"}),
            );
            return;
        }
        if tiny {
            self.tiny_inflight.insert(key);
        }
        if !tiny && reply_driven {
            self.reply_inflight.insert(key);
        }
    }

    fn finish(&mut self, host: &Host, result: EncodeResult, now: u64) {
        // A changed view token can purge and re-plan the same BlockKey while
        // the older encode is still in the pool. Only the result whose
        // snapshot still owns the key may clear the newer job's tracking.
        let owns_key = self
            .inflight_owners
            .get(&result.key)
            .is_some_and(|owner| Arc::ptr_eq(owner, &result.snapshot));
        if owns_key {
            self.inflight_owners.remove(&result.key);
            self.tiny_inflight.remove(&result.key);
            self.reply_inflight.remove(&result.key);
            self.readiness_abandoned.remove(&result.key);
            self.inflight.remove(&result.key);
        }
        let EncodeResult {
            key,
            images,
            ready,
            encoded_on,
            error,
            feed_id,
            scene_generation,
            geometry,
            dpr,
            scale,
            frames,
            missing,
            truncated,
            planned,
            filled,
            complete,
            duplicates,
            frame_times_us,
            skipped_formats,
            image_formats,
            prepared_us,
            formats,
            snapshot,
            interaction,
        } = result;
        if let Some(error) = &error {
            host.bus().emit(
                now,
                EventKind::FrameDropped,
                Some(key.trigger),
                None,
                json!({"feed": feed_id, "reason": error}),
            );
            return;
        }
        for (format, reason) in &skipped_formats {
            host.bus().emit(
                now,
                EventKind::FrameDropped,
                Some(key.trigger),
                None,
                json!({
                    "feed": feed_id,
                    "format": format,
                    "reason": reason,
                }),
            );
        }
        // A reader that lost VIEW gets no block.
        if !host.kernel().permits(key.trigger, Rights::VIEW) {
            host.bus().emit(
                now,
                EventKind::FrameDropped,
                Some(key.trigger),
                None,
                json!({"feed": feed_id, "reason": "view revoked"}),
            );
            return;
        }
        // A block of another scene generation is not kept.
        if scene_generation != self.generation {
            host.bus().emit(
                now,
                EventKind::FrameDropped,
                Some(key.trigger),
                None,
                json!({"feed": feed_id, "reason": "scene changed"}),
            );
            return;
        }
        // The block was sampled with the specification of its own version.
        let current = self.specs.get(&key);
        if current.is_none_or(|spec| !Arc::ptr_eq(spec, &snapshot) || spec.version != key.version) {
            host.bus().emit(
                now,
                EventKind::FrameDropped,
                Some(key.trigger),
                None,
                json!({"feed": feed_id, "reason": "version changed"}),
            );
            return;
        }
        // Every frame still stored carries the geometry of the block, and that
        // geometry is the region the block was planned for.
        let consistent = frames.iter().all(|id| match self.shared.get(id) {
            Some(frame) => match geometry {
                Some(region) => frame.geometry == region && !self.unknown.contains(id),
                None => self.unknown.contains(id),
            },
            None => true,
        });
        let inside = match geometry {
            Some(region) => matches_requested(
                snapshot.requested, dpr.unwrap_or(1.0), scale.unwrap_or(AdapterScale::Device), region,
                self.submitted.get(&key).copied().flatten(),
            ),
            None => true,
        };
        if !consistent || !inside {
            // The frames of this feed now carry another geometry: ready blocks
            // of this feed prepared for another one are dropped.
            if let Some(current) = frames
                .first()
                .and_then(|id| self.reported.get(id))
                .and_then(ready_geometry)
            {
                self.ready.invalidate(Invalidation::Roi {
                    trigger: key.trigger,
                    feed_id: Arc::from(feed_id.as_str()),
                    geometry: current,
                });
            }
            host.bus().emit(
                now,
                EventKind::FrameDropped,
                Some(key.trigger),
                None,
                json!({"feed": feed_id, "reason": "geometry changed"}),
            );
            return;
        }
        // The block passed every check: its ready blocks go into the store. A
        // duplicate key means the block is already there; a block that does
        // not fit is not stored and says why (docs/READY-BLOCKS.md 7.6).
        // Either way the prepared block still carries its images.
        let mut skipped_formats = skipped_formats;
        for block in ready {
            self.ready_readers.insert(key.trigger);
            let format = block.key().format.as_str().to_owned();
            match self.ready.insert(block) {
                Ok(()) | Err(InsertError::DuplicateKey) => {}
                Err(InsertError::OverCapacity { needed, capacity }) => {
                    skipped_formats.push((format.clone(), "over capacity".to_owned()));
                    host.bus().emit(
                        now,
                        EventKind::FrameDropped,
                        Some(key.trigger),
                        None,
                        json!({
                            "feed": feed_id,
                            "format": format,
                            "needed_bytes": needed,
                            "capacity_bytes": capacity,
                            "reason": format!(
                                "the ready store cannot hold the block: {needed} bytes needed, {capacity} bytes capacity"
                            ),
                        }),
                    );
                }
            }
        }
        self.prepared.push(PreparedBlock {
            trigger: key.trigger,
            version: key.version,
            deadline_us: key.deadline_us,
            feed_id,
            scene_generation,
            geometry,
            dpr,
            scale,
            frames,
            images,
            formats: formats.iter().map(|f| f.name().to_owned()).collect(),
            image_formats,
            skipped_formats,
            missing,
            truncated,
            planned,
            filled,
            complete,
            duplicates,
            frame_times_us,
            prepared_us,
            encoded_on,
            interaction,
            quality: snapshot.spec.quality,
        });
    }

    /// Record the physical region the device reported for a frame accepted
    /// for a live feed whose frames are stored outside the capture slots.
    pub(crate) fn note_live_region(&mut self, trigger: Handle, version: u64, feed: u32, region: Roi) {
        self.live_region.insert(LiveKey { trigger, version, feed }, region);
    }

    /// Store the frame of a capture reply. The frame's timestamp is the real

    /// Store one raw capture reply from a change watcher into the shared frame
    /// table/timeline so the event-triggered round can deliver it through the
    /// normal `deliver_live` encoder path. The watcher passes the exact ROI it
    /// requested; if the device reports geometry it must fit that ROI and the
    /// frame dimensions. A device that omits the optional geometry report gets
    /// the requested ROI as the local watcher label (raw watcher frames are
    /// never published to the global latest FrameStore). A raw frame larger
    /// than the watcher limit is rejected by the caller before this point.
    pub(crate) fn store_watcher_frame(
        &mut self,
        reply: &CaptureReply,
        expected: Roi,
        scale: AdapterScale,
        scene: &SceneState,
        now: u64,
    ) -> Result<(Arc<StoredFrame>, FrameGeometry), &'static str> {
        let (w, h) = (reply.frame.w, reply.frame.h);
        let bytes = (w as usize).checked_mul(h as usize).and_then(|v| v.checked_mul(4));
        let Some(expected_len) = bytes.filter(|_| w != 0 && h != 0) else {
            return Err("watcher capture dimensions/pixel length mismatch");
        };
        // Watchers accept raw RGBA8 for unit/raw devices and the adapter's
        // JPEG for the real browser. JPEG is decoded here, into a new bounded
        // RGBA8 buffer (w*h*4 was already bounded by the caller), so the
        // detector always compares real host pixels, never compressed bytes.
        let pixels = match reply.frame.format.as_str() {
            "raw" => {
                if reply.frame.bytes.len() != expected_len {
                    return Err("watcher capture dimensions/pixel length mismatch");
                }
                reply.frame.bytes.clone()
            }
            "jpeg" => {
                let Ok(decoded) = crate::media::codec::decode_jpeg(&reply.frame.bytes, w, h) else {
                    return Err("watcher capture JPEG decode failed");
                };
                if decoded.len() != expected_len {
                    return Err("watcher capture JPEG decoded length mismatch");
                }
                decoded
            }
            _ => return Err("watcher capture must be raw RGBA8 or JPEG"),
        };
        let report = match &reply.geometry {
            Some(geometry) => {
                let Some(report) = FrameGeometry::of(geometry) else {
                    return Err("watcher capture reported unusable geometry");
                };
                if report.size != (w, h) || !snapped(Some(expected), report.region) {
                    return Err("watcher capture ROI/size does not match the requested feed");
                }
                report
            }
            None => {
                // RecordingDevice and minimal adapters report no geometry. The
                // watcher requested exactly `expected`, so the local raw frame
                // is labelled with that requested region (never published via
                // latest to unrelated readers). Scripted reports above are
                // validated strictly.
                let Some(viewport) = scene.viewport else {
                    return Err("scene viewport is unknown");
                };
                let dpr = scene.dpr();
                let (ew, eh) = expected.dimensions();
                let dims = match scale {
                    AdapterScale::Device => (ew, eh),
                    AdapterScale::Css => (
                        physical(ew, dpr).ok_or("requested ROI is too large")?,
                        physical(eh, dpr).ok_or("requested ROI is too large")?,
                    ),
                };
                if (w, h) != dims {
                    return Err("watcher capture dimensions do not match the requested ROI");
                }
                let requested = scene.css_rect(expected).unwrap_or(adapter::Rect {
                    x: 0, y: 0, width: viewport.w, height: viewport.h,
                });
                FrameGeometry {
                    region: expected,
                    origin_dev: (0, 0),
                    scale,
                    dpr,
                    size: (w, h),
                    viewport: (viewport.w, viewport.h),
                    requested,
                }
            }
        };
        let captured = if reply.started_us == 0 { now } else { reply.started_us.min(now) };
        self.next_frame = self.next_frame.saturating_add(1);
        let id = self.next_frame;
        let frame = StoredFrame {
            id,
            width: w,
            height: h,
            pixels,
            encoded: false,
            captured_us: captured,
            sequence: id,
            scene: scene.epoch,
            geometry: report.region,
        };
        let shared = Arc::new(frame);
        match self.timeline.push_shared(Arc::clone(&shared)) {
            timeline::PushOutcome::Stored { evicted } => {
                self.shared.insert(id, shared.clone());
                self.reported.insert(id, report);
                self.unknown.remove(&id);
                for gone in &evicted {
                    self.shared.remove(gone);
                    self.reported.remove(gone);
                    self.unknown.remove(gone);
                }
                Ok((shared, report))
            }
            timeline::PushOutcome::Dropped(_) => Err("the timeline rejected the watcher frame"),
        }
    }

    /// sampling instant the adapter reported, clamped to the host clock, and
    /// its geometry is the region the device reported it covers.
    pub fn ingest(
        &mut self,
        ticket: adapter::Ticket,
        reply: &CaptureReply,
        scene: &SceneState,
        now: u64,
        bus: &EventBus,
    ) {
        let Some(index) = self.slots.iter().position(|slot| slot.ticket == Some(ticket)) else {
            return;
        };
        let slot = self.slots[index];
        if slot.generation != scene.generation {
            // The capture request was issued in an older scene. Its reply
            // must not enter the timeline or the program publisher under the
            // new epoch, even if its timestamp would still pass the age gate.
            let current = &mut self.slots[index];
            current.ticket = None;
            current.settled = true;
            current.rearm = false;
            bus.emit(
                now,
                EventKind::FrameDropped,
                Some(slot.trigger),
                None,
                json!({"feed": slot.feed.to_string(), "reason": "scene changed"}),
            );
            return;
        }
        // In-process devices can bypass the wire parser. Compare image
        // dimensions here, before any CSS-to-device scaling or publication.
        if reply.geometry.as_ref().is_some_and(|g| {
            (g.width(), g.height()) != (reply.frame.w, reply.frame.h)
        }) {
            self.capture_failed(ticket, "capture image size disagrees with geometry", now, bus);
            return;
        }
        // StoredFrame keeps the bytes and an encoded bit. Check the PNG
        // label before that distinction is lost. Raw pixels can start with
        // arbitrary bytes and never participate in format detection.
        let format = reply.frame.format.as_str();
        if format != "raw"
            && (format == "png") != media::codec::has_png_signature(&reply.frame.bytes)
        {
            self.capture_failed(ticket, "capture format disagrees with PNG signature", now, bus);
            return;
        }
        self.last_ingest_us = Some(now);
        self.slots[index].ticket = None;
        let captured = if reply.started_us == 0 {
            now
        } else {
            reply.started_us.min(now)
        };
        let feed_id = slot.feed.to_string();
        // The device's own report is the frame's geometry. A device that
        // reports none leaves the frame unlabelled: the requested region is
        // never used in its place.
        let report = reply.geometry.as_ref().and_then(FrameGeometry::of);
        if reply.geometry.is_some() && report.is_none() {
            // A report the host cannot turn into a region is not a licence to
            // invent one: the frame stays unlabelled, and the event says why.
            bus.emit(
                now,
                EventKind::FrameMissing,
                Some(slot.trigger),
                None,
                json!({
                    "feed": feed_id,
                    "instant_us": slot.instant_us,
                    "reason": "the reported geometry is not usable",
                }),
            );
        }
        let label = match &report {
            Some(report) => report.region,
            None => self.unknown_label(
                bucket_of(&slot),
                reply.frame.w,
                reply.frame.h,
                slot.scale,
                scene.dpr(),
            ),
        };
        self.next_frame += 1;
        let id = self.next_frame;
        let frame = StoredFrame {
            id,
            width: reply.frame.w,
            height: reply.frame.h,
            pixels: reply.frame.bytes.clone(),
            encoded: reply.frame.format != "raw",
            captured_us: captured,
            sequence: id,
            scene: scene.epoch,
            geometry: label,
        };
        let shared = Arc::new(frame);
        match self.timeline.push_shared(Arc::clone(&shared)) {
            timeline::PushOutcome::Stored { evicted } => {
                self.shared.insert(id, shared.clone());
                // Replies can arrive out of order. Keep the same ordering as
                // the timeline, restricted to ordinary captures.
                if self.latest.as_ref().is_none_or(|latest| {
                    (captured, id) > (latest.captured_us, latest.id)
                        || evicted.contains(&latest.id)
                        || !self.shared.contains_key(&latest.id)
                }) {
                    self.latest = Some(shared);
                }
                match &report {
                    Some(report) => {
                        self.reported.insert(id, *report);
                    }
                    None => {
                        self.unknown.insert(id);
                    }
                }
                for gone in &evicted {
                    self.reported.remove(gone);
                    self.unknown.remove(gone);
                }
                bus.emit(
                    now,
                    EventKind::FrameCaptured,
                    Some(slot.trigger),
                    None,
                    json!({
                        "feed": feed_id,
                        "frame_id": id,
                        "captured_us": captured,
                        "ticket": ticket.get(),
                    }),
                );
                if !evicted.is_empty() {
                    bus.emit(
                        now,
                        EventKind::FrameDropped,
                        Some(slot.trigger),
                        None,
                        json!({"feed": feed_id, "count": evicted.len(), "reason": "capacity"}),
                    );
                }
            }
            timeline::PushOutcome::Dropped(reason) => {
                if self.dropped.len() >= DROPPED_DIAGNOSTICS {
                    self.dropped.pop_front();
                }
                self.dropped.push_back((slot.feed, format!("{reason:?}")));
                bus.emit(
                    now,
                    EventKind::FrameDropped,
                    Some(slot.trigger),
                    None,
                    json!({"feed": feed_id, "reason": format!("{reason:?}")}),
                );
            }
        }
        // A region that is not the region the request was expected to produce,
        // give or take the snapping the adapter contract allows, never serves
        // the feed that asked for it.
        let inside = report.is_none_or(|report| snapped(slot.expected, report.region));
        if slot.live
            && inside
            && let Some(report) = report
        {
            self.live_region.insert(
                LiveKey { trigger: slot.trigger, version: slot.version, feed: slot.feed },
                report.region,
            );
        }
        if let Some(report) = report
            && !inside
        {
            bus.emit(
                now,
                EventKind::FrameMissing,
                Some(slot.trigger),
                None,
                json!({
                    "feed": feed_id,
                    "instant_us": slot.instant_us,
                    "reason": "the device reported a region outside the requested one",
                    "reported": rect_of(report.region),
                }),
            );
        }
        // A capture that started after the deadline cannot serve it. The frame
        // stays in the timeline for the next round, the instant is reported as
        // missing, and the host asks for the instant once more.
        let late = !slot.live && captured > slot.deadline_us;
        if late {
            bus.emit(
                now,
                EventKind::FrameMissing,
                Some(slot.trigger),
                None,
                json!({
                    "feed": feed_id,
                    "instant_us": slot.instant_us,
                    "deadline_us": slot.deadline_us,
                    "started_us": reply.started_us,
                    "captured_us": captured,
                    "reason": "capture started after the deadline",
                    "remedy": if slot.remedial {
                        "kept for the next round"
                    } else {
                        "captured again for the deadline"
                    },
                }),
            );
        }
        let current = &mut self.slots[index];
        current.report = report.filter(|_| inside);
        current.unknown = report.is_none().then_some(label);
        if current.live {
            // A live sample has no deadline to miss: its frame is kept in the
            // timeline and the stream simply continues.
            current.rearm = false;
            current.late = false;
            current.settled = true;
            return;
        }
        current.late |= late;
        if late && !current.remedial {
            current.remedial = true;
            current.rearm = true;
            current.settled = false;
        } else {
            current.rearm = false;
            current.settled = true;
        }
    }

    /// A capture request answered with a failure instead of a frame. The
    /// instant is settled as missing (with the device's reason) so that the
    /// rest of the window can still be built from the frames that did arrive.
    pub fn capture_failed(
        &mut self,
        ticket: adapter::Ticket,
        reason: &str,
        now: u64,
        bus: &EventBus,
    ) {
        let Some(index) = self.slots.iter().position(|slot| slot.ticket == Some(ticket)) else {
            return;
        };
        let slot = &mut self.slots[index];
        slot.ticket = None;
        slot.settled = true;
        slot.rearm = false;
        slot.failure = Some(CAPTURE_FAILED);
        let (trigger, feed, instant_us, deadline_us, live) =
            (slot.trigger, slot.feed, slot.instant_us, slot.deadline_us, slot.live);
        bus.emit(
            now,
            EventKind::FrameMissing,
            Some(trigger),
            None,
            json!({
                "feed": feed,
                "instant_us": instant_us,
                "deadline_us": deadline_us,
                "ticket": format!("{ticket:?}"),
                "live": live,
                "reason": "capture failed",
                "detail": reason,
            }),
        );
    }

    /// The label of a frame whose device reported no geometry. Frames of one
    /// trigger, version and feed share a region that starts at the lowest
    /// device row, which no device can report and no feed may name, so the
    /// kernel never takes such a frame for a frame of a real region.
    fn unknown_label(
        &mut self,
        key: BucketKey,
        width: u32,
        height: u32,
        scale: AdapterScale,
        dpr: f64,
    ) -> Roi {
        // An index is never handed out twice: the counter only wraps after
        // more buckets than a host will ever reserve.
        let next = (self.bucket_seq % (i32::MAX as u64)) as i32;
        self.bucket_seq += 1;
        let index = *self.buckets.entry(key).or_insert(next);
        let size = match scale {
            AdapterScale::Device => (Some(width), Some(height)),
            AdapterScale::Css => (physical(width, dpr), physical(height, dpr)),
        };
        match size {
            (Some(w), Some(h)) => Roi::new(i32::MIN + index, i32::MIN, w, h),
            _ => None,
        }
        .unwrap_or_else(|| Roi::new(i32::MIN, i32::MIN, 1, 1).expect("1x1"))
    }

    /// Publish only ordinary captures. The newest timeline entry can be a
    /// private change sample, including when the watcher has no subscribers left.
    pub fn publish_latest(&mut self, host: &Host) {
        self.publish_latest_in_scene(host.scene().generation);
    }

    pub(super) fn publish_latest_in_scene(&mut self, generation: u64) {
        let Some(frame) = &self.latest else { return; };
        if self.published == Some(frame.id) || !self.shared.contains_key(&frame.id) {
            return;
        }
        self.published = Some(frame.id);
        self.frames.publish_in_scene(frame.clone(), generation);
    }

    /// The prepared block of one trigger, version, deadline and feed. A block
    /// of an older scene generation or of another geometry is not returned,
    /// and neither is a reader without VIEW or a block whose frames carry no
    /// device-reported geometry unless the request says it accepts one.
    pub fn take(
        &mut self,
        kernel: &Kernel,
        request: &BlockRequest,
        now: u64,
        bus: &EventBus,
    ) -> Option<PreparedBlock> {
        let BlockRequest {
            trigger,
            version,
            deadline_us,
            feed_id,
            geometry,
            allow_unknown_geometry,
        } = request;
        if !kernel.permits(*trigger, Rights::VIEW) {
            bus.emit(
                now,
                EventKind::FrameMissing,
                Some(*trigger),
                None,
                json!({"feed": feed_id, "reason": "view revoked"}),
            );
            return None;
        }
        let index = self.prepared.iter().position(|block| {
            block.trigger == *trigger
                && block.version == *version
                && block.deadline_us == *deadline_us
                && block.feed_id == *feed_id
        });
        let index = index?;
        let block = self.prepared[index].clone();
        if block.scene_generation != self.generation {
            self.prepared.remove(index);
            bus.emit(
                now,
                EventKind::FrameDropped,
                Some(*trigger),
                None,
                json!({"feed": feed_id, "reason": "scene changed"}),
            );
            return None;
        }
        if let Some(expected) = geometry {
            match block.geometry {
                Some(region)
                    if *expected == region
                        || matches_requested(
                            Some(*expected), block.dpr.unwrap_or(1.0),
                            block.scale.unwrap_or(AdapterScale::Device), region,
                            self.captured_viewport(&block),
                        ) => {}
                Some(_) => {
                    self.prepared.remove(index);
                    // The feed now expects another region: ready blocks of
                    // this feed prepared for another one are dropped.
                    if let Some(report) = block
                        .frames
                        .first()
                        .and_then(|id| self.reported.get(id))
                        .copied()
                        && let Some(geometry) = expected_ready_geometry(&report, *expected)
                    {
                        self.ready.invalidate(Invalidation::Roi {
                            trigger: *trigger,
                            feed_id: Arc::from(feed_id.as_str()),
                            geometry,
                        });
                    }
                    bus.emit(
                        now,
                        EventKind::FrameDropped,
                        Some(*trigger),
                        None,
                        json!({"feed": feed_id, "reason": "geometry changed"}),
                    );
                    return None;
                }
                None if *allow_unknown_geometry => {}
                None => {
                    // The block stays: it is sound, the request is what cannot
                    // take it.
                    bus.emit(
                        now,
                        EventKind::FrameMissing,
                        Some(*trigger),
                        None,
                        json!({"feed": feed_id, "reason": "geometry unknown"}),
                    );
                    return None;
                }
            }
        }
        self.prepared.remove(index);
        Some(block)
    }

    fn captured_viewport(&self, block: &PreparedBlock) -> Option<(u32, u32)> {
        let key = BlockKey {
            trigger: block.trigger,
            version: block.version,
            deadline_us: block.deadline_us,
            feed: block.feed_id.parse().ok()?,
        };
        self.submitted.get(&key).copied().flatten()
    }

    /// Sample the shared timeline for a round whose feed is not served by a
    /// prepared pre-roll block: every non-preroll window, and every feed of an
    /// event-driven Trigger without a predictable deadline. The anchor is the
    /// scheduled deadline when there is one and the firing instant otherwise;
    /// history windows never read past their anchor, `latest` reads up to now.
    /// The block is encoded here, on the caller's thread, because there is no
    /// earlier deadline to prepare it against.
    #[allow(clippy::too_many_arguments)]
    pub fn deliver_live(
        &mut self,
        host: &Host,
        trigger: Handle,
        version: u64,
        feed: &ContractFeed,
        anchor_us: u64,
        now: u64,
    ) -> Option<PreparedBlock> {
        let feed_id = feed.id.to_string();
        if !host.kernel().permits(trigger, Rights::VIEW) {
            host.bus().emit(
                now,
                EventKind::FrameMissing,
                Some(trigger),
                None,
                json!({"feed": feed_id, "reason": "view revoked"}),
            );
            return None;
        }
        let scene = host.scene();
        let viewport = scene.viewport_roi()?;
        self.timeline.set_viewport(viewport, scene.dpr());
        let mut spec = match media_feed(feed) {
            Ok(spec) => spec,
            Err(unknown) => {
                host.bus().emit(
                    now,
                    EventKind::FrameMissing,
                    Some(trigger),
                    None,
                    json!({"feed": feed_id, "reason": unknown.to_string()}),
                );
                return None;
            }
        };
        let live_key = LiveKey { trigger, version, feed: feed.id };
        // The timeline may already hold pixels at the requested physical
        // coordinates even though this scene cannot capture the region.
        let requested = feed_geometry(feed).unwrap_or(viewport);
        capture_region(Some(requested), adapter_scale(feed), scene)?;
        spec.roi = self
            .live_region
            .get(&live_key)
            .copied()
            .or(Some(requested));
        let selection = self.timeline.select_at(&spec, anchor_us, now);
        let planned = selection.samples.len() + selection.missing.len();
        let mut missing: Vec<(String, String)> = selection
            .missing
            .iter()
            .map(|entry| (format!("{:?}", entry.position), format!("{:?}", entry.reason)))
            .collect();
        let (frames, filled) = self.current_frames(&selection, None, &mut missing);
        if frames.is_empty() {
            // The round's assembly reports the missing feed once (frame.missing
            // from the model start); do not emit a second event for the same
            // feed here.
            return None;
        }
        let frame_times_us = frames.iter().map(|frame| frame.captured_us).collect();
        let duplicates = frames
            .iter()
            .enumerate()
            .filter(|(index, frame)| {
                frames[..*index]
                    .iter()
                    .any(|earlier| earlier.captured_us == frame.captured_us)
            })
            .count();
        let complete = missing.is_empty() && !selection.truncated && filled == planned;
        let truncated = selection.truncated;
        let unknown_any = frames.iter().any(|frame| self.unknown.contains(&frame.id));
        let first = frames.first().map(|frame| (frame.id, frame.geometry));
        let report = first.and_then(|(id, _)| self.reported.get(&id).copied());
        let geometry = if unknown_any { None } else { first.map(|(_, region)| region) };
        let dpr = if unknown_any { None } else { report.map(|report| report.dpr) };
        let scale = if unknown_any { None } else { report.map(|report| report.scale) };
        let has_glyph = spec.formats.contains(&timeline::Format::Glyph);
        let latest_captured_us = frames.last().map(|frame| frame.captured_us).unwrap_or(0);
        // Same filter and coordinate mapping as a prepared block: the live
        // path is where event-driven and non-preroll rounds encode.
        let events = if has_glyph {
            self.interactions_for(host, trigger, scene.generation, report.as_ref())
        } else {
            Vec::new()
        };
        let mut pixel_buffers: Vec<std::borrow::Cow<'_, [u8]>> = Vec::with_capacity(frames.len());
        for frame in &frames {
            match media::codec::rgba8(frame) {
                Ok(borrowed) => pixel_buffers.push(borrowed),
                Err(cause) => {
                    host.bus().emit(
                        now,
                        EventKind::FrameDropped,
                        Some(trigger),
                        None,
                        json!({"feed": feed_id, "reason": format!("{cause:?}")}),
                    );
                    return None;
                }
            }
        }
        let views: Vec<FrameView<'_>> = frames
            .iter()
            .zip(pixel_buffers.iter())
            .filter_map(|(frame, pixels)| {
                FrameView::new(frame.width, frame.height, pixels.as_ref(), frame.captured_us, frame.sequence)
            })
            .collect();
        let mut images = Vec::new();
        let mut image_formats = Vec::new();
        let mut skipped_formats = Vec::new();
        let params = EncodeParams::default();
        for format in &spec.formats {
            let Ok(encoding) = Encoding::parse(format.as_str()) else {
                continue;
            };
            let request = EncodeRequest {
                frames: &views,
                format: encoding,
                params: params.clone(),
                events: &events,
            };
            match media::encode::encode(&request) {
                Ok(image) => {
                    images.push(image);
                    image_formats.push(encoding.name().to_owned());
                }
                Err(cause @ media::encode::EncodeError::TooFewFrames { .. }) => {
                    skipped_formats.push((
                        encoding.name().to_owned(),
                        format!("{cause:?}: {cause}"),
                    ));
                }
                Err(cause) => {
                    host.bus().emit(
                        now,
                        EventKind::FrameDropped,
                        Some(trigger),
                        None,
                        json!({"feed": feed_id, "reason": format!("{cause}")}),
                    );
                    return None;
                }
            }
        }
        if images.is_empty() {
            // No requested format could be produced. Report why for every
            // requested format (a window too short for a dynamic format is not
            // silent); assembly reports the feed missing once for this round.
            for (format, reason) in &skipped_formats {
                host.bus().emit(
                    now,
                    EventKind::FrameDropped,
                    Some(trigger),
                    None,
                    json!({
                        "feed": feed_id,
                        "format": format,
                        "reason": reason,
                        "anchor_us": anchor_us,
                    }),
                );
            }
            return None;
        }
        for (format, reason) in &skipped_formats {
            host.bus().emit(
                now,
                EventKind::FrameDropped,
                Some(trigger),
                None,
                json!({"feed": feed_id, "format": format, "reason": reason}),
            );
        }
        host.bus().emit(
            now,
            EventKind::FrameSelected,
            Some(trigger),
            None,
            json!({
                "feed": feed_id,
                "count": frames.len(),
                "planned": planned,
                "filled": filled,
                "unique": frames.len(),
                "complete": complete,
                "duplicates": duplicates,
                "truncated": truncated,
                "anchor_us": anchor_us,
                "now_us": now,
                "host_encoded": true,
            }),
        );
        if !missing.is_empty() {
            host.bus().emit(
                now,
                EventKind::FrameMissing,
                Some(trigger),
                None,
                json!({"feed": feed_id, "count": missing.len()}),
            );
        }
        Some(PreparedBlock {
            trigger,
            version,
            deadline_us: anchor_us,
            feed_id: spec.id.clone(),
            scene_generation: scene.generation,
            geometry,
            dpr,
            scale,
            frames: frames.iter().map(|frame| frame.id).collect(),
            images,
            formats: spec.formats.iter().map(|format| format.as_str().to_owned()).collect(),
            image_formats,
            skipped_formats,
            missing,
            truncated,
            planned,
            filled,
            complete,
            duplicates,
            frame_times_us,
            prepared_us: now,
            encoded_on: "host".to_owned(),
            interaction: if has_glyph {
                Self::interaction_fingerprint(&events, latest_captured_us)
            } else {
                0
            },
            quality: spec.quality,
        })
    }

    /// Drop everything prepared against an older scene generation.
    pub fn invalidate(&mut self, generation: u64, now: u64, bus: &EventBus) {
        if generation != self.generation {
            // Do not erase retained history or disturb frames already held by
            // readers. Only subsequent selections need this new lower bound.
            self.invalidated_through = self.next_frame;
            self.live_region.clear();
        }
        self.generation = generation;
        // The newest ordinary capture belonged to the previous scene. A new
        // capture under this generation is needed before it can be published
        // again; a late old reply is rejected by the slot generation check.
        self.latest = None;
        self.published = None;
        // Input observed in another scene is never drawn on this scene's
        // frames; the scene generation is also checked per event on read.
        self.interactions.retain(|record| record.scene == generation);
        if self.last_pointer.is_some_and(|(scene, _, _)| scene != generation) {
            self.last_pointer = None;
        }
        self.ready.invalidate(Invalidation::Scene { scene: generation });
        let before = self.prepared.len();
        self.prepared
            .retain(|block| block.scene_generation == generation);
        let dropped = before - self.prepared.len();
        if dropped > 0 {
            bus.emit(
                now,
                EventKind::FrameDropped,
                None,
                None,
                json!({"count": dropped, "reason": "scene changed"}),
            );
        }
    }

    /// Fold one trusted device event into the interaction log. Only
    /// `user_input` events with the shape the browser adapter emits are
    /// accepted: left pointer-down is a click, a key-down is a key, optional
    /// pointer-move/over/text kinds are accepted when an adapter provides
    /// them. Wheel events have no glyph and are ignored. Malformed events are
    /// ignored rather than guessed at.
    pub fn record_device_event(&mut self, now: u64, generation: u64, event: &adapter::Event) {
        if event.kind != adapter::EventKind::UserInput {
            return;
        }
        let Some(input) = event.data.get("input").and_then(serde_json::Value::as_str) else {
            return;
        };
        let coordinate = || {
            let x = event.data.get("x").and_then(serde_json::Value::as_f64)?;
            let y = event.data.get("y").and_then(serde_json::Value::as_f64)?;
            (x.is_finite() && y.is_finite()).then_some((x, y))
        };
        let pointer = match input {
            "pointerdown" | "click" => {
                // Only the left button is the click glyph of ENCODINGS.md;
                // right/middle pointer-down may be menus or browser UI.
                if event.data.get("button").and_then(serde_json::Value::as_i64) != Some(0) {
                    return;
                }
                let Some(css) = coordinate() else { return };
                self.last_pointer = Some((generation, css.0, css.1));
                (InteractionKind::Click, Some(css))
            }
            "dblclick" | "doubleclick" => {
                let Some(css) = coordinate() else { return };
                self.last_pointer = Some((generation, css.0, css.1));
                (InteractionKind::DoubleClick, Some(css))
            }
            "pointermove" | "mousemove" => {
                let Some(css) = coordinate() else { return };
                self.last_pointer = Some((generation, css.0, css.1));
                (InteractionKind::Move, Some(css))
            }
            "pointerover" | "mouseover" | "hover" => {
                let Some(css) = coordinate() else { return };
                self.last_pointer = Some((generation, css.0, css.1));
                (InteractionKind::Hover, Some(css))
            }
            "keydown" => {
                let Some(key) = event.data.get("key").and_then(serde_json::Value::as_str) else {
                    return;
                };
                if clean_interaction_text(key).is_none() {
                    return;
                }
                let css = self
                    .last_pointer
                    .filter(|(scene, _, _)| *scene == generation)
                    .map(|(_, x, y)| (x, y));
                (InteractionKind::Key, css)
            }
            "text" | "input" | "type" => {
                let raw = event
                    .data
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| event.data.get("key").and_then(serde_json::Value::as_str));
                let Some(text) = raw.and_then(clean_interaction_text) else { return };
                let css = self
                    .last_pointer
                    .filter(|(scene, _, _)| *scene == generation)
                    .map(|(_, x, y)| (x, y));
                self.remember(RecordedInteraction {
                    kind: InteractionKind::Text,
                    at_us: now,
                    scene: generation,
                    css,
                    text: Some(text),
                    until_us: None,
                    explicit_end: false,
                });
                return;
            }
            // scroll/wheel and unknown inputs have no interaction glyph.
            _ => return,
        };
        let text = match pointer.0 {
            InteractionKind::Key => event
                .data
                .get("key")
                .and_then(serde_json::Value::as_str)
                .and_then(clean_interaction_text),
            _ => None,
        };
        self.remember(RecordedInteraction {
            kind: pointer.0,
            at_us: now,
            scene: generation,
            css: pointer.1,
            text,
            until_us: None,
            explicit_end: false,
        });
    }

    /// Record a voice activity span from the trusted speech front end. A span
    /// without an end is ongoing and is closed by the earliest later Voice
    /// record of this scene (an ongoing one or an explicit closed span). A
    /// Voice record delivered with an explicit `until_us` keeps that end.
    /// Records may arrive out of order; derived ends are recomputed over the
    /// retained same-scene Voice records after every insertion. Times are host
    /// monotonic microseconds.
    pub fn record_voice_activity(
        &mut self,
        generation: u64,
        at_us: u64,
        until_us: Option<u64>,
    ) {
        if until_us.is_some_and(|end| end < at_us) {
            return;
        }
        let explicit_end = until_us.is_some();
        self.remember(RecordedInteraction {
            kind: InteractionKind::Voice,
            at_us,
            scene: generation,
            css: None,
            text: None,
            until_us,
            explicit_end,
        });
    }

    fn remember(&mut self, record: RecordedInteraction) {
        // Normalization is needed for every scene whose set of Voice records
        // changes: the scene of a newly inserted Voice record and the scene of
        // an evicted Voice record. Keeping the evicted record's kind/scene
        // here matters because a non-Voice insertion at capacity can remove
        // the Voice boundary another (retained) ongoing span currently points
        // at, and a Voice insertion can evict a boundary of another scene.
        let mut recompute = Vec::new();
        if self.interactions.len() >= MAX_INTERACTION_RECORDS {
            if let Some(evicted) = self.interactions.pop_front() {
                if evicted.kind == InteractionKind::Voice {
                    recompute.push(evicted.scene);
                }
            }
        }
        if record.kind == InteractionKind::Voice && !recompute.contains(&record.scene) {
            recompute.push(record.scene);
        }
        self.interactions.push_back(record);
        // Recompute after the eviction and insertion so no retained span can
        // keep a derived end that names a record no longer in the log.
        for scene in recompute {
            self.normalize_voice_spans(scene);
        }
    }

    /// Recompute the derived end of every ongoing Voice span of `scene` over
    /// the retained same-scene Voice records: a span starting at `t` ends at
    /// the smallest Voice record start strictly greater than `t`. The later
    /// record may itself be ongoing or explicitly closed. Records with an
    /// explicit end keep it untouched. Same-instant records never close each
    /// other (no zero-length derived span), and recomputing after an
    /// out-of-order arrival can move an earlier derived end sooner but never
    /// before its start.
    fn normalize_voice_spans(&mut self, scene: u64) {
        let starts: Vec<u64> = self
            .interactions
            .iter()
            .filter(|record| record.scene == scene && record.kind == InteractionKind::Voice)
            .map(|record| record.at_us)
            .collect();
        for record in self.interactions.iter_mut() {
            if record.scene != scene
                || record.kind != InteractionKind::Voice
                || record.explicit_end
            {
                continue;
            }
            record.until_us = starts
                .iter()
                .copied()
                .filter(|&start| start > record.at_us)
                .min();
        }
    }

    /// The interaction fingerprint of events a `glyph` image can actually
    /// show for a last frame at `last_frame_us`: only events inside the
    /// default glyph window [last - window, last] take part. Older retained
    /// observations and later arrivals do not change glyph pixels or
    /// annotations, so they must not change the ready key either.
    fn interaction_fingerprint(events: &[InteractionEvent], last_frame_us: u64) -> u64 {
        let window_us = u64::from(EncodeParams::default().glyph.window_ms).saturating_mul(1_000);
        let start = last_frame_us.saturating_sub(window_us);
        let visible: Vec<InteractionEvent> = events
            .iter()
            .filter(|event| event.at_us >= start && event.at_us <= last_frame_us)
            .cloned()
            .collect();
        interaction_generation(&visible)
    }

    /// Interaction events a `glyph` image of this block may show. The reader
    /// must hold VIEW; only observations of the block's scene generation are
    /// used; an event with coordinates must fall inside the geometry the
    /// device reported for the frames, and is mapped through that geometry
    /// into image pixels. Events outside the authorized region, from another
    /// scene, or with no usable geometry (for positioned kinds) are dropped,
    /// never clamped into view. Voice spans have no position and need no
    /// geometry, only VIEW, scene and time.
    fn interactions_for(
        &self,
        host: &Host,
        trigger: Handle,
        scene_generation: u64,
        report: Option<&FrameGeometry>,
    ) -> Vec<InteractionEvent> {
        if !host.kernel().permits(trigger, Rights::VIEW) {
            return Vec::new();
        }
        let geometry = report.and_then(FrameGeometry::image_geometry);
        let mut events = Vec::new();
        for record in &self.interactions {
            if record.scene != scene_generation {
                continue;
            }
            if record.kind == InteractionKind::Voice {
                events.push(InteractionEvent {
                    kind: InteractionKind::Voice,
                    at_us: record.at_us,
                    x: 0,
                    y: 0,
                    text: None,
                    until_us: record.until_us,
                });
                continue;
            }
            let Some(geometry) = geometry.as_ref() else {
                continue;
            };
            // A key without any pointer observed in this scene has no anchor;
            // the viewport origin is used only when the frame really shows it.
            let (css_x, css_y) = record.css.unwrap_or((0.0, 0.0));
            if !geometry.contains_viewport(css_x, css_y) {
                continue;
            }
            let Ok((x, y)) = geometry.from_viewport(css_x, css_y) else {
                continue;
            };
            if x < 0 || y < 0 || x as u32 >= geometry.width() || y as u32 >= geometry.height() {
                continue;
            }
            events.push(InteractionEvent {
                kind: record.kind,
                at_us: record.at_us,
                x,
                y,
                text: record.text.clone(),
                until_us: record.until_us,
            });
        }
        events.sort_by_key(|event| event.at_us);
        events
    }

    /// The next instant the host has to capture or encode something at.
    pub fn next_wake_us(&self, _host: &Host) -> Option<u64> {
        let slot_wake = self
            .slots
            .iter()
            .filter(|slot| slot.ticket.is_none() && !slot.settled)
            .map(|slot| slot.instant_us.saturating_sub(slot.lead_us))
            .min();
        let live_wake = self.live_due.values().copied().min();
        let ticket_wake = self
            .slots
            .iter()
            .filter(|slot| slot.ticket.is_some() && !slot.settled)
            .map(|slot| {
                if slot.live {
                    slot.instant_us.saturating_add(CAPTURE_REPLY_GRACE_US)
                } else {
                    slot.deadline_us.saturating_add(CAPTURE_REPLY_GRACE_US)
                }
            })
            .min();
        [slot_wake, live_wake, ticket_wake]
            .into_iter()
            .flatten()
            .min()
    }

    /// Frames the host received but could not store.
    pub fn dropped(&self) -> &VecDeque<(u32, String)> {
        &self.dropped
    }

    /// Take capture tickets that were abandoned inside PreRoll and must be
    /// forgotten by the Host bridge so they stop keeping the pump active.
    pub(crate) fn take_forgotten_captures(&mut self) -> Vec<adapter::Ticket> {
        std::mem::take(&mut self.forgotten_captures)
    }

    /// Interaction observations currently in the bounded host log. A
    /// diagnostic for tests and audits; image content is what is delivered.
    pub fn recorded_interactions(&self) -> usize {
        self.interactions.len()
    }
}

fn emit_late_frame_missing(host: &Host, now: u64, slot: &Slot) {
    host.bus().emit(
        now,
        EventKind::FrameMissing,
        Some(slot.trigger),
        None,
        json!({
            "feed": slot.feed,
            "instant_us": slot.instant_us,
            "deadline_us": slot.deadline_us,
            "reason": "the late instant was not captured again",
            "remedy": "kept for the next round",
        }),
    );
}

fn block_of(slot: &Slot) -> BlockKey {
    BlockKey {
        trigger: slot.trigger,
        version: slot.version,
        deadline_us: slot.deadline_us,
        feed: slot.feed,
    }
}

/// Text an interaction event may contribute: bounded in length, non-empty.
fn clean_interaction_text(raw: &str) -> Option<String> {
    let text: String = raw.chars().take(MAX_INTERACTION_TEXT).collect();
    (!text.is_empty()).then_some(text)
}

fn bucket_of(slot: &Slot) -> BucketKey {
    BucketKey {
        trigger: slot.trigger,
        version: slot.version,
        feed: slot.feed,
    }
}

/// The reason the host itself gives for a position without a frame: the
/// capture of the instant started after the deadline, or the frame of the
/// instant carries no device-reported geometry. `None` leaves the kernel's
/// own reason in place.
fn host_reason(slots: &[Slot], position: &timeline::Position) -> Option<String> {
    let timeline::Position::Instant { target_us, .. } = position else {
        return None;
    };
    let instant = u64::try_from(*target_us).ok()?;
    let slot = slots.iter().find(|slot| slot.instant_us == instant)?;
    if let Some(failure) = &slot.failure {
        Some((*failure).to_owned())
    } else if slot.late {
        Some(LATE_CAPTURE.to_owned())
    } else if slot.unknown.is_some() {
        Some(UNKNOWN_GEOMETRY.to_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_timeline_shares_one_private_frame_without_pinning_old_snapshots() {
        let mut preroll = PreRoll::default();
        preroll.timeline = Timeline::new(4, 10);
        let scene = SceneState {
            viewport: Some(crate::host::scene::Viewport { w: 1, h: 1, dpr: 1.0 }),
            ..SceneState::default()
        };
        let roi = Roi::new(0, 0, 1, 1).unwrap();
        let store = |preroll: &mut PreRoll, at, byte| {
            let reply = CaptureReply {
                frame: adapter::Frame { w: 1, h: 1, format: "raw".into(), bytes: vec![byte; 4] },
                geometry: None,
                started_us: at,
                finished_us: at,
            };
            preroll.store_watcher_frame(&reply, roi, AdapterScale::Device, &scene, at)
        };
        let (first, _) = store(&mut preroll, 1, 7).unwrap();
        let stored = preroll.timeline.get(first.id).unwrap();
        assert!(std::ptr::eq(stored, first.as_ref()));
        assert!(Arc::ptr_eq(&first, &preroll.shared[&first.id]));
        assert!(preroll.timeline.pin(first.id));
        assert!(preroll.timeline.expire(12).is_empty());
        assert!(store(&mut preroll, 12, 8).is_err());
        assert!(preroll.timeline.unpin(first.id));
        let (next, _) = store(&mut preroll, 13, 9).unwrap();
        assert_eq!(preroll.timeline.stats().bytes, 4);
        assert_eq!(preroll.timeline.stats().evicted, 1);
        assert_eq!(preroll.timeline.stats().dropped, 1);
        assert!(preroll.timeline.get(first.id).is_none());
        assert_eq!(first.pixels, [7; 4]);
        let retired = Arc::downgrade(&first);
        drop(first);
        assert!(retired.upgrade().is_none());
        assert_eq!(preroll.timeline.expire(24), [next.id]);
        assert_eq!(preroll.timeline.stats().bytes, 0);
        assert_eq!(next.pixels, [9; 4]);
        preroll.publish_latest_in_scene(scene.generation);
        assert!(preroll.frames.latest().is_none());
    }

    fn feed(formats: &[&str]) -> ContractFeed {
        ContractFeed {
            id: 1,
            window: ContractWindow {
                preroll_ms: Some(200),
                fps: Some(10.0),
                ..ContractWindow::default()
            },
            formats: formats.iter().map(|name| (*name).to_owned()).collect(),
            ..ContractFeed::default()
        }
    }

    #[test]
    fn round117_waits_only_for_reply_jobs_of_startable_due_triggers_not_unrelated_slow_work() {
        let fast = Handle { kernel: 7, slot: 1, generation: 1 };
        let unrelated_slow = Handle { kernel: 7, slot: 2, generation: 1 };
        let key = |trigger, deadline_us, feed| BlockKey { trigger, version: 1, deadline_us, feed };
        let fast_due = key(fast, 1_000, 1);
        let fast_future = key(fast, 2_000, 1);
        let slow_same_deadline = key(unrelated_slow, 1_000, 1);
        let slow_older = key(unrelated_slow, 500, 1);
        let inflight: HashSet<BlockKey> = [fast_due, fast_future, slow_same_deadline, slow_older].into_iter().collect();
        let none = HashSet::new();
        // The fast due Trigger needs only its own due block. Even though the
        // unrelated slow large job is also reply-driven/overdue, it is not a dependency.
        assert_eq!(due_reply_keys(&inflight, 1_500, &[fast], &none), vec![fast_due]);
        assert_eq!(due_reply_dependency(&slow_same_deadline, 1_500, &[fast], &none), false);
        assert_eq!(due_reply_dependency(&slow_older, 1_500, &[fast], &none), false);
        assert_eq!(due_reply_dependency(&fast_future, 1_500, &[fast], &none), false, "pre-deadline fast work stays asynchronous");
        // If the slow Trigger is itself startable due, its own due/overdue blocks are dependencies too.
        assert_eq!(due_reply_keys(&inflight, 1_500, &[fast, unrelated_slow], &none), vec![slow_older, fast_due, slow_same_deadline]);
        // A block abandoned once is never waited again. Other Trigger's due job remains untouched.
        let abandoned: HashSet<BlockKey> = [fast_due].into_iter().collect();
        assert_eq!(due_reply_keys(&inflight, 1_500, &[fast, unrelated_slow], &abandoned), vec![slow_older, slow_same_deadline]);
        assert!(due_reply_keys(&inflight, 1_500, &[fast], &abandoned).is_empty());
        assert!(due_reply_keys(&inflight, 1_500, &[], &none).is_empty(), "no startable due item means no ordinary wait dependency");
    }

    #[test]
    fn a_feed_that_names_an_unknown_encoding_is_not_snapshotted() {
        let viewport = Roi::new(0, 0, 64, 48).expect("a viewport");
        let error = snapshot_of(&feed(&["raw", "jpeg"]), 1, viewport)
            .expect_err("an encoding nobody knows");
        assert_eq!(error.0, "jpeg");
        let snapshot = snapshot_of(&feed(&["raw", "flow"]), 3, viewport).expect("known encodings");
        assert_eq!(snapshot.version, 3);
        assert_eq!(snapshot.requested, Some(viewport));
        assert_eq!(snapshot.spec.roi, Some(viewport));
        assert_eq!(snapshot.encodings, vec![Encoding::Raw, Encoding::Flow]);
    }

    #[test]
    fn interaction_fingerprint_only_hashes_events_visible_in_the_glyph_window() {
        let event = |at_us: u64| InteractionEvent {
            kind: InteractionKind::Click,
            at_us,
            x: 4,
            y: 5,
            text: None,
            until_us: None,
        };
        let last = 10_000_000u64;
        let visible = event(last - 200_000);
        let old = event(last - 1_000_001);
        let future = event(last + 1);
        let base = PreRoll::interaction_fingerprint(std::slice::from_ref(&visible), last);
        assert_ne!(base, 0, "a visible overlay has a non-zero fingerprint");
        assert_eq!(
            PreRoll::interaction_fingerprint(&[old.clone(), visible.clone(), future.clone()], last),
            base,
            "events outside [last - window, last] cannot change the glyph key"
        );
        assert_eq!(
            PreRoll::interaction_fingerprint(&[old, future], last),
            0,
            "no visible event uses the documented zero sentinel"
        );
        assert_ne!(
            PreRoll::interaction_fingerprint(&[event(last - 1_000_000)], last),
            0,
            "the window start is inclusive, as in the encoder"
        );
        assert_eq!(PreRoll::interaction_fingerprint(&[], last), 0);
    }

    fn voice_spans(preroll: &PreRoll) -> Vec<(u64, Option<u64>, bool)> {
        preroll
            .interactions
            .iter()
            .filter(|record| record.kind == InteractionKind::Voice)
            .map(|record| (record.at_us, record.until_us, record.explicit_end))
            .collect()
    }

    #[test]
    fn voice_spans_are_normalized_by_time_when_ongoing_starts_arrive_out_of_order() {
        let mut preroll = PreRoll::default();
        preroll.record_voice_activity(1, 10_800_000, None);
        preroll.record_voice_activity(1, 10_700_000, None);
        assert_eq!(
            voice_spans(&preroll),
            vec![(10_800_000, None, false), (10_700_000, Some(10_800_000), false)],
            "the late older ongoing start closes at the next already-recorded voice event"
        );
        preroll.record_voice_activity(1, 10_900_000, None);
        assert_eq!(
            voice_spans(&preroll),
            vec![
                (10_800_000, Some(10_900_000), false),
                (10_700_000, Some(10_800_000), false),
                (10_900_000, None, false),
            ],
            "the newer ongoing span closes at the later event; only the newest is ongoing"
        );
        // A later-arriving record between 10.70 and 10.80 moves the derived end
        // of 10.70 sooner. Explicit ends keep their value even out of order.
        preroll.record_voice_activity(1, 10_750_000, Some(10_760_000));
        assert_eq!(
            voice_spans(&preroll),
            vec![
                (10_800_000, Some(10_900_000), false),
                (10_700_000, Some(10_750_000), false),
                (10_900_000, None, false),
                (10_750_000, Some(10_760_000), true),
            ],
            "recomputation moves a derived end earlier and preserves explicit closed spans"
        );
    }

    #[test]
    fn voice_normalization_keeps_same_instant_and_other_scene_spans_separate() {
        let mut preroll = PreRoll::default();
        preroll.record_voice_activity(1, 10_800_000, None);
        preroll.record_voice_activity(1, 10_800_000, None);
        assert!(
            preroll.interactions.iter().all(|record| record.until_us.is_none()),
            "same-instant records never create zero-length derived spans"
        );
        preroll.record_voice_activity(1, 10_900_000, Some(10_950_000));
        preroll.record_voice_activity(2, 10_850_000, None);
        assert_eq!(
            voice_spans(&preroll),
            vec![
                (10_800_000, Some(10_900_000), false),
                (10_800_000, Some(10_900_000), false),
                (10_900_000, Some(10_950_000), true),
                (10_850_000, None, false),
            ],
            "a later event closes both same-instant ongoing spans; another scene is untouched"
        );
    }

    fn filler_non_voice(scene: u64, at_us: u64) -> RecordedInteraction {
        RecordedInteraction {
            kind: InteractionKind::Text,
            at_us,
            scene,
            css: None,
            text: Some("filler".to_owned()),
            until_us: None,
            explicit_end: false,
        }
    }

    fn fill_non_voice_to_capacity(preroll: &mut PreRoll, scene: u64) {
        let mut at_us = 1_000_000u64;
        while preroll.interactions.len() < MAX_INTERACTION_RECORDS {
            preroll.remember(filler_non_voice(scene, at_us));
            at_us += 1;
        }
        assert_eq!(preroll.interactions.len(), MAX_INTERACTION_RECORDS);
    }

    #[test]
    fn eviction_by_non_voice_recomputes_a_voice_without_a_retained_boundary_to_now() {
        let mut preroll = PreRoll::default();
        preroll.record_voice_activity(1, 10_800_000, None);
        // One non-Voice record sits between V and O in insertion order so O is
        // not at the deque front after V is evicted; a later insertion can then
        // keep O and test the re-closing without evicting O too.
        preroll.remember(filler_non_voice(1, 1_050_000));
        preroll.record_voice_activity(1, 10_700_000, None);
        assert_eq!(
            voice_spans(&preroll),
            vec![(10_800_000, None, false), (10_700_000, Some(10_800_000), false)]
        );
        fill_non_voice_to_capacity(&mut preroll, 1);
        // A non-Voice insertion at capacity evicts the oldest record, Voice V(10.8).
        preroll.remember(filler_non_voice(1, 1_100_000));
        assert_eq!(
            voice_spans(&preroll),
            vec![(10_700_000, None, false)],
            "the retained O(10.7) must return to ongoing when its only closing boundary was evicted"
        );
        // A later Voice insertion converges again: O closes at the new 10.9 span.
        preroll.record_voice_activity(1, 10_900_000, None);
        assert_eq!(
            voice_spans(&preroll),
            vec![
                (10_700_000, Some(10_900_000), false),
                (10_900_000, None, false),
            ],
            "a later insertion re-closes the retained span over the current log"
        );
    }

    #[test]
    fn eviction_by_non_voice_recomputes_to_the_next_retained_voice_boundary() {
        let mut preroll = PreRoll::default();
        preroll.record_voice_activity(1, 10_800_000, None);
        preroll.record_voice_activity(1, 10_700_000, None);
        preroll.record_voice_activity(1, 10_900_000, None);
        assert_eq!(
            voice_spans(&preroll),
            vec![
                (10_800_000, Some(10_900_000), false),
                (10_700_000, Some(10_800_000), false),
                (10_900_000, None, false),
            ]
        );
        fill_non_voice_to_capacity(&mut preroll, 1);
        preroll.remember(filler_non_voice(1, 1_100_000));
        assert_eq!(
            voice_spans(&preroll),
            vec![(10_700_000, Some(10_900_000), false), (10_900_000, None, false)],
            "after V(10.8) is evicted, the next retained Voice W(10.9) closes O(10.7)"
        );
    }

    #[test]
    fn new_voice_in_another_scene_evicts_a_boundary_and_recomputes_the_evicted_scene() {
        let mut preroll = PreRoll::default();
        preroll.record_voice_activity(2, 10_800_000, None);
        preroll.record_voice_activity(2, 10_700_000, None);
        fill_non_voice_to_capacity(&mut preroll, 1);
        // The new Voice belongs to scene 1 but evicts scene 2's V(10.8).
        preroll.record_voice_activity(1, 10_900_000, None);
        assert_eq!(
            voice_spans(&preroll),
            vec![(10_700_000, None, false), (10_900_000, None, false)],
            "scene 2 must be recomputed even though the inserting record is a scene-1 Voice"
        );
    }

    #[test]
    fn evicting_an_explicit_closed_boundary_recomputes_derived_ends_but_keeps_explicit_until() {
        let mut preroll = PreRoll::default();
        preroll.record_voice_activity(1, 10_800_000, Some(10_850_000));
        preroll.record_voice_activity(1, 10_700_000, None);
        preroll.record_voice_activity(1, 10_900_000, Some(10_950_000));
        assert_eq!(
            voice_spans(&preroll),
            vec![
                (10_800_000, Some(10_850_000), true),
                (10_700_000, Some(10_800_000), false),
                (10_900_000, Some(10_950_000), true),
            ]
        );
        fill_non_voice_to_capacity(&mut preroll, 1);
        preroll.remember(filler_non_voice(1, 1_100_000));
        assert_eq!(
            voice_spans(&preroll),
            vec![
                (10_700_000, Some(10_900_000), false),
                (10_900_000, Some(10_950_000), true),
            ],
            "the explicit boundary was evicted; O now closes at retained Voice R(10.9) while R keeps its explicit 10.95 end"
        );
    }
    fn outcome_image(tag: u8) -> media::frame::EncodedImage {
        media::frame::EncodedImage {
            width: 1,
            height: 1,
            pixels: vec![tag, tag, tag, 255],
            annotations: Vec::new(),
        }
    }

    fn merge_meta(formats: Vec<Encoding>) -> BatchMeta {
        let fake_feed = feed(&["raw"]);
        let viewport = Roi::new(0, 0, 64, 48).expect("viewport");
        BatchMeta {
            key: BlockKey {
                trigger: Handle { kernel: 7, slot: 0, generation: 1 },
                version: 1,
                deadline_us: 1_000,
                feed: 1,
            },
            formats,
            scene_generation: 1,
            geometry: Some(viewport),
            dpr: Some(1.0),
            scale: Some(AdapterScale::Device),
            missing: vec![("instant 0".into(), "test missing".into())],
            truncated: false,
            planned: 2,
            filled: 2,
            complete: true,
            duplicates: 0,
            frame_times_us: vec![100, 200],
            skipped_formats: vec![("preexisting".into(), "kept".into())],
            image_formats: Vec::new(),
            feed_id: "1".into(),
            prepared_us: 250,
            ids: vec![1, 2],
            snapshot: Arc::new(snapshot_of(&fake_feed, 1, viewport).expect("snapshot")),
            interaction: 0,
        }
    }

    /// Format outcomes are merged by their configured index, independent of
    /// the order workers finish them; a fatal format keeps only earlier
    /// images/ready blocks, exactly like the old sequential loop.
    #[test]
    fn merge_outcomes_keeps_config_order_and_stops_at_first_fatal_format() {
        let meta = merge_meta(vec![Encoding::Raw, Encoding::Flow, Encoding::Trail]);
        let outcomes = vec![
            Some(FormatOutcome::Done { image: outcome_image(1), ready: None, name: "raw" }),
            Some(FormatOutcome::Skipped { name: "flow", reason: "needs two frames".into() }),
            Some(FormatOutcome::Failed("the third format failed".into())),
            Some(FormatOutcome::Done { image: outcome_image(9), ready: None, name: "later" }),
        ];
        let merged = merge_outcomes(meta, outcomes, "hr-encode-0".into());
        assert_eq!(merged.error.as_deref(), Some("the third format failed"));
        assert_eq!(merged.images.len(), 1, "only the first image survives the fatal format");
        assert_eq!(merged.images[0].pixels, vec![1, 1, 1, 255]);
        assert_eq!(merged.image_formats, vec!["raw".to_owned()]);
        assert_eq!(
            merged.skipped_formats,
            vec![("preexisting".to_owned(), "kept".to_owned()), ("flow".to_owned(), "needs two frames".to_owned())]
        );
        assert_eq!(merged.formats, vec![Encoding::Raw, Encoding::Flow, Encoding::Trail]);
        assert_eq!(merged.encoded_on, "hr-encode-0");
        assert_eq!(merged.missing.len(), 1);
        assert_eq!(merged.frames, vec![1, 2]);
    }

    /// Submitting one block with two formats puts two work items on the
    /// existing pool threads; the last finisher merges them in configuration
    /// order (raw then flow), each with a ready block built on its worker.
    #[test]
    fn encode_pool_merges_parallel_formats_in_configuration_order() {
        let viewport = Roi::new(0, 0, 64, 48).expect("viewport");
        let requested = adapter::Rect { x: 0, y: 0, width: 64, height: 48 };
        let report = FrameGeometry {
            region: viewport,
            origin_dev: (0, 0),
            scale: AdapterScale::Device,
            dpr: 1.0,
            size: (64, 48),
            viewport: (64, 48),
            requested,
        };
        let make_frame = |id: u64, slope: u8| -> Arc<StoredFrame> {
            let mut pixels = vec![0u8; 64 * 48 * 4];
            for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
                pixel.copy_from_slice(&[(index as u8).wrapping_mul(slope), 80, 120, 255]);
            }
            Arc::new(StoredFrame {
                id,
                width: 64,
                height: 48,
                pixels,
                encoded: false,
                captured_us: 100 + id * 100,
                sequence: id,
                scene: 1,
                geometry: viewport,
            })
        };
        let build_job = || EncodeJob {
            key: BlockKey {
                trigger: Handle { kernel: 7, slot: 0, generation: 1 },
                version: 1,
                deadline_us: 1_200,
                feed: 1,
            },
            frames: vec![make_frame(1, 3), make_frame(2, 7)],
            formats: vec![Encoding::Raw, Encoding::Flow],
            params: EncodeParams::default(),
            events: Vec::new(),
            scene_generation: 1,
            geometry: Some(viewport),
            dpr: Some(1.0),
            scale: Some(AdapterScale::Device),
            report: Some(report),
            quality: 80,
            missing: Vec::new(),
            truncated: false,
            planned: 2,
            filled: 2,
            complete: true,
            duplicates: 0,
            frame_times_us: vec![200, 300],
            skipped_formats: Vec::new(),
            image_formats: Vec::new(),
            feed_id: "1".into(),
            prepared_us: 400,
            snapshot: Arc::new(snapshot_of(&feed(&["raw", "flow"]), 1, viewport).expect("snapshot")),
        };
        let pool = EncodePool::new(2);
        pool.submit(build_job());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let result = loop {
            if let Some(result) = pool.poll().into_iter().next() {
                break result;
            }
            assert!(std::time::Instant::now() < deadline, "the pool did not return the merged result");
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert_eq!(result.error, None);
        assert_eq!(result.formats, vec![Encoding::Raw, Encoding::Flow]);
        assert_eq!(result.image_formats, vec!["raw".to_owned(), "flow".to_owned()]);
        assert_eq!(result.images.len(), 2);
        assert_eq!(result.images[0].width, 64, "raw image first in configured order");
        assert_eq!(result.images[1].width, 64, "flow image second");
        #[cfg(feature = "browser-host")]
        {
            assert_eq!(result.ready.len(), 2, "both formats have a ready block when the report exists");
            assert_eq!(result.ready[0].key().format.as_str(), "raw");
            assert_eq!(result.ready[1].key().format.as_str(), "flow");
        }
        #[cfg(not(feature = "browser-host"))]
        assert!(result.ready.is_empty(), "no JPEG URL without the browser codec");
        assert_eq!(result.frames, vec![1, 2]);
        assert!(result.encoded_on == "hr-encode-0" || result.encoded_on == "hr-encode-1", "merged on a pool worker: {}", result.encoded_on);
    }

    #[test]
    fn plan_bounds_preroll_window_and_clamps_negative_start() {
        use crate::{
            Ring,
            contract::{
                TriggerConfig,
                config::{FeedSpec, FeedWindow, RenewMode, SourceKind, TargetKind},
            },
            host::{
                HostDeps,
                config::HostConfig,
                testing::{RecordingDevice, scene},
            },
        };

        let make_host = |preroll_ms: u64, fps: f64, period_ms: u64| {
            let mut host = Host::new(
                HostConfig::default(),
                HostDeps::new(Arc::new(RecordingDevice::new(scene(
                    "https://example.com",
                    1,
                    1,
                )))),
            );
            // Observe the initial scene viewport before registering the periodic trigger.
            for _ in 0..10 {
                host.step(100_000);
                if host.scene().viewport_roi().is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert!(host.scene().viewport_roi().is_some(), "scene viewport observed");
            let mut cfg = TriggerConfig::default();
            cfg.source.kind = SourceKind::Periodic;
            cfg.source.period_ms = Some(period_ms);
            cfg.target.kind = TargetKind::Llm;
            cfg.lifecycle.renew_mode = RenewMode::Auto;
            cfg.limits.expires_at_us = Some(u64::MAX / 2);
            cfg.limits.budget.rpm_class = crate::contract::config::RpmClass::Reserved;
            cfg.capture.feeds = vec![FeedSpec {
                id: 1,
                window: FeedWindow {
                    preroll_ms: Some(preroll_ms),
                    fps: Some(fps),
                    ..FeedWindow::default()
                },
                formats: vec!["raw".to_owned()],
                ..FeedSpec::default()
            }];
            let handle = host
                .register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), 100_000)
                .expect("periodic trigger registers");
            assert!(host.kernel().next_due_us(handle).is_some(), "periodic trigger has deadline");
            (host, handle)
        };

        // 1. Huge preroll_ms (u64::MAX) with large deadline fails fast, allocates 0 slots,
        // and emits FrameMissing exactly once across repeated plan() calls.
        let (host_huge, _h1) = make_host(u64::MAX, 120.0, 100_000_000);
        let mut preroll_huge = PreRoll::new(HostConfig::default(), Arc::new(FrameStore::new()), None);
        preroll_huge.plan(&host_huge, 100_000);
        preroll_huge.plan(&host_huge, 100_000);
        assert!(preroll_huge.slots.is_empty(), "oversized preroll must allocate no slots");
        let missing_huge = host_huge
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|e| e.kind == EventKind::FrameMissing)
            .count();
        assert_eq!(missing_huge, 1, "oversized preroll emits FrameMissing once");

        // 2. One-hour preroll at 120 fps (432,001 instants > MAX_INSTANTS) is rejected cleanly.
        let (host_hour, _h2) = make_host(3_600_000, 120.0, 10_000_000);
        let mut preroll_hour = PreRoll::new(HostConfig::default(), Arc::new(FrameStore::new()), None);
        preroll_hour.plan(&host_hour, 100_000);
        preroll_hour.plan(&host_hour, 100_000);
        assert!(preroll_hour.slots.is_empty());
        let missing_hour = host_hour
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|e| e.kind == EventKind::FrameMissing)
            .count();
        assert_eq!(missing_hour, 1);

        // 3. Negative start clamps cleanly to 0 and repeated planning stays deduplicated.
        let (host_clamp, _h3) = make_host(500, 10.0, 100);
        let mut preroll_clamp = PreRoll::new(HostConfig::default(), Arc::new(FrameStore::new()), None);
        preroll_clamp.plan(&host_clamp, 100_000);
        let count_once = preroll_clamp.slots.len();
        preroll_clamp.plan(&host_clamp, 100_000);
        assert_eq!(preroll_clamp.slots.len(), count_once, "repeated plan() must not duplicate slots");
        // deadline = 200_000 us, step = 100_000 us, clamped start = 0 -> [200_000, 100_000, 0]
        let mut instants: Vec<u64> = preroll_clamp.slots.iter().map(|s| s.instant_us).collect();
        instants.sort_unstable();
        assert_eq!(instants, vec![0, 100_000, 200_000]);
    }

    #[test]
    fn rejected_frame_diagnostics_are_bounded_and_cleared_by_clear() {
        use crate::host::config::HostConfig;

        let mut config = HostConfig::default();
        config.preroll.capacity_bytes = 1;
        let mut preroll = PreRoll::new(config, Arc::new(FrameStore::new()), None);
        let now = 1_000_000;
        let trigger = Handle { kernel: 1, slot: 0, generation: 1 };
        let scene = SceneState::default();
        let bus = EventBus::new(8);
        preroll.slots.push(Slot {
            trigger,
            version: 1,
            deadline_us: now,
            feed: 1,
            instant_us: now,
            geometry: None,
            scale: AdapterScale::Device,
            lead_us: 0,
            ticket: None,
            generation: scene.generation,
            settled: false,
            late: false,
            remedial: false,
            rearm: false,
            expected: None,
            report: None,
            unknown: None,
            failure: None,
            live: false,
        });
        for n in 0..300u64 {
            let ticket = adapter::Ticket::new(n + 1);
            preroll.slots[0].ticket = Some(ticket);
            let reply = CaptureReply {
                frame: adapter::Frame { w: 1, h: 1, format: "raw".into(), bytes: vec![7; 4] },
                geometry: None,
                started_us: now,
                finished_us: now,
            };
            preroll.ingest(ticket, &reply, &scene, now, &bus);
        }
        assert!(preroll.dropped().len() <= 64, "diagnostic queue must stay bounded: {}", preroll.dropped().len());
        assert_eq!(preroll.dropped().len(), 64, "the newest 64 rejected frames are retained");
        preroll.clear();
        assert!(preroll.dropped().is_empty(), "clear/estop must discard old frame-drop diagnostics");
    }

    #[test]
    fn capture_ticket_cleanup_survives_view_purge_timeout_and_clear() {
        use crate::host::{
            HostDeps,
            config::HostConfig,
            testing::{RecordingDevice, scene},
        };

        let trigger = Handle { kernel: 9, slot: 0, generation: 1 };
        let slot = |ticket: Option<adapter::Ticket>, feed: u32| Slot {
            trigger,
            version: 1,
            deadline_us: 1_000,
            feed,
            instant_us: 1_000,
            geometry: None,
            scale: AdapterScale::Device,
            lead_us: 0,
            ticket,
            generation: 0,
            settled: false,
            late: false,
            remedial: false,
            rearm: false,
            expected: None,
            report: None,
            unknown: None,
            failure: None,
            live: false,
        };

        let mut preroll = PreRoll::default();
        preroll.slots.push(slot(Some(adapter::Ticket::new(10)), crate::prompt::VIEW_FEED_ID));
        preroll.slots.push(slot(Some(adapter::Ticket::new(11)), 1));
        preroll.purge_view(trigger);
        assert_eq!(preroll.slots.len(), 1, "only the view feed slot is purged");
        assert_eq!(
            preroll.take_forgotten_captures(),
            vec![adapter::Ticket::new(10)],
            "purging a view capture hands its ticket to the host for bridge cleanup"
        );

        // A ticketed slot whose retention expired before the reply grace must
        // remain visible to the poll timeout loop; otherwise it is deleted
        // without ever reaching forget_capture_request.
        let mut config = HostConfig::default();
        config.preroll.retention_us = 0;
        let mut preroll = PreRoll::new(config, Arc::new(FrameStore::new()), None);
        preroll.slots.push(slot(Some(adapter::Ticket::new(20)), 1));
        let host = Host::new(
            HostConfig::default(),
            HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com", 1, 1)))),
        );
        preroll.gc(&host, 2_000);
        assert_eq!(preroll.slots.len(), 1, "gc keeps an unanswered capture until the poll timeout");

        preroll.clear();
        assert_eq!(
            preroll.take_forgotten_captures(),
            vec![adapter::Ticket::new(20)],
            "clear/estop hands its pending capture tickets to the host"
        );
    }

    #[test]
    fn stale_encode_result_does_not_clear_newer_job_tracking_for_the_same_key() {
        use crate::{
            Ring,
            contract::{
                TriggerConfig,
                config::{RenewMode, RpmClass, SourceKind, TargetKind},
            },
            host::{
                HostDeps,
                config::HostConfig,
                testing::{RecordingDevice, scene},
            },
        };

        let mut host = Host::new(
            HostConfig::default(),
            HostDeps::new(Arc::new(RecordingDevice::new(scene(
                "https://example.com",
                1,
                1,
            )))),
        );
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::Periodic;
        config.source.first_ms = Some(1);
        config.source.period_ms = Some(1_000);
        config.target.kind = TargetKind::Llm;
        config.lifecycle.renew_mode = RenewMode::Auto;
        config.limits.expires_at_us = Some(1_000_000_000);
        config.limits.budget.rpm_class = RpmClass::Reserved;
        let trigger = host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
            .expect("a periodic trigger");
        let version = host
            .kernel()
            .state(trigger)
            .expect("live state")
            .version()
            .get();

        let viewport = Roi::new(0, 0, 64, 48).expect("viewport");
        let mut view_feed = feed(&["raw"]);
        view_feed.id = crate::prompt::VIEW_FEED_ID;
        let old_snapshot =
            Arc::new(snapshot_of(&view_feed, version, viewport).expect("old snapshot"));
        let new_snapshot =
            Arc::new(snapshot_of(&view_feed, version, viewport).expect("new snapshot"));
        assert!(!Arc::ptr_eq(&old_snapshot, &new_snapshot));
        let key = BlockKey {
            trigger,
            version,
            deadline_us: 2_000,
            feed: crate::prompt::VIEW_FEED_ID,
        };
        let make_result = |snapshot: &Arc<FeedSnapshot>, scene_generation: u64| EncodeResult {
            key,
            images: Vec::new(),
            ready: Vec::new(),
            encoded_on: "test".to_owned(),
            error: None,
            feed_id: key.feed.to_string(),
            scene_generation,
            geometry: None,
            dpr: None,
            scale: None,
            frames: Vec::new(),
            missing: Vec::new(),
            truncated: false,
            planned: 0,
            filled: 0,
            complete: false,
            duplicates: 0,
            frame_times_us: Vec::new(),
            skipped_formats: Vec::new(),
            image_formats: Vec::new(),
            prepared_us: 0,
            formats: snapshot.encodings.clone(),
            snapshot: snapshot.clone(),
            interaction: 0,
        };

        let mut preroll = PreRoll::new(HostConfig::default(), Arc::new(FrameStore::new()), None);
        preroll.generation = host.scene().generation;
        // A changed view token purged the old snapshot and re-planned the same
        // BlockKey with a new snapshot; a newer encode is now in flight.
        preroll.specs.insert(key, new_snapshot.clone());
        preroll.inflight_owners.insert(key, new_snapshot.clone());
        preroll.inflight.insert(key);
        preroll.tiny_inflight.insert(key);
        preroll.reply_inflight.insert(key);
        preroll.readiness_abandoned.insert(key);

        preroll.finish(&host, make_result(&old_snapshot, preroll.generation), 1_000);

        assert!(
            preroll.inflight.contains(&key),
            "old result must not clear the newer job's inflight key"
        );
        assert!(
            preroll.tiny_inflight.contains(&key),
            "old result must not clear the newer tiny tracking"
        );
        assert!(
            preroll.reply_inflight.contains(&key),
            "old result must not clear the newer reply tracking"
        );
        assert!(
            preroll.readiness_abandoned.contains(&key),
            "old result must not clear the newer job's abandon marker"
        );
        assert!(
            preroll
                .inflight_owners
                .get(&key)
                .is_some_and(|owner| Arc::ptr_eq(owner, &new_snapshot)),
            "old result must not clear the newer job's ownership record"
        );

        // The current owner's own result still releases the tracking after a
        // purge left no replacement specification, so readiness keys do not
        // leak. A later stale result does not change that empty state.
        preroll.specs.remove(&key);
        preroll.finish(
            &host,
            make_result(&new_snapshot, preroll.generation + 1),
            1_000,
        );
        assert!(
            !preroll.inflight.contains(&key),
            "the owning result must clear inflight"
        );
        assert!(
            !preroll.tiny_inflight.contains(&key),
            "the owning result must clear tiny tracking"
        );
        assert!(
            !preroll.reply_inflight.contains(&key),
            "the owning result must clear reply tracking"
        );
        assert!(
            !preroll.readiness_abandoned.contains(&key),
            "the owning result must clear its abandon marker"
        );
        assert!(
            !preroll.inflight_owners.contains_key(&key),
            "the owning result must release ownership"
        );
        preroll.finish(
            &host,
            make_result(&old_snapshot, preroll.generation + 1),
            1_000,
        );
        assert!(
            !preroll.inflight.contains(&key),
            "a later stale result must not restore tracking"
        );
        assert!(!preroll.tiny_inflight.contains(&key));
        assert!(!preroll.reply_inflight.contains(&key));
        assert!(!preroll.readiness_abandoned.contains(&key));
        assert!(!preroll.inflight_owners.contains_key(&key));
    }

    #[test]
    fn submit_clears_stale_readiness_abandoned_for_a_new_attempt() {
        use crate::{
            Ring,
            contract::{
                TriggerConfig,
                config::{RenewMode, RpmClass, SourceKind, TargetKind},
            },
            host::{
                HostDeps,
                config::HostConfig,
                testing::{RecordingDevice, scene},
            },
        };

        let mut host = Host::new(
            HostConfig::default(),
            HostDeps::new(Arc::new(RecordingDevice::new(scene(
                "https://example.com",
                1,
                1,
            )))),
        );
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::Periodic;
        config.source.first_ms = Some(1);
        config.source.period_ms = Some(1_000);
        config.target.kind = TargetKind::Llm;
        config.lifecycle.renew_mode = RenewMode::Auto;
        config.limits.expires_at_us = Some(1_000_000_000);
        config.limits.budget.rpm_class = RpmClass::Reserved;
        let trigger = host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
            .expect("a periodic trigger");
        let version = host
            .kernel()
            .state(trigger)
            .expect("live state")
            .version()
            .get();
        let viewport = Roi::new(0, 0, 64, 48).expect("viewport");
        let mut view_feed = feed(&["raw"]);
        view_feed.id = crate::prompt::VIEW_FEED_ID;
        let snapshot = Arc::new(snapshot_of(&view_feed, version, viewport).expect("snapshot"));
        let key = BlockKey {
            trigger,
            version,
            deadline_us: 2_000,
            feed: crate::prompt::VIEW_FEED_ID,
        };
        let mut preroll = PreRoll::new(HostConfig::default(), Arc::new(FrameStore::new()), None);
        preroll.generation = host.scene().generation;
        preroll.slots.push(Slot {
            trigger,
            version,
            deadline_us: key.deadline_us,
            feed: key.feed,
            instant_us: key.deadline_us,
            geometry: None,
            scale: AdapterScale::Device,
            lead_us: 0,
            ticket: None,
            generation: preroll.generation,
            settled: true,
            late: false,
            remedial: false,
            rearm: false,
            expected: None,
            report: None,
            unknown: None,
            failure: None,
            live: false,
        });
        preroll.specs.insert(key, snapshot.clone());
        preroll.tiny_inflight.insert(key);
        preroll.reply_inflight.insert(key);
        preroll.readiness_abandoned.insert(key);

        preroll.submit(&host, key, 1_000);

        assert!(
            !preroll.readiness_abandoned.contains(&key),
            "a new attempt must clear the previous attempt's abandon marker"
        );
        assert!(
            preroll
                .inflight_owners
                .get(&key)
                .is_some_and(|owner| Arc::ptr_eq(owner, &snapshot)),
            "the submitted attempt is the current owner"
        );
        assert!(
            preroll.tiny_inflight.contains(&key),
            "the empty-frame raw job is classified tiny and queued"
        );
        assert!(
            !preroll.reply_inflight.contains(&key),
            "the new attempt must not inherit the older attempt's reply-wait class"
        );
        assert_eq!(
            preroll.pending_tiny_wait(),
            1,
            "the new attempt must be eligible for the bounded readiness wait"
        );
    }

    #[test]
    fn refused_pool_submission_rolls_back_tracking_and_reports_dropped_block() {
        use crate::{
            Ring,
            contract::{
                TriggerConfig,
                config::{RenewMode, RpmClass, SourceKind, TargetKind},
            },
            host::{
                HostDeps,
                config::HostConfig,
                testing::{RecordingDevice, scene},
            },
        };

        let mut host = Host::new(
            HostConfig::default(),
            HostDeps::new(Arc::new(RecordingDevice::new(scene(
                "https://example.com",
                1,
                1,
            )))),
        );
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::Periodic;
        config.source.first_ms = Some(1);
        config.source.period_ms = Some(1_000);
        config.target.kind = TargetKind::Llm;
        config.lifecycle.renew_mode = RenewMode::Auto;
        config.limits.expires_at_us = Some(1_000_000_000);
        config.limits.budget.rpm_class = RpmClass::Reserved;
        let trigger = host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
            .expect("a periodic trigger");
        let version = host
            .kernel()
            .state(trigger)
            .expect("live state")
            .version()
            .get();
        let viewport = Roi::new(0, 0, 64, 48).expect("viewport");
        let mut view_feed = feed(&["raw"]);
        view_feed.id = crate::prompt::VIEW_FEED_ID;
        let snapshot = Arc::new(snapshot_of(&view_feed, version, viewport).expect("snapshot"));
        let key = BlockKey {
            trigger,
            version,
            deadline_us: 2_000,
            feed: crate::prompt::VIEW_FEED_ID,
        };

        let (jobs, jobs_rx) = std::sync::mpsc::channel::<EncodeTask>();
        drop(jobs_rx);
        let (tiny_jobs, tiny_jobs_rx) = std::sync::mpsc::channel::<EncodeTask>();
        drop(tiny_jobs_rx);
        let (results_tx, results) = std::sync::mpsc::channel::<EncodeResult>();
        let mut preroll = PreRoll::new(HostConfig::default(), Arc::new(FrameStore::new()), None);
        preroll.generation = host.scene().generation;
        preroll.pool = Some(EncodePool {
            jobs,
            tiny_jobs,
            results,
            results_tx,
            wake: None,
            threads: Vec::new(),
            tiny_thread: None,
            joined: Arc::new(AtomicUsize::new(0)),
        });
        preroll.slots.push(Slot {
            trigger,
            version,
            deadline_us: key.deadline_us,
            feed: key.feed,
            instant_us: key.deadline_us,
            geometry: None,
            scale: AdapterScale::Device,
            lead_us: 0,
            ticket: None,
            generation: preroll.generation,
            settled: true,
            late: false,
            remedial: false,
            rearm: false,
            expected: None,
            report: None,
            unknown: None,
            failure: None,
            live: false,
        });
        preroll.specs.insert(key, snapshot);

        preroll.submit(&host, key, 1_000);

        assert!(
            !preroll.submitted.contains_key(&key),
            "refused submission must not stay submitted"
        );
        assert!(
            !preroll.inflight.contains(&key),
            "refused submission must not stay inflight"
        );
        assert!(
            !preroll.inflight_owners.contains_key(&key),
            "refused submission must not keep an owner"
        );
        assert!(
            preroll.skipped.contains(&key),
            "refused submission is handled once as skipped"
        );
        let events = host.bus().snapshot(0);
        assert!(
            events.iter().any(|event| {
                event.kind == EventKind::FrameDropped
                    && event.trigger == Some(trigger)
                    && event.data["reason"] == "encoder pool unavailable"
            }),
            "a refused submission must emit an explicit FrameDropped event"
        );
    }

    #[test]
    fn old_version_unknown_geometry_buckets_are_reclaimed() {
        use crate::{
            Ring,
            contract::{
                TriggerConfig,
                config::{RpmClass, SourceKind, TargetKind, RenewMode},
            },
            host::{
                HostDeps,
                config::HostConfig,
                testing::{RecordingDevice, scene},
            },
        };

        let mut host = Host::new(
            HostConfig::default(),
            HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com", 1, 1)))),
        );
        let mut cfg = TriggerConfig::default();
        cfg.source.kind = SourceKind::Periodic;
        cfg.source.first_ms = Some(1);
        cfg.source.period_ms = Some(1_000);
        cfg.target.kind = TargetKind::Llm;
        cfg.lifecycle.renew_mode = RenewMode::Auto;
        cfg.limits.expires_at_us = Some(1_000_000_000);
        cfg.limits.budget.rpm_class = RpmClass::Reserved;
        let handle = host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), 0)
            .expect("a periodic trigger");
        let version = host.kernel().state(handle).expect("live state").version().get();

        let mut preroll = PreRoll::new(HostConfig::default(), Arc::new(FrameStore::new()), None);
        let current = BucketKey { trigger: handle, version, feed: 1 };
        let stale = BucketKey { trigger: handle, version: version + 1, feed: 1 };
        preroll.buckets.insert(current, 1);
        preroll.buckets.insert(stale, 2);
        preroll.gc(&host, 10);
        assert_eq!(preroll.buckets.len(), 1, "old-version buckets must not accumulate while a Trigger is upgraded");
        assert!(preroll.buckets.contains_key(&current), "the effective configuration version keeps its bucket");
        assert!(!preroll.buckets.contains_key(&stale), "a version with no slot and no live config is reclaimed");
    }
}

#[cfg(test)]
mod review_r2_tiny_classification_tests;

#[cfg(test)]
mod review_r5_encoder_thread_accounting_tests;
