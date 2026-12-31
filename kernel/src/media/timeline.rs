//! Bounded frame timeline: storage with timestamps, geometry and scene identity,
//! plus sampling by `FeedSpec` with missing and truncation reports.
//!
//! Owned by task T-V2. See `docs/ARCHITECTURE.md` section 10 and `docs/TIMELINE.md`.
//!
//! Rules implemented here:
//! - Time is injected: every timestamp and every `now_us` comes from the caller.
//! - A feed only sees frames of the current scene whose geometry equals its own
//!   ROI (the viewport for `roi: null`) and whose pixel scale matches.
//! - History that was not captured is reported as missing; nothing is synthesized.
//! - A frame can be referenced by several feeds at once; it is stored once and
//!   counted once per selection.
//! - `latest` means "newest available" and is bounded by `now_us`. The three
//!   historical windows (`at_ms`, `range_ms`, `preroll_ms`) are bounded by the
//!   anchor the caller passes: a frame captured after the anchor never enters
//!   that selection, however late the selection is made.
use std::{borrow::Cow, collections::VecDeque, str::FromStr, sync::Arc};

use serde::{Deserialize, Serialize, de};

use crate::{
    media::{
        codec::{self, CodecError},
        frame::StoredFrame,
    },
    roi::Roi,
};

/// Upper bound on the positions one window may request: theoretical instants
/// of a range or preroll window, slots of a `latest` window. A longer window
/// keeps its newest positions and reports `truncated`.
pub const MAX_INSTANTS: usize = 4096;

/// Pixel scale of a capture, as in `capture.feeds[i].scale`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scale {
    Css,
    Device,
}

/// Detail level of the images a feed produces, as in `capture.feeds[i].detail`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Detail {
    Low,
    High,
}

/// Encoding names of `capture.feeds[i].formats` (`docs/ARCHITECTURE.md` section 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Raw,
    Flow,
    Rgb,
    Rank,
    Slit,
    Boxes,
    Glyph,
    Trail,
    Grid,
}

impl Format {
    pub const ALL: [Self; 9] = [
        Self::Raw,
        Self::Flow,
        Self::Rgb,
        Self::Rank,
        Self::Slit,
        Self::Boxes,
        Self::Glyph,
        Self::Trail,
        Self::Grid,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Flow => "flow",
            Self::Rgb => "rgb",
            Self::Rank => "rank",
            Self::Slit => "slit",
            Self::Boxes => "boxes",
            Self::Glyph => "glyph",
            Self::Trail => "trail",
            Self::Grid => "grid",
        }
    }
}

/// The name is not one of the nine encodings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownFormat;

impl FromStr for Format {
    type Err = UnknownFormat;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|format| format.as_str() == name)
            .ok_or(UnknownFormat)
    }
}

/// Sampling window of a feed, as in `capture.feeds[i].window`. Offsets are
/// milliseconds relative to the anchor: `select` anchors at `now_us`,
/// `select_for_deadline` and `select_at` anchor at the moment the caller gives.
/// Negative means before.
///
/// `AtMs`, `RangeMs` and `PrerollMs` are historical windows: they describe the
/// picture as of the anchor, so frames captured after the anchor are not part
/// of them. `Latest` has no anchor of its own; it takes the newest frames
/// available at `now_us`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Window {
    /// The `count` most recent frames whose age is at most `max_age_ms`.
    Latest { count: u32, max_age_ms: u64 },
    /// The frame nearest to `anchor + at_ms`.
    AtMs { at_ms: i64 },
    /// Uniform sampling of `[anchor + a, anchor + b]` at `fps`, both ends included.
    RangeMs { range_ms: [i64; 2], fps: f64 },
    /// Uniform sampling of `[deadline - preroll_ms, deadline]` at `fps`, both ends included.
    PrerollMs { preroll_ms: u64, fps: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowKind {
    Latest,
    AtMs,
    RangeMs,
    PrerollMs,
}

impl Window {
    pub const fn kind(self) -> WindowKind {
        match self {
            Self::Latest { .. } => WindowKind::Latest,
            Self::AtMs { .. } => WindowKind::AtMs,
            Self::RangeMs { .. } => WindowKind::RangeMs,
            Self::PrerollMs { .. } => WindowKind::PrerollMs,
        }
    }

    /// Requested frame rate, for the windows that have one.
    pub const fn fps(self) -> Option<f64> {
        match self {
            Self::Latest { .. } | Self::AtMs { .. } => None,
            Self::RangeMs { fps, .. } | Self::PrerollMs { fps, .. } => Some(fps),
        }
    }

    /// Whether the window describes the picture as of the anchor, so that the
    /// anchor is its upper bound. `false` only for `latest`, which is bounded
    /// by `now_us`.
    pub const fn is_historical(self) -> bool {
        !matches!(self, Self::Latest { .. })
    }
}

/// Why a specification cannot be sampled as written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecError {
    /// `fps` must be finite and greater than zero.
    InvalidFps,
    /// `range_ms` must satisfy `a <= b`.
    InvalidRange,
    /// The window asks for more than `MAX_INSTANTS` instants and will be truncated.
    TooManyInstants,
}

/// One `capture.feeds[i]` entry. `formats`, `quality` and `detail` describe the
/// images the feed produces; they are carried here for the encoder and take no
/// part in frame matching.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedSpec {
    pub id: String,
    #[serde(default, with = "roi_json")]
    pub roi: Option<Roi>,
    pub scale: Scale,
    pub window: Window,
    pub formats: Vec<Format>,
    pub quality: u8,
    pub detail: Detail,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_frames: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

impl FeedSpec {
    /// A device-scale feed of the whole viewport producing raw images.
    pub fn new(id: impl Into<String>, scale: Scale, window: Window) -> Self {
        Self {
            id: id.into(),
            roi: None,
            scale,
            window,
            formats: vec![Format::Raw],
            quality: 90,
            detail: Detail::High,
            max_frames: None,
            max_bytes: None,
        }
    }

    pub fn with_roi(mut self, roi: Roi) -> Self {
        self.roi = Some(roi);
        self
    }

