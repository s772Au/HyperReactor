//! Read-only record of the image blocks a request was handed.
//!
//! The observer is a test and diagnosis tool. It never samples, encodes,
//! authorizes or delivers anything: the caller passes finished blocks, the
//! observer copies what they say and answers questions about the copies.
//! Nothing here reads the timeline or the kernel, and recording a block never
//! changes one that was recorded before.
//!
//! One [`Request`] is one Trigger's request. Its [`Block`]s are the feeds of
//! that request, one block per feed: where the pixels come from, when they
//! were captured, which window asked for them, how they were encoded, and
//! what was missing or cut. Queries answer by source, by time and by
//! geometry, so a test can prove that every block belongs to the Trigger that
//! asked for it and covers only the region that Trigger may see.
use crate::{
    Handle,
    media::{
        encode::Encoding,
        frame::EncodedImage,
        timeline::{Detail, FeedSpec, Missing, Scale, Selection, WindowKind},
    },
    roi::Roi,
};

/// Who a block came from. Two Triggers may use the same `feed_id` for
/// different regions, so the id alone never identifies a block.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Source {
    /// Trigger the request was built for.
    pub trigger: Handle,
    /// Configuration version of that Trigger the feed was read from.
    pub version: u64,
    /// `capture.feeds[i].id` of the feed.
    pub feed_id: String,
}

/// Geometry of the frames of a block, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    /// Physical-pixel region every frame of the block covers. It is the
    /// region of the stored frames themselves, not the region a caller claims.
    pub roi: Roi,
    /// Scale the feed asked for.
    pub scale: Scale,
    /// Device pixel ratio the scale was resolved against, when the caller knew one.
    pub dpr: Option<f64>,
    /// Pixel size of the frames, which differs from the region for `css` scale.
    pub pixels: (u32, u32),
}

/// When the frames of a block were captured and which window asked for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Time {
    pub window: WindowKind,
    /// Anchor of the request: its due time for a historical window.
    pub anchor_us: u64,
    /// Upper bound of the sampling: the anchor for a historical window,
    /// `now_us` for `latest`. No frame of the block was captured after it.
    pub bound_us: u64,
    /// `now` the sampling was made at.
    pub now_us: u64,
    /// Timeline frame ids, oldest first.
    pub frame_ids: Vec<u64>,
    /// Capture instants of those frames, oldest first.
    pub frame_us: Vec<u64>,
}

/// One encoded image of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Image {
    /// Encoding that produced the image.
    pub format: Encoding,
    /// `capture.feeds[i].quality` the block was encoded with.
    pub quality: u8,
    /// `capture.feeds[i].detail` the block was encoded with.
    pub detail: Detail,
    /// Pixel size of the image handed to the request.
    pub width: u32,
    pub height: u32,
    /// Bytes of that image.
    pub bytes: usize,
}

/// One feed's contribution to a request.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub source: Source,
    /// Geometry of the frames, `None` when the block carries no frame.
    pub geometry: Option<Geometry>,
    pub time: Time,
    /// Scene every frame of the block belongs to.
    pub scene: Option<u64>,
    /// Positions without a frame, in position order.
    pub missing: Vec<Missing>,
    /// The budget or the instant cap cut the window.
    pub truncated: bool,
    /// Images handed to the request, one per encoding that was produced.
    pub images: Vec<Image>,
}

impl Block {
    /// Copies what one finished selection says about a block. `dpr` is the
    /// ratio `scale` was resolved against, when the caller knows it. The
    /// images encoded from the selection are added with [`Block::add_image`].
    ///
    /// The copy is owned. Nothing here keeps borrowing the timeline, so a
    /// frame that arrives later cannot change a block that was recorded.
    pub fn from_selection(source: Source, feed: &FeedSpec, selection: &Selection<'_>, dpr: Option<f64>) -> Self {
        // A selection only holds frames of one geometry and one scale.
        let geometry = selection.frames.first().map(|frame| Geometry {
            roi: frame.geometry,
            scale: feed.scale,
            dpr,
            pixels: (frame.width, frame.height),
        });
        Self {
            source,
            geometry,
            time: Time {
                window: selection.window,
                anchor_us: selection.anchor_us,
                bound_us: selection.bound_us,
                now_us: selection.now_us,
                frame_ids: selection.frames.iter().map(|frame| frame.id).collect(),
                frame_us: selection.actual_times.clone(),
            },
            scene: selection.scene,
            missing: selection.missing.clone(),
            truncated: selection.truncated,
            images: Vec::new(),
        }
    }

    /// Records one image encoded from the block's frames. The pixels are not
    /// kept; only what identifies the image is.
    pub fn add_image(&mut self, feed: &FeedSpec, format: Encoding, image: &EncodedImage) {
        self.images.push(Image {
            format,
            quality: feed.quality,
            detail: feed.detail,
            width: image.width,
            height: image.height,
            bytes: image.pixels.len(),
        });
    }

