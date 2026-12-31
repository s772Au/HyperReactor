//! Ready blocks: immutable, shared payloads a request can write as they are.
//!
//! Owned by task T-READY (P1-F). See `docs/READY-BLOCKS.md`.
//!
//! A ready block is what pre-roll produces once the pixels of one feed are
//! encoded: JPEG bytes, or a field that is already encoded for the request
//! (a `data:` URL). The block wraps that payload so that every reader shares
//! one copy, and carries what the payload was made from. The store keeps
//! blocks under their full isolation key, bounds its memory, forgets blocks
//! on demand, and answers whether a key is already there so that the caller
//! can skip encoding.
//!
//! What this module never does: encode, capture, sample, touch a device, read
//! a clock, or decide who may view. Time, geometry and the list of readers
//! come from the caller; the store only checks that a reader is on the list
//! of the block it is asked for.
//!
//! Two rules keep a block trustworthy:
//!
//! - **The key is the whole identity.** Two requests share a block only when
//!   Trigger, configuration version, feed id, frame generation, geometry,
//!   format, quality and scene generation are all equal. A larger region is
//!   never handed to a reader of a smaller one: the store does exact
//!   comparisons, not containment.
//! - **A latest block is private.** Planned blocks live in the shared pool;
//!   the block of a `latest` window lives in a pool of its own and is only
//!   ever handed to the Trigger of its key.
use std::{
    fmt,
    hash::{Hash, Hasher},
    sync::Arc,
};

use crate::{
    Handle,
    media::timeline::{Format, Scale},
    roi::Roi,
};
use crate::media::frame::{InteractionEvent, InteractionKind};

/// Physical-pixel region an image covers: left and top included, right and
/// bottom excluded, like [`Roi`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Region {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl Region {
    /// `None` for an empty region or one whose far edge leaves the
    /// coordinate space.
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        x.checked_add_unsigned(width - 1)?;
        y.checked_add_unsigned(height - 1)?;
        Some(Self { x, y, width, height })
    }

    pub const fn x(self) -> i32 {
        self.x
    }

    pub const fn y(self) -> i32 {
        self.y
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    /// The [`Roi`] of this region.
    pub fn to_roi(self) -> Option<Roi> {
        Roi::new(self.x, self.y, self.width, self.height)
    }
}

impl From<Roi> for Region {
    fn from(roi: Roi) -> Self {
        // A `Roi` is never empty, so its first pixel always exists.
        let (x, y) = roi.desktop(0, 0).expect("a Roi is never empty");
        let (width, height) = roi.dimensions();
        Self { x, y, width, height }
    }
}

/// Device pixel ratio of a capture. Only a finite value greater than zero
/// can be built. Two ratios are equal when their bits are, so a key never
/// merges two captures because of rounding.
#[derive(Debug, Clone, Copy)]
pub struct Dpr(f64);

impl Dpr {
    pub fn new(value: f64) -> Option<Self> {
        (value.is_finite() && value > 0.0).then_some(Self(value))
    }

    pub const fn get(self) -> f64 {
        self.0
    }
}

impl PartialEq for Dpr {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for Dpr {}

impl Hash for Dpr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.to_bits().hash(state);
    }
}

/// The pixels a block shows, as the capture device reported them. Every
/// field takes part in the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Geometry {
    region: Region,
    origin_dev: (i32, i32),
    scale: Scale,
    dpr: Dpr,
    size: (u32, u32),
}

impl Geometry {
    /// `region` is the physical-pixel area the image covers, `origin_dev` the
    /// device pixel it starts at, `scale` the scale it was captured at, `dpr`
    /// the device pixel ratio of the viewport at capture time and `size` the
    /// size of the image in image pixels. The store compares these values; it
    /// does not derive one from another.
    pub fn new(region: Region, origin_dev: (i32, i32), scale: Scale, dpr: Dpr, size: (u32, u32)) -> Self {
        Self {
            region,
            origin_dev,
            scale,
            dpr,
            size,
        }
    }

    pub const fn region(&self) -> Region {
        self.region
    }

    pub const fn origin_dev(&self) -> (i32, i32) {
        self.origin_dev
    }

    pub const fn scale(&self) -> Scale {
        self.scale
    }

    pub const fn dpr(&self) -> Dpr {
        self.dpr
    }

    pub const fn size(&self) -> (u32, u32) {
        self.size
    }
}