    pub fn with_budget(mut self, max_frames: Option<u32>, max_bytes: Option<u64>) -> Self {
        self.max_frames = max_frames;
        self.max_bytes = max_bytes;
        self
    }

    /// Checks what `select` cannot repair. `TooManyInstants` is advisory: the
    /// selection still succeeds, truncated to the newest positions.
    pub fn validate(&self) -> Result<(), SpecError> {
        match self.window {
            Window::Latest { count, .. } => (count as usize > MAX_INSTANTS)
                .then_some(SpecError::TooManyInstants)
                .map_or(Ok(()), Err),
            Window::AtMs { .. } => Ok(()),
            Window::RangeMs { range_ms, fps } => {
                let step = step_us(fps).ok_or(SpecError::InvalidFps)?;
                if range_ms[0] > range_ms[1] {
                    return Err(SpecError::InvalidRange);
                }
                grid(range_ms, step).dropped().then_some(SpecError::TooManyInstants).map_or(Ok(()), Err)
            }
            Window::PrerollMs { preroll_ms, fps } => {
                let step = step_us(fps).ok_or(SpecError::InvalidFps)?;
                Grid::ending_at(-i128::from(preroll_ms) * 1000, 0, step)
                    .dropped()
                    .then_some(SpecError::TooManyInstants)
                    .map_or(Ok(()), Err)
            }
        }
    }
}

/// A requested position in a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    /// Slot of a `latest` window; slot 0 is the newest requested frame.
    Latest { slot: usize },
    /// Requested instant of an `at_ms`, `range_ms` or `preroll_ms` window.
    /// `index` counts from the start of the requested grid; `target_us` is the
    /// instant on the monotonic clock (negative: before the clock's zero).
    Instant { index: usize, target_us: i64 },
    /// The window as a whole, used when the specification is invalid.
    Window,
}

impl Position {
    fn ordinal(self) -> (u8, usize) {
        match self {
            Self::Latest { slot } => (0, slot),
            Self::Instant { index, .. } => (1, index),
            Self::Window => (2, 0),
        }
    }
}

/// Why a requested position has no frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingReason {
    /// No frame of this geometry and scale exists in the current scene.
    NoFrame,
    /// Frames of this geometry exist, but only from an earlier scene.
    SceneChanged,
    /// The instant (or frame) is older than `now_us - retention_us`.
    OutOfRetention,
    /// The instant lies after the upper bound of the sampling (the anchor for a
    /// historical window, `now_us` for `latest`); no admitted frame can serve it.
    NotYet,
    /// Frames exist in the window, but none within half a period of the instant.
    Gap,
    /// A `latest` slot whose frame is older than `max_age_ms`.
    TooOld,
    /// The frame was dropped to satisfy `max_frames` or `max_bytes`.
    Budget,
    /// `fps` or `range_ms` is not usable.
    InvalidSpec,
    /// `roi: null` or `scale: css` needs a viewport that the timeline does not have.
    ViewportUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Missing {
    pub position: Position,
    pub reason: MissingReason,
}

/// One requested position and the frame that serves it, if any.
#[derive(Debug, Clone, Copy)]
pub struct Sample<'a> {
    pub position: Position,
    pub frame: Option<&'a StoredFrame>,
    /// `captured_us - target_us` in microseconds; zero for `latest` slots and misses.
    pub delta_us: i64,
}

/// Result of sampling one feed. `frames` are the distinct selected frames in
/// chronological order; `actual_times` is parallel to `frames`.
#[derive(Debug, Clone)]
pub struct Selection<'a> {
    pub feed_id: String,
    pub window: WindowKind,
    pub anchor_us: u64,
    /// Upper bound of this sampling: the anchor for `at_ms`, `range_ms` and
    /// `preroll_ms`, `now_us` for `latest`. No selected frame was captured after it.
    pub bound_us: u64,
    pub now_us: u64,
    /// Scene every selected frame belongs to.
    pub scene: Option<u64>,
    pub requested_fps: Option<f64>,
    /// `(n - 1) / (last - first)` over the selected frames; `None` below two frames.
    pub actual_fps: Option<f64>,
    pub frames: Vec<&'a StoredFrame>,
    pub actual_times: Vec<u64>,
    /// One entry per requested position, oldest first.
    pub samples: Vec<Sample<'a>>,
    /// Positions without a frame, in position order.
    pub missing: Vec<Missing>,
    /// The budget or the instant cap cut the window.
    pub truncated: bool,
    /// Stored bytes of the distinct selected frames.
    pub bytes: usize,
}

impl<'a> Selection<'a> {
    /// Selected timestamps relative to the anchor, in microseconds.
    pub fn relative_times(&self) -> Vec<i64> {
        self.actual_times
            .iter()
            .map(|&at| clamp_i64(i128::from(at) - i128::from(self.anchor_us)))
            .collect()
    }