    /// Number of frames the block carries.
    pub fn frame_count(&self) -> usize {
        self.time.frame_ids.len()
    }

    /// Whether the block carries a frame captured in `[from_us, to_us]`.
    pub fn has_frame_in(&self, from_us: u64, to_us: u64) -> bool {
        self.time.frame_us.iter().any(|&at| (from_us..=to_us).contains(&at))
    }
}

/// One Trigger's request, as it was handed over.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// Order in which the observer was given the requests, starting at 1.
    pub sequence: u64,
    pub trigger: Handle,
    pub version: u64,
    /// When the request was handed over.
    pub at_us: u64,
    pub blocks: Vec<Block>,
}

/// The requests an observer was given, in order, and what they carried.
#[derive(Debug, Default)]
pub struct RequestObserver {
    requests: Vec<Request>,
}

impl RequestObserver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one finished request and returns its sequence number.
    pub fn record(&mut self, trigger: Handle, version: u64, at_us: u64, blocks: Vec<Block>) -> u64 {
        let sequence = self.requests.len() as u64 + 1;
        self.requests.push(Request {
            sequence,
            trigger,
            version,
            at_us,
            blocks,
        });
        sequence
    }

    pub fn requests(&self) -> &[Request] {
        &self.requests
    }

    /// Requests of one Trigger, in order.
    pub fn requests_of(&self, trigger: Handle) -> Vec<&Request> {
        self.requests.iter().filter(|request| request.trigger == trigger).collect()
    }

    /// Every block of every request, in the order they were recorded.
    pub fn blocks(&self) -> Vec<&Block> {
        self.requests.iter().flat_map(|request| request.blocks.iter()).collect()
    }

    pub fn len(&self) -> usize {
        self.requests.len()
    }

    pub fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    // ------------------------------------------------------------ by source

    /// Blocks of one Trigger.
    pub fn by_trigger(&self, trigger: Handle) -> Vec<&Block> {
        self.blocks().into_iter().filter(|block| block.source.trigger == trigger).collect()
    }

    /// Blocks of one exact source: Trigger, configuration version and feed id.
    pub fn by_source(&self, source: &Source) -> Vec<&Block> {
        self.blocks().into_iter().filter(|block| block.source == *source).collect()
    }

    /// Blocks of one feed id, whoever asked for them.
    pub fn by_feed(&self, feed_id: &str) -> Vec<&Block> {
        self.blocks().into_iter().filter(|block| block.source.feed_id == feed_id).collect()
    }

    /// Blocks whose source is not the Trigger and version of the request they
    /// were recorded in: a block that was handed to the wrong request.
    pub fn mismatched(&self) -> Vec<&Block> {
        self.requests
            .iter()
            .flat_map(|request| {
                request.blocks.iter().filter(|block| {
                    block.source.trigger != request.trigger || block.source.version != request.version
                })
            })
            .collect()
    }

    // -------------------------------------------------------------- by time

    /// Blocks of requests anchored at exactly `anchor_us`.
    pub fn anchored_at(&self, anchor_us: u64) -> Vec<&Block> {
        self.blocks().into_iter().filter(|block| block.time.anchor_us == anchor_us).collect()
    }

    /// Blocks that carry a frame captured in `[from_us, to_us]`.
    pub fn with_frame_in(&self, from_us: u64, to_us: u64) -> Vec<&Block> {
        self.blocks().into_iter().filter(|block| block.has_frame_in(from_us, to_us)).collect()
    }

    // ----------------------------------------------------------- by geometry

    /// Blocks whose frames cover exactly `roi`.
    pub fn by_roi(&self, roi: Roi) -> Vec<&Block> {
        self.blocks()
            .into_iter()
            .filter(|block| block.geometry.is_some_and(|geometry| geometry.roi == roi))
            .collect()
    }

    /// Blocks whose frames lie entirely inside `roi`.
    pub fn within(&self, roi: Roi) -> Vec<&Block> {
        self.blocks()
            .into_iter()
            .filter(|block| block.geometry.is_some_and(|geometry| roi.contains(geometry.roi)))
            .collect()
    }

    /// Blocks whose frames are not contained in `roi`: pixels outside the
    /// region a reader is entitled to.
    pub fn outside(&self, roi: Roi) -> Vec<&Block> {
        self.blocks()
            .into_iter()
            .filter(|block| block.geometry.is_some_and(|geometry| !roi.contains(geometry.roi)))
            .collect()
    }

    /// Blocks of one Trigger whose frames are not contained in `authorized`:
    /// what that Trigger was shown beyond its own region.
    pub fn exposed_outside(&self, trigger: Handle, authorized: Roi) -> Vec<&Block> {
        self.by_trigger(trigger)
            .into_iter()
            .filter(|block| block.geometry.is_some_and(|geometry| !authorized.contains(geometry.roi)))
            .collect()
    }
}