/// The full isolation key of a ready block. Two blocks are the same block
/// only when all nine fields are equal.
///
/// Build the key in one place. The producer that stores a block and the
/// reader that looks it up have to derive every field from the same values;
/// a struct literal written twice is how the two drift apart and the hit
/// rate falls to zero. `docs/READY-BLOCKS.md` section 7 shows the one
/// constructor the host uses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReadyKey {
    /// Trigger the block was prepared for.
    pub trigger: Handle,
    /// Configuration version of that Trigger the feed was read from.
    pub version: u64,
    /// `capture.feeds[i].id` of the feed.
    pub feed_id: Arc<str>,
    /// Generation of the frame set the block was encoded from; see
    /// [`frame_generation`].
    pub frame_generation: u64,
    /// Pixels the block shows.
    pub geometry: Geometry,
    /// Encoding of `capture.feeds[i].formats` the image was produced with.
    pub format: Format,
    /// The quality the image was encoded with: the value actually passed to
    /// the encoder. The host takes it from the declared `capture.feeds[i].quality`
    /// in the planned snapshot (a view feed's synthetic spec uses the host
    /// device capture quality), never from the device's global request quality.
    pub quality: u8,
    /// Scene generation the frames belong to.
    pub scene: u64,
    /// Fingerprint of the interaction events baked into a `glyph` image;
    /// `0` for every other format and for a glyph without events. Two glyph
    /// images of the same frames and geometry but different markers must not
    /// share one ready payload.
    pub interaction: u64,
}

/// Generation of the frame set a block was encoded from, from timeline frame
/// ids, oldest first.
///
/// A single frame is its own id. Several frames are mixed into one 64-bit
/// value (FNV-1a over the count and the ids), so two blocks of a multi-frame
/// encoding share only when they were made from exactly the same frames in
/// the same order.
pub fn frame_generation(ids: &[u64]) -> u64 {
    let [id] = ids else {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |value: u64| {
            for byte in value.to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        mix(ids.len() as u64);
        for id in ids {
            mix(*id);
        }
        return hash;
    };
    *id
}

/// Generation of the interaction overlay of a `glyph` image. Every field the
/// glyph encoder reads takes part: kind, instant, coordinates, text and the
/// optional voice end. A ready block of another overlay is another block.
/// The empty visible event set has generation 0, the same sentinel a block
/// without a glyph format uses; the format in the key still separates them.
pub fn interaction_generation(events: &[InteractionEvent]) -> u64 {
    if events.is_empty() {
        return 0;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |value: u64| {
        for byte in value.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(events.len() as u64);
    for event in events {
        let kind = match event.kind {
            InteractionKind::Move => 1,
            InteractionKind::Click => 2,
            InteractionKind::DoubleClick => 3,
            InteractionKind::Hover => 4,
            InteractionKind::Key => 5,
            InteractionKind::Text => 6,
            InteractionKind::Voice => 7,
        };
        mix(kind);
        mix(event.at_us);
        mix(u64::from(event.x as u32));
        mix(u64::from(event.y as u32));
        match &event.text {
            Some(text) => {
                mix(u64::MAX);
                mix(text.len() as u64);
                for byte in text.bytes() {
                    mix(u64::from(byte));
                }
            }
            None => mix(0),
        }
        match event.until_us {
            Some(until) => {
                mix(u64::MAX);
                mix(until);
            }
            None => mix(0),
        }
    }
    hash
}

/// Which pool a block belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameKind {
    /// A block of a historical window (`at_ms`, `range_ms`, `preroll_ms`),
    /// anchored at a deadline. It lives in the shared pool.
    Planned,
    /// A block of the newest frame of a `latest` window. It lives in a pool
    /// of its own and is only read by the Trigger of its key.
    Latest,
}

/// The immutable payload of a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    /// JPEG bytes.
    Jpeg(Arc<[u8]>),
    /// A field that goes into the request as it is, for example a
    /// `data:image/jpeg;base64,...` URL.
    Field(Arc<str>),
}

impl Payload {
    /// Length of the payload in bytes.
    pub fn len(&self) -> usize {
        match self {
            Self::Jpeg(bytes) => bytes.len(),
            Self::Field(text) => text.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The JPEG bytes, for a block that carries them.
    pub fn jpeg(&self) -> Option<&[u8]> {
        match self {
            Self::Jpeg(bytes) => Some(bytes),
            Self::Field(_) => None,
        }
    }

    /// The pre-encoded field, for a block that carries one.
    pub fn field(&self) -> Option<&str> {
        match self {
            Self::Jpeg(_) => None,
            Self::Field(text) => Some(text),
        }
    }

    /// The shared JPEG buffer itself, to hand it on without copying.
    pub fn jpeg_arc(&self) -> Option<&Arc<[u8]>> {
        match self {
            Self::Jpeg(bytes) => Some(bytes),
            Self::Field(_) => None,
        }
    }

    /// The shared field itself, to hand it on without copying.
    pub fn field_arc(&self) -> Option<&Arc<str>> {
        match self {
            Self::Jpeg(_) => None,
            Self::Field(text) => Some(text),
        }
    }
}

/// Why a block cannot be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockError {
    /// The payload has no byte. An empty payload would cost bookkeeping for
    /// nothing.
    EmptyPayload,
    /// No reader is allowed to read the block.
    NoReaders,
}

impl fmt::Display for BlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EmptyPayload => "a ready block needs a payload",
            Self::NoReaders => "a ready block needs at least one reader",
        })
    }
}

impl std::error::Error for BlockError {}

mod store;

pub use store::{InsertError, Invalidation, ReadyBlock, ReadyStore, Stats};