    /// RGBA8 pixels of a selected frame; decodes it when `encoded`.
    pub fn pixels(&self, frame: &'a StoredFrame) -> Result<Cow<'a, [u8]>, CodecError> {
        codec::rgba8(frame)
    }
}

/// Why a frame was not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// Zero dimensions, no bytes, or raw pixels that are not `width * height * 4`.
    Invalid,
    /// The frame alone is larger than the whole capacity.
    TooLarge,
    /// A stored frame already uses this id.
    DuplicateId,
    /// Every stored frame is pinned and the new one does not fit beside them.
    AllPinned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    /// Stored; `evicted` lists the frames removed to make room, oldest first.
    Stored { evicted: Vec<u64> },
    Dropped(DropReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    pub frames: usize,
    pub bytes: usize,
    pub pinned: usize,
    pub pushed: u64,
    /// Frames rejected by `push`.
    pub dropped: u64,
    /// Frames removed by capacity pressure.
    pub evicted: u64,
    /// Frames removed by `expire`.
    pub expired: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Viewport {
    geometry: Roi,
    dpr: f64,
}

/// Standalone timelines own frames inline. The host can instead retain the
/// same immutable frame as its readers without copying the pixel buffer.
#[derive(Debug)]
enum SlotFrame {
    Owned(StoredFrame),
    Shared(Arc<StoredFrame>),
}

impl std::ops::Deref for SlotFrame {
    type Target = StoredFrame;

    fn deref(&self) -> &StoredFrame {
        match self {
            Self::Owned(frame) => frame,
            Self::Shared(frame) => frame,
        }
    }
}

#[derive(Debug)]
struct Slot {
    frame: SlotFrame,
    pins: u32,
}

/// Bounded store of captured frames, oldest first by `(captured_us, sequence, id)`.
#[derive(Debug)]
pub struct Timeline {
    slots: VecDeque<Slot>,
    capacity_bytes: usize,
    retention_us: u64,
    bytes: usize,
    viewport: Option<Viewport>,
    scene: Option<u64>,
    /// Largest `(captured_us, sequence, id)` ever pushed; survives eviction/expiry
    /// so a late older frame cannot take the scene back after the newest leaves.
    newest_key: Option<(u64, u64, u64)>,
    pushed: u64,
    dropped: u64,
    evicted: u64,
    expired: u64,
}

impl Timeline {
    pub fn new(capacity_bytes: usize, retention_us: u64) -> Self {
        Self {
            slots: VecDeque::new(),
            capacity_bytes,
            retention_us,
            bytes: 0,
            viewport: None,
            scene: None,
            newest_key: None,
            pushed: 0,
            dropped: 0,
            evicted: 0,
            expired: 0,
        }
    }

    /// Declares the current viewport in physical pixels and its device pixel
    /// ratio. Feeds with `roi: null` match frames of this geometry; feeds with
    /// `scale: css` are resolved against the ratio. A ratio that is not finite
    /// or is not positive counts as unknown.
    pub fn set_viewport(&mut self, geometry: Roi, dpr: f64) {
        self.viewport = Some(Viewport { geometry, dpr });
    }

    pub fn viewport(&self) -> Option<Roi> {
        self.viewport.map(|v| v.geometry)
    }

    pub fn device_pixel_ratio(&self) -> Option<f64> {
        self.viewport.map(|v| v.dpr).filter(usable_ratio)
    }

    pub fn capacity_bytes(&self) -> usize {
        self.capacity_bytes
    }

    pub fn retention_us(&self) -> u64 {
        self.retention_us
    }

    /// Scene of the newest frame ever pushed; frames of earlier scenes are never selected.
    pub fn scene(&self) -> Option<u64> {
        self.scene
    }

    pub fn stats(&self) -> Stats {
        Stats {
            frames: self.slots.len(),
            bytes: self.bytes,
            pinned: self.slots.iter().filter(|s| s.pins > 0).count(),
            pushed: self.pushed,
            dropped: self.dropped,
            evicted: self.evicted,
            expired: self.expired,
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Stored frames in chronological order.
    pub fn frames(&self) -> impl Iterator<Item = &StoredFrame> {
        self.slots.iter().map(|slot| &*slot.frame)
    }

    pub fn get(&self, id: u64) -> Option<&StoredFrame> {
        self.slots.iter().find(|slot| slot.frame.id == id).map(|slot| &*slot.frame)
    }

    /// RGBA8 pixels of a stored frame; decodes it when `encoded`.
    pub fn pixels(&self, id: u64) -> Result<Cow<'_, [u8]>, CodecError> {
        codec::rgba8(self.get(id).ok_or(CodecError::UnknownFrame)?)
    }

    /// Stores a frame, evicting the oldest unpinned frames while it does not
    /// fit. Pinned frames are never evicted; if only pinned frames remain the
    /// new frame is dropped.
    pub fn push(&mut self, frame: StoredFrame) -> PushOutcome {
        self.insert(SlotFrame::Owned(frame))
    }

    /// An outside reference keeps the allocation alive, never a timeline pin.
    pub(crate) fn push_shared(&mut self, frame: Arc<StoredFrame>) -> PushOutcome {
        self.insert(SlotFrame::Shared(frame))
    }

    fn insert(&mut self, frame: SlotFrame) -> PushOutcome {
        let size = frame.pixels.len();
        let valid = frame.width > 0
            && frame.height > 0
            && size > 0
            && (frame.encoded || codec::rgba_len(frame.width, frame.height) == Some(size));
        if !valid {
            return self.reject(DropReason::Invalid);
        }
        if size > self.capacity_bytes {
            return self.reject(DropReason::TooLarge);
        }
        if self.get(frame.id).is_some() {
            return self.reject(DropReason::DuplicateId);
        }
        // Pinned frames cannot be evicted. Only check pinned bytes when the
        // new frame would exceed remaining capacity and trigger eviction.
        let mut evicted = Vec::new();
        if self.bytes.saturating_add(size) > self.capacity_bytes {
            let pinned_bytes = self
                .slots
                .iter()
                .filter(|slot| slot.pins > 0)
                .fold(0usize, |total, slot| total.saturating_add(slot.frame.pixels.len()));
            if pinned_bytes.saturating_add(size) > self.capacity_bytes {
                return self.reject(DropReason::AllPinned);
            }
            while self.bytes.saturating_add(size) > self.capacity_bytes {
                let Some(at) = self.slots.iter().position(|slot| slot.pins == 0) else {
                    return self.reject(DropReason::AllPinned);
                };
                let slot = self.slots.remove(at).expect("index from position");
                self.bytes -= slot.frame.pixels.len();
                self.evicted += 1;
                evicted.push(slot.frame.id);
            }
        }
        let key = (frame.captured_us, frame.sequence, frame.id);
        if self.newest_key.as_ref().is_none_or(|newest| key > *newest) {
            // Newest by the same (captured_us, sequence, id) order used for storage.
            // Remember it even if this frame is later evicted or expired: scene()
            // is the newest frame ever pushed, not the newest one still stored.
            self.newest_key = Some(key);
            self.scene = Some(frame.scene);
        }
        let at = if self.slots.back().is_none_or(|last| {
            (last.frame.captured_us, last.frame.sequence, last.frame.id) <= key
        }) {
            self.slots.len()
        } else {
            self.slots
                .partition_point(|slot| (slot.frame.captured_us, slot.frame.sequence, slot.frame.id) <= key)
        };
        self.bytes += size;
        self.pushed += 1;
        self.slots.insert(at, Slot { frame, pins: 0 });
        PushOutcome::Stored { evicted }
    }

    fn reject(&mut self, reason: DropReason) -> PushOutcome {
        self.dropped += 1;
        PushOutcome::Dropped(reason)
    }

    /// Removes unpinned frames older than `now_us - retention_us` and returns
    /// their ids in chronological order.
    pub fn expire(&mut self, now_us: u64) -> Vec<u64> {
        let Self { slots, bytes, expired, retention_us, .. } = self;
        let mut ids = Vec::new();
        slots.retain(|slot| {
            let keep = slot.pins > 0 || within_retention(slot.frame.captured_us, *retention_us, now_us);
            if !keep {
                *bytes -= slot.frame.pixels.len();
                *expired += 1;
                ids.push(slot.frame.id);
            }
            keep
        });
        ids
    }

    /// Holds a frame against eviction and expiry. Pins are counted, so several
    /// consumers can hold the same frame. Returns false for an unknown id.
    pub fn pin(&mut self, id: u64) -> bool {
        match self.slots.iter_mut().find(|slot| slot.frame.id == id) {
            Some(slot) => {
                slot.pins = slot.pins.saturating_add(1);
                true
            }
            None => false,
        }
    }

    /// Releases one pin. Returns false when the frame is unknown or not pinned.
    pub fn unpin(&mut self, id: u64) -> bool {
        match self.slots.iter_mut().find(|slot| slot.frame.id == id) {
            Some(slot) if slot.pins > 0 => {
                slot.pins -= 1;
                true
            }
            _ => false,
        }
    }

    pub fn pin_count(&self, id: u64) -> u32 {
        self.slots.iter().find(|slot| slot.frame.id == id).map_or(0, |slot| slot.pins)
    }

    /// Samples a feed with the anchor at `now_us`.
    ///
    /// Every window is bounded by `now_us` here: `latest` returns the newest
    /// frames available at `now_us`, and the historical windows describe the
    /// picture as of `now_us`. Use [`Timeline::select_at`] or
    /// [`Timeline::select_for_deadline`] to sample as of an earlier moment.
    pub fn select(&self, feed: &FeedSpec, now_us: u64) -> Selection<'_> {
        self.select_anchored(feed, now_us, now_us)
    }

    /// Samples a feed for a trigger due at `deadline_us`, which may lie in the
    /// future. Instants after `now_us` are reported as `NotYet`; frames already
    /// selected can be pinned until the deadline.
    ///
    /// The historical windows are bounded by `deadline_us`, not by `now_us`: a
    /// frame captured after the deadline belongs to a later request and is
    /// never mixed into this one, even when the call is made late. A `latest`
    /// window ignores the deadline and returns the newest frames available at
    /// `now_us`.
    pub fn select_for_deadline(&self, deadline_us: u64, feed: &FeedSpec, now_us: u64) -> Selection<'_> {
        self.select_anchored(feed, deadline_us, now_us)
    }

    /// Samples a feed for a request anchored at `anchor_us` and observed at
    /// `now_us`. Same rules as [`Timeline::select_for_deadline`], with the
    /// anchor named for callers that do not schedule by deadline.
    pub fn select_at(&self, feed: &FeedSpec, anchor_us: u64, now_us: u64) -> Selection<'_> {
        self.select_anchored(feed, anchor_us, now_us)
    }

    fn select_anchored(&self, feed: &FeedSpec, anchor_us: u64, now_us: u64) -> Selection<'_> {
        let window = feed.window;
        // `latest` means "newest available" and stays bounded by `now_us`. The
        // historical windows are bounded by the anchor, so a frame that was
        // captured after it does not leak into a request that was scheduled
        // late. A frame from the observer's own future is never admitted.
        let bound_us = if window.is_historical() { anchor_us.min(now_us) } else { now_us };
        let mut out = Selection {
            feed_id: feed.id.clone(),
            window: window.kind(),
            anchor_us,
            bound_us,
            now_us,
            scene: self.scene,
            requested_fps: window.fps(),
            actual_fps: None,
            frames: Vec::new(),
            actual_times: Vec::new(),
            samples: Vec::new(),
            missing: Vec::new(),
            truncated: false,
            bytes: 0,
        };
        let mut samples: Vec<Sample<'_>> = Vec::new();

        // Frames of this feed's geometry and scale, split into the current
        // scene and earlier scenes. Both lists are chronological.
        let (eligible, foreign_kept, out_of_retention, fallback) =
            self.partition_window_slots(feed, bound_us, now_us);

        match window {
            Window::Latest { count, max_age_ms } => {
                let wanted = count as usize;
                let count = wanted.min(MAX_INSTANTS);
                out.truncated = wanted > MAX_INSTANTS;
                let max_age_us = max_age_ms.saturating_mul(1000);
                let fresh_from = eligible.partition_point(|&i| now_us - self.frame(i).captured_us > max_age_us);
                let fresh = &eligible[fresh_from..];
                let take = fresh.len().min(count);
                for (slot, &i) in fresh.iter().rev().take(take).enumerate() {
                    samples.push(Sample {
                        position: Position::Latest { slot },
                        frame: Some(self.frame(i)),
                        delta_us: 0,
                    });
                }
                samples.reverse();
                if take < count {
                    let reason = if take < eligible.len() {
                        MissingReason::TooOld
                    } else if out_of_retention {
                        MissingReason::OutOfRetention
                    } else {
                        fallback
                    };
                    out.missing.extend((take..count).map(|slot| Missing {
                        position: Position::Latest { slot },
                        reason,
                    }));
                }
            }
            Window::AtMs { at_ms } => {
                let target = i128::from(anchor_us) + i128::from(at_ms) * 1000;
                let position = Position::Instant {
                    index: 0,
                    target_us: clamp_i64(target),
                };
                match classify(target, bound_us, now_us, self.retention_us) {
                    Some(reason) => out.missing.push(Missing { position, reason }),
                    None => {
                        // The nearest frame decides which scene the instant
                        // belongs to; an earlier scene's frame is not borrowed.
                        let at = target as u64;
                        let mine = self.nearest_of(&eligible, at);
                        let theirs = self.nearest_of(&foreign_kept, at);
                        let earlier_scene = match (mine, theirs) {
                            (Some(m), Some(t)) => (t.0, t.1) <= (m.0, m.1),
                            (None, Some(_)) => true,
                            _ => false,
                        };
                        if earlier_scene {
                            out.missing.push(Missing {
                                position,
                                reason: MissingReason::SceneChanged,
                            });
                        } else if let Some((_, _, index)) = mine {
                            samples.push(self.sample(position, index, target));
                        } else {
                            out.missing.push(Missing { position, reason: fallback });
                        }
                    }
                }
            }
            Window::RangeMs { range_ms, fps } => {
                let start = i128::from(range_ms[0]) * 1000;
                let end = i128::from(range_ms[1]) * 1000;
                self.sample_grid(&mut out, &mut samples, start, end, fps, false, &eligible, &foreign_kept, fallback);
            }
            Window::PrerollMs { preroll_ms, fps } => {
                let start = -i128::from(preroll_ms) * 1000;
                self.sample_grid(&mut out, &mut samples, start, 0, fps, true, &eligible, &foreign_kept, fallback);
            }
        }

        settle(feed, out, samples)
    }

    /// Samples the instants of a range or preroll window. Each instant takes
    /// the nearest unused frame within half a period, so a frame never serves
    /// two instants. A range starts at `start_us`; with `from_end` the grid is
    /// shifted so that its last instant is `end_us`, the trigger itself.
    #[allow(clippy::too_many_arguments)]
    fn sample_grid<'a>(
        &'a self,
        out: &mut Selection<'a>,
        samples: &mut Vec<Sample<'a>>,
        start_us: i128,
        end_us: i128,
        fps: f64,
        from_end: bool,
        eligible: &[usize],
        foreign: &[usize],
        fallback: MissingReason,
    ) {
        let Some(step) = step_us(fps).filter(|_| start_us <= end_us) else {
            out.missing.push(Missing {
                position: Position::Window,
                reason: MissingReason::InvalidSpec,
            });
            return;
        };
        let grid = if from_end {
            Grid::ending_at(start_us, end_us, step)
        } else {
            Grid::new(start_us, end_us, step)
        };
        out.truncated = grid.dropped();
        let half = step / 2;
        let mut used = vec![false; eligible.len()];
        for index in 0..grid.count {
            let target = i128::from(out.anchor_us) + grid.offset_us(index);
            let position = Position::Instant {
                index: grid.first + index,
                target_us: clamp_i64(target),
            };
            let reason = match classify(target, out.bound_us, out.now_us, self.retention_us) {
                Some(reason) => Some(reason),
                None => match self.nearest_in_cell(eligible, target as u64, half, &used) {
                    Some((pos, slot_idx)) => {
                        used[pos] = true;
                        samples.push(self.sample(position, slot_idx, target));
                        None
                    }
                    None if self.any_in_cell(foreign, target as u64, half) => Some(MissingReason::SceneChanged),
                    None if eligible.is_empty() => Some(fallback),
                    None => Some(MissingReason::Gap),
                },
            };
            if let Some(reason) = reason {
                out.missing.push(Missing { position, reason });
            }
        }
    }

    fn partition_window_slots(
        &self,
        feed: &FeedSpec,
        bound_us: u64,
        now_us: u64,
    ) -> (Vec<usize>, Vec<usize>, bool, MissingReason) {
        let geometry = feed.roi.or(self.viewport.map(|v| v.geometry));
        let ratio = self.device_pixel_ratio();
        let unresolved = (feed.roi.is_none() && geometry.is_none())
            || (feed.scale == Scale::Css && ratio.is_none());
        let mut eligible = Vec::new();
        let mut foreign_kept = Vec::new();
        let mut out_of_retention = false;
        let mut had_foreign = false;
        if !unresolved && let Some(geometry) = geometry {
            let upper = self
                .slots
                .partition_point(|slot| slot.frame.captured_us <= bound_us);
            let mut first_kept = 0usize;
            let mut hi = upper;
            while first_kept < hi {
                let mid = first_kept + (hi - first_kept) / 2;
                if !within_retention(
                    self.slots[mid].frame.captured_us,
                    self.retention_us,
                    now_us,
                ) {
                    first_kept = mid + 1;
                } else {
                    hi = mid;
                }
            }
            for slot in self.slots.range(..first_kept) {
                let frame = &slot.frame;
                if frame.geometry != geometry || !scale_fits(feed.scale, frame, ratio) {
                    continue;
                }
                if Some(frame.scene) == self.scene {
                    out_of_retention = true;
                } else {
                    had_foreign = true;
                }
            }
            let track_foreign = !matches!(feed.window, Window::Latest { .. });
            for (rel, slot) in self.slots.range(first_kept..upper).enumerate() {
                let index = first_kept + rel;
                let frame = &slot.frame;
                if frame.geometry != geometry || !scale_fits(feed.scale, frame, ratio) {
                    continue;
                }
                if Some(frame.scene) == self.scene {
                    eligible.push(index);
                } else {
                    had_foreign = true;
                    if track_foreign {
                        foreign_kept.push(index);
                    }
                }
            }
        }
        let fallback = if unresolved {
            MissingReason::ViewportUnknown
        } else if !had_foreign {
            MissingReason::NoFrame
        } else {
            MissingReason::SceneChanged
        };
        (eligible, foreign_kept, out_of_retention, fallback)
    }

    fn frame(&self, index: usize) -> &StoredFrame {
        &self.slots[index].frame
    }

    fn sample(&self, position: Position, index: usize, target: i128) -> Sample<'_> {
        let frame = self.frame(index);
        Sample {
            position,
            frame: Some(frame),
            delta_us: clamp_i64(i128::from(frame.captured_us) - target),
        }
    }

    /// Nearest frame to `target` as `(distance, captured_us, index)`; a tie
    /// goes to the earlier frame.
    fn nearest_of(&self, pool: &[usize], target: u64) -> Option<(u64, u64, usize)> {
        let at = pool.partition_point(|&i| self.frame(i).captured_us < target);
        let before = at.checked_sub(1).map(|i| pool[i]);
        let after = pool.get(at).copied();
        let nearest = |index: usize| {
            let captured = self.frame(index).captured_us;
            (captured.abs_diff(target), captured, index)
        };
        match (before, after) {
            (Some(b), Some(a)) => Some(nearest(b).min(nearest(a))),
            (Some(b), None) => Some(nearest(b)),
            (None, Some(a)) => Some(nearest(a)),
            (None, None) => None,
        }
    }

    /// Nearest unused frame within `half` microseconds of `target`; returns
    /// `(pool_pos, slot_index)` with ties broken in favour of the earlier frame.
    fn nearest_in_cell(&self, pool: &[usize], target: u64, half: u64, used: &[bool]) -> Option<(usize, usize)> {
        let (lo, hi) = cell(target, half);
        let from = pool.partition_point(|&i| self.frame(i).captured_us < lo);
        let to = from + pool[from..].partition_point(|&i| self.frame(i).captured_us <= hi);
        pool[from..to]
            .iter()
            .enumerate()
            .filter_map(|(rel, &slot_idx)| {
                let pos = from + rel;
                (!used[pos]).then_some((pos, slot_idx))
            })
            .min_by_key(|&(_, i)| (self.frame(i).captured_us.abs_diff(target), self.frame(i).captured_us))
    }

    fn any_in_cell(&self, pool: &[usize], target: u64, half: u64) -> bool {
        let (lo, hi) = cell(target, half);
        let at = pool.partition_point(|&i| self.frame(i).captured_us < lo);
        pool.get(at).is_some_and(|&i| self.frame(i).captured_us <= hi)
    }

    /// Samples a feed for a request due at `anchor_us` while its block is
    /// still being prepared, `now_us < anchor_us`.
    ///
    /// Same rules as [`Timeline::select_for_deadline`], with one difference:
    /// an instant at or before the anchor is not `NotYet` merely because it
    /// lies in the future. It is served by a frame within tolerance when one
    /// exists — the pre-roll captured the anchor's frame early, before the
    /// anchor — and reported as `NotYet` when none does. An instant after the
    /// anchor stays `NotYet`, and a frame captured after the anchor never
    /// enters, exactly as in the other entry points.
    ///
    /// This entry point has a sampling path of its own: the three existing
    /// entry points and the functions they share are not touched by it.
    pub fn select_prepared(&self, feed: &FeedSpec, anchor_us: u64, now_us: u64) -> Selection<'_> {
        let window = feed.window;
        // `latest` means "newest available" and stays bounded by `now_us`. The
        // historical windows are bounded by the anchor, so a frame that was
        // captured after it does not leak into a request that was scheduled
        // late. A frame from the observer's own future is never admitted.
        let bound_us = if window.is_historical() { anchor_us.min(now_us) } else { now_us };
        let mut out = Selection {
            feed_id: feed.id.clone(),
            window: window.kind(),
            anchor_us,
            bound_us,
            now_us,
            scene: self.scene,
            requested_fps: window.fps(),
            actual_fps: None,
            frames: Vec::new(),
            actual_times: Vec::new(),
            samples: Vec::new(),
            missing: Vec::new(),
            truncated: false,
            bytes: 0,
        };
        let mut samples: Vec<Sample<'_>> = Vec::new();

        // Frames of this feed's geometry and scale, split into the current
        // scene and earlier scenes. Both lists are chronological.
        let (eligible, foreign_kept, out_of_retention, fallback) =
            self.partition_window_slots(feed, bound_us, now_us);

        match window {
            Window::Latest { count, max_age_ms } => {
                let wanted = count as usize;
                let count = wanted.min(MAX_INSTANTS);
                out.truncated = wanted > MAX_INSTANTS;
                let max_age_us = max_age_ms.saturating_mul(1000);
                let fresh_from = eligible.partition_point(|&i| now_us - self.frame(i).captured_us > max_age_us);
                let fresh = &eligible[fresh_from..];
                let take = fresh.len().min(count);
                for (slot, &i) in fresh.iter().rev().take(take).enumerate() {
                    samples.push(Sample {
                        position: Position::Latest { slot },
                        frame: Some(self.frame(i)),
                        delta_us: 0,
                    });
                }
                samples.reverse();
                if take < count {
                    let reason = if take < eligible.len() {
                        MissingReason::TooOld
                    } else if out_of_retention {
                        MissingReason::OutOfRetention
                    } else {
                        fallback
                    };
                    out.missing.extend((take..count).map(|slot| Missing {
                        position: Position::Latest { slot },
                        reason,
                    }));
                }
            }
            Window::AtMs { at_ms } => {
                let target = i128::from(anchor_us) + i128::from(at_ms) * 1000;
                let position = Position::Instant {
                    index: 0,
                    target_us: clamp_i64(target),
                };
                match prepared_reason(target, anchor_us, now_us, self.retention_us) {
                    Some(reason) => out.missing.push(Missing { position, reason }),
                    None => {
                        // The nearest frame decides which scene the instant
                        // belongs to; an earlier scene's frame is not borrowed.
                        let at = target as u64;
                        let mine = self.nearest_of(&eligible, at);
                        let theirs = self.nearest_of(&foreign_kept, at);
                        let earlier_scene = match (mine, theirs) {
                            (Some(m), Some(t)) => (t.0, t.1) <= (m.0, m.1),
                            (None, Some(_)) => true,
                            _ => false,
                        };
                        if earlier_scene {
                            out.missing.push(Missing {
                                position,
                                reason: MissingReason::SceneChanged,
                            });
                        } else if let Some((_, _, index)) = mine {
                            samples.push(self.sample(position, index, target));
                        } else {
                            // An instant that lies in the future and has no
                            // frame yet is `NotYet`.
                            let reason = if target > i128::from(bound_us) {
                                MissingReason::NotYet
                            } else {
                                fallback
                            };
                            out.missing.push(Missing { position, reason });
                        }
                    }
                }
            }
            Window::RangeMs { range_ms, fps } => {
                let start = i128::from(range_ms[0]) * 1000;
                let end = i128::from(range_ms[1]) * 1000;
                self.sample_grid_prepared(&mut out, &mut samples, start, end, fps, false, &eligible, &foreign_kept, fallback);
            }
            Window::PrerollMs { preroll_ms, fps } => {
                let start = -i128::from(preroll_ms) * 1000;
                self.sample_grid_prepared(&mut out, &mut samples, start, 0, fps, true, &eligible, &foreign_kept, fallback);
            }
        }

        settle(feed, out, samples)
    }

    /// The grid of [`Timeline::select_prepared`]: as [`Timeline::sample_grid`],
    /// with an instant that lies in the future and has no frame in tolerance
    /// reported as `NotYet`.
    #[allow(clippy::too_many_arguments)]
    fn sample_grid_prepared<'a>(
        &'a self,
        out: &mut Selection<'a>,
        samples: &mut Vec<Sample<'a>>,
        start_us: i128,
        end_us: i128,
        fps: f64,
        from_end: bool,
        eligible: &[usize],
        foreign: &[usize],
        fallback: MissingReason,
    ) {
        let Some(step) = step_us(fps).filter(|_| start_us <= end_us) else {
            out.missing.push(Missing {
                position: Position::Window,
                reason: MissingReason::InvalidSpec,
            });
            return;
        };
        let grid = if from_end {
            Grid::ending_at(start_us, end_us, step)
        } else {
            Grid::new(start_us, end_us, step)
        };
        out.truncated = grid.dropped();
        let half = step / 2;
        let mut used = vec![false; eligible.len()];
        for index in 0..grid.count {
            let target = i128::from(out.anchor_us) + grid.offset_us(index);
            let position = Position::Instant {
                index: grid.first + index,
                target_us: clamp_i64(target),
            };
            let reason = match prepared_reason(target, out.anchor_us, out.now_us, self.retention_us) {
                Some(reason) => Some(reason),
                None => match self.nearest_in_cell(eligible, target as u64, half, &used) {
                    Some((pos, slot_idx)) => {
                        used[pos] = true;
                        samples.push(self.sample(position, slot_idx, target));
                        None
                    }
                    None if target > i128::from(out.bound_us) => Some(MissingReason::NotYet),
                    None if self.any_in_cell(foreign, target as u64, half) => Some(MissingReason::SceneChanged),
                    None if eligible.is_empty() => Some(fallback),
                    None => Some(MissingReason::Gap),
                },
            };
            if let Some(reason) = reason {
                out.missing.push(Missing { position, reason });
            }
        }
    }
}

/// Why an instant is not looked at in the prepared mode. An instant at or
/// before the anchor is looked at even when it lies in the future; an instant
/// after the anchor is `NotYet`. The retention rule is `classify`'s.
fn prepared_reason(target: i128, anchor_us: u64, now_us: u64, retention_us: u64) -> Option<MissingReason> {
    if target > i128::from(anchor_us) {
        return Some(MissingReason::NotYet);
    }
    if target < 0 || target + i128::from(retention_us) < i128::from(now_us) {
        return Some(MissingReason::OutOfRetention);
    }
    None
}

/// Applies the budget (keeping the newest frames that fit) and fills in the
/// frame list, timestamps, byte count and actual frame rate.
fn settle<'a>(feed: &FeedSpec, mut out: Selection<'a>, mut samples: Vec<Sample<'a>>) -> Selection<'a> {
    // Distinct frames, then the budget: keep the newest frames that fit.
    let mut frames: Vec<&StoredFrame> = Vec::new();
    for sample in &samples {
        if let Some(frame) = sample.frame
            && frames.last().is_none_or(|last| last.id != frame.id)
        {
            frames.push(frame);
        }
    }
    let mut cut = 0;
    if let Some(max) = feed.max_frames {
        cut = frames.len().saturating_sub(max as usize);
    }
    if let Some(max) = feed.max_bytes {
        let limit = usize::try_from(max).unwrap_or(usize::MAX);
        let mut total: usize = frames[cut..].iter().map(|f| f.pixels.len()).sum();
        while total > limit && cut < frames.len() {
            total -= frames[cut].pixels.len();
            cut += 1;
        }
    }
    if cut > 0 {
        out.truncated = true;
        for sample in &mut samples {
            if let Some(frame) = sample.frame
                && !frames[cut..].iter().any(|kept| std::ptr::eq(*kept, frame))
            {
                sample.frame = None;
                sample.delta_us = 0;
                out.missing.push(Missing {
                    position: sample.position,
                    reason: MissingReason::Budget,
                });
            }
        }
        frames.drain(..cut);
    }
    out.missing.sort_by_key(|missing| missing.position.ordinal());

    let mut total_bytes = 0usize;
    let mut actual_times = Vec::with_capacity(frames.len());
    for frame in &frames {
        total_bytes += frame.pixels.len();
        actual_times.push(frame.captured_us);
    }
    out.bytes = total_bytes;
    out.actual_times = actual_times;
    out.actual_fps = match (frames.first(), frames.last()) {
        (Some(first), Some(last)) if frames.len() >= 2 && last.captured_us > first.captured_us => {
            let span = (last.captured_us - first.captured_us) as f64;
            Some((frames.len() - 1) as f64 * 1_000_000.0 / span)
        }
        _ => None,
    };
    out.frames = frames;
    out.samples = samples;
    out
}

fn cell(target: u64, half: u64) -> (u64, u64) {
    (target.saturating_sub(half), target.saturating_add(half))
}

fn within_retention(at_us: u64, retention_us: u64, now_us: u64) -> bool {
    at_us.saturating_add(retention_us) >= now_us
}

/// Why an instant cannot be served, or `None` when it lies at or before the
/// sampling bound and inside the retention window.
fn classify(target: i128, bound_us: u64, now_us: u64, retention_us: u64) -> Option<MissingReason> {
    let now = i128::from(now_us);
    if target > i128::from(bound_us) {
        Some(MissingReason::NotYet)
    } else if target < 0 || target + i128::from(retention_us) < now {
        Some(MissingReason::OutOfRetention)
    } else {
        None
    }
}

fn clamp_i64(value: i128) -> i64 {
    value.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn usable_ratio(dpr: &f64) -> bool {
    dpr.is_finite() && *dpr > 0.0
}

/// Device-scale frames have one pixel per physical pixel. Below unity, match
/// the host's rounded physical extent: a half physical pixel can span multiple
/// CSS pixels. Otherwise keep the existing one-CSS-pixel rounding allowance.
fn scale_fits(scale: Scale, frame: &StoredFrame, ratio: Option<f64>) -> bool {
    let (width, height) = frame.geometry.dimensions();
    match (scale, ratio) {
        (Scale::Device, _) => frame.width == width && frame.height == height,
        (Scale::Css, Some(dpr)) => {
            let fits = |pixels: u32, physical: u32| {
                let scaled = f64::from(pixels) * dpr;
                if dpr < 1.0 {
                    scaled.round() == f64::from(physical)
                } else {
                    (scaled - f64::from(physical)).abs() <= dpr + 1e-6
                }
            };
            fits(frame.width, width) && fits(frame.height, height)
        }
        (Scale::Css, None) => false,
    }
}

/// Microsecond period of a frame rate, rounded to the nearest microsecond.
fn step_us(fps: f64) -> Option<u64> {
    if !fps.is_finite() || fps <= 0.0 {
        return None;
    }
    let step = (1_000_000.0 / fps).round();
    Some(if step >= 1.0 { step as u64 } else { 1 })
}

/// Theoretical instants of a window: `start + k * step` while at most `end`,
/// minus the oldest ones beyond `MAX_INSTANTS`.
struct Grid {
    start_us: i128,
    step_us: u64,
    first: usize,
    count: usize,
}

impl Grid {
    fn new(start_us: i128, end_us: i128, step_us: u64) -> Self {
        let span = u128::try_from(end_us - start_us).unwrap_or(0);
        let total = usize::try_from(span / u128::from(step_us) + 1).unwrap_or(usize::MAX);
        let first = total.saturating_sub(MAX_INSTANTS);
        Self {
            start_us,
            step_us,
            first,
            count: total - first,
        }
    }

    fn dropped(&self) -> bool {
        self.first > 0
    }

    /// The same instants shifted so that the last one is `end_us`.
    fn ending_at(start_us: i128, end_us: i128, step_us: u64) -> Self {
        let remainder = (end_us - start_us) % i128::from(step_us);
        Self::new(start_us + remainder, end_us, step_us)
    }

    fn offset_us(&self, index: usize) -> i128 {
        self.start_us + (self.first + index) as i128 * i128::from(self.step_us)
    }
}

fn grid(range_ms: [i64; 2], step_us: u64) -> Grid {
    Grid::new(i128::from(range_ms[0]) * 1000, i128::from(range_ms[1]) * 1000, step_us)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LatestJson {
    count: u32,
    max_age_ms: u64,
}

/// Flat JSON form of a window: exactly one of `latest`, `at_ms`, `range_ms`
/// (with `fps`) or `preroll_ms` (with `fps`).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowJson {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest: Option<LatestJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    range_ms: Option<[i64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preroll_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fps: Option<f64>,
}

impl From<Window> for WindowJson {
    fn from(window: Window) -> Self {
        let mut raw = Self {
            latest: None,
            at_ms: None,
            range_ms: None,
            fps: None,
            preroll_ms: None,
        };
        match window {
            Window::Latest { count, max_age_ms } => raw.latest = Some(LatestJson { count, max_age_ms }),
            Window::AtMs { at_ms } => raw.at_ms = Some(at_ms),
            Window::RangeMs { range_ms, fps } => {
                raw.range_ms = Some(range_ms);
                raw.fps = Some(fps);
            }
            Window::PrerollMs { preroll_ms, fps } => {
                raw.preroll_ms = Some(preroll_ms);
                raw.fps = Some(fps);
            }
        }
        raw
    }
}

impl TryFrom<WindowJson> for Window {
    type Error = String;

    fn try_from(raw: WindowJson) -> Result<Self, Self::Error> {
        let WindowJson { latest, at_ms, range_ms, fps, preroll_ms } = raw;
        match (latest, at_ms, range_ms, preroll_ms) {
            (Some(latest), None, None, None) if fps.is_none() => Ok(Self::Latest {
                count: latest.count,
                max_age_ms: latest.max_age_ms,
            }),
            (None, Some(at_ms), None, None) if fps.is_none() => Ok(Self::AtMs { at_ms }),
            (None, None, Some(range_ms), None) => Ok(Self::RangeMs {
                range_ms,
                fps: fps.ok_or("range_ms requires fps")?,
            }),
            (None, None, None, Some(preroll_ms)) => Ok(Self::PrerollMs {
                preroll_ms,
                fps: fps.ok_or("preroll_ms requires fps")?,
            }),
            _ => Err("window needs exactly one of latest, at_ms, range_ms with fps, or preroll_ms with fps".into()),
        }
    }
}

impl Serialize for Window {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        WindowJson::from(*self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Window {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        WindowJson::deserialize(deserializer)
            .and_then(|raw| Self::try_from(raw).map_err(de::Error::custom))
    }
}

/// `null` or `{"x", "y", "w", "h"}` in physical pixels, half-open like `Roi`.
mod roi_json {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser::Error as _};

    use crate::roi::Roi;

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Rect {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
    }

    pub fn serialize<S: Serializer>(roi: &Option<Roi>, serializer: S) -> Result<S::Ok, S::Error> {
        let rect = match roi {
            Some(roi) => {
                let (w, h) = roi.dimensions();
                let (x, y) = roi.desktop(0, 0).ok_or_else(|| S::Error::custom("roi has no origin"))?;
                Some(Rect { x, y, w, h })
            }
            None => None,
        };
        rect.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Roi>, D::Error> {
        Option::<Rect>::deserialize(deserializer)?
            .map(|rect| {
                Roi::new(rect.x, rect.y, rect.w, rect.h)
                    .ok_or_else(|| de::Error::custom("roi needs non-zero width and height"))
            })
            .transpose()
    }
}
