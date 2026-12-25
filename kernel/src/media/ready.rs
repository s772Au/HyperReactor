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
    collections::{BTreeMap, HashMap},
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

/// One block that is ready to be written into a request: a shared immutable
/// payload and what it was made from.
///
/// A block cannot be changed after it is built. Readers share it through
/// [`Arc`]; nothing is copied when a reader gets one.
#[derive(Debug)]
pub struct ReadyBlock {
    key: ReadyKey,
    kind: FrameKind,
    payload: Payload,
    readers: Vec<Handle>,
    captured_us: u64,
    deadline_us: u64,
    encoder_version: u32,
}

impl ReadyBlock {
    /// Builds a block. `readers` is the set of handles allowed to read it,
    /// without duplicates; `captured_us` is when the newest frame of the
    /// block was captured, `deadline_us` the anchor of its window and
    /// `encoder_version` the version of the encoder that produced the
    /// payload.
    pub fn new(
        key: ReadyKey,
        kind: FrameKind,
        payload: Payload,
        readers: impl IntoIterator<Item = Handle>,
        captured_us: u64,
        deadline_us: u64,
        encoder_version: u32,
    ) -> Result<Self, BlockError> {
        if payload.is_empty() {
            return Err(BlockError::EmptyPayload);
        }
        let mut allowed: Vec<Handle> = Vec::new();
        for reader in readers {
            if !allowed.contains(&reader) {
                allowed.push(reader);
            }
        }
        if allowed.is_empty() {
            return Err(BlockError::NoReaders);
        }
        Ok(Self {
            key,
            kind,
            payload,
            readers: allowed,
            captured_us,
            deadline_us,
            encoder_version,
        })
    }

    pub fn key(&self) -> &ReadyKey {
        &self.key
    }

    pub fn kind(&self) -> FrameKind {
        self.kind
    }

    pub fn payload(&self) -> &Payload {
        &self.payload
    }

    /// Handles allowed to read this block.
    pub fn readers(&self) -> &[Handle] {
        &self.readers
    }

    pub fn is_readable_by(&self, reader: Handle) -> bool {
        self.readers.contains(&reader)
    }

    /// When the newest frame of the block was captured, in the caller's
    /// monotonic microseconds.
    pub fn captured_us(&self) -> u64 {
        self.captured_us
    }

    /// Anchor of the window the block was prepared for.
    pub fn deadline_us(&self) -> u64 {
        self.deadline_us
    }

    /// Version of the encoder that produced the payload. Provenance metadata
    /// only: it is not part of `ReadyKey`, is not read by `ReadyStore::insert`,
    /// `get` or `is_stale`, and changing it does not invalidate stored blocks.
    /// The store lives in one Host process; a restarted binary starts empty.
    pub fn encoder_version(&self) -> u32 {
        self.encoder_version
    }

    /// Length of the payload in bytes.
    pub fn payload_len(&self) -> usize {
        self.payload.len()
    }

    /// Bytes this block costs beyond its payload: the block itself, its feed
    /// id and its list of readers. The store adds [`ReadyStore::ENTRY_OVERHEAD`]
    /// for what it spends on a block.
    pub fn footprint(&self) -> usize {
        self.payload.len() + size_of::<Self>() + self.key.feed_id.len() + self.readers.len() * size_of::<Handle>()
    }
}

/// Why a block was not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertError {
    /// The pool already holds a block under this key. The stored block stays:
    /// one key never maps to two payloads.
    DuplicateKey,
    /// The block alone is larger than the whole store. Nothing was evicted
    /// for it.
    OverCapacity { needed: usize, capacity: usize },
}

impl fmt::Display for InsertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateKey => f.write_str("the key is already in the store"),
            Self::OverCapacity { needed, capacity } => {
                write!(f, "the block needs {needed} bytes, the store holds {capacity}")
            }
        }
    }
}

impl std::error::Error for InsertError {}

/// Why blocks are dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalidation {
    /// The configuration of `trigger` is now at `version`: its blocks of
    /// other versions are dropped. Other Triggers keep theirs.
    Version { trigger: Handle, version: u64 },
    /// The scene is now at generation `scene`: blocks of other generations
    /// are dropped.
    Scene { scene: u64 },
    /// The feed `feed_id` of `trigger` now captures `geometry`: blocks of
    /// that feed with other geometries are dropped. The other feeds of the
    /// Trigger and the other Triggers keep theirs.
    Roi {
        trigger: Handle,
        feed_id: Arc<str>,
        geometry: Geometry,
    },
    /// The feed `feed_id` of `trigger` now asks for `formats` at `quality`:
    /// blocks of that feed with other formats or qualities are dropped. The
    /// other feeds of the Trigger and the other Triggers keep theirs.
    Format {
        trigger: Handle,
        feed_id: Arc<str>,
        formats: Vec<Format>,
        quality: u8,
    },
    /// The feed `feed_id` of `trigger` is gone (for example an ephemeral view
    /// was replaced or expired): its blocks are dropped, other feeds and
    /// Triggers keep theirs.
    Feed { trigger: Handle, feed_id: Arc<str> },
    /// `reader` may no longer view: every block that lists it is dropped.
    Revoked { reader: Handle },
    /// Blocks whose deadline is before `now_us` are dropped.
    Expired { now_us: u64 },
    /// Every block is dropped.
    All,
}

/// What the store holds and what it has done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Blocks in both pools.
    pub blocks: usize,
    /// Blocks in the shared pool.
    pub planned_blocks: usize,
    /// Blocks in the private pool of latest frames.
    pub latest_blocks: usize,
    /// Bytes the store accounts for: payloads, blocks and per-block overhead.
    pub bytes: usize,
    /// Payload bytes alone.
    pub payload_bytes: usize,
    /// Upper bound of `bytes`.
    pub capacity_bytes: usize,
    /// Lookups that found a block.
    pub hits: u64,
    /// Lookups that found none, denied ones included.
    pub misses: u64,
    /// Lookups that found a block the reader may not read.
    pub denied: u64,
    /// Blocks evicted to make room.
    pub evictions: u64,
    /// Blocks refused by `insert`.
    pub rejected: u64,
    /// Blocks dropped by `invalidate`.
    pub invalidated: u64,
}

#[derive(Debug)]
struct Slot {
    block: Arc<ReadyBlock>,
    /// When the block was last read; its place in the eviction order.
    tick: u64,
}

/// A bounded store of ready blocks under their full isolation key.
///
/// The store is a plain value: the owner decides how it is shared between
/// threads. Blocks are handed out as [`Arc`], so a reader that holds one
/// keeps it readable and unchanged even after the store has evicted it.
#[derive(Debug)]
pub struct ReadyStore {
    capacity_bytes: usize,
    planned: HashMap<ReadyKey, Slot>,
    latest: HashMap<ReadyKey, Slot>,
    /// Last read of every block, oldest first: the eviction order.
    order: BTreeMap<u64, (FrameKind, ReadyKey)>,
    tick: u64,
    bytes: usize,
    payload_bytes: usize,
    hits: u64,
    misses: u64,
    denied: u64,
    evictions: u64,
    rejected: u64,
    invalidated: u64,
}

impl ReadyStore {
    /// Bytes the store itself spends per block beyond [`ReadyBlock::footprint`]:
    /// the key and the slot of its map entry, one entry of the eviction
    /// index and the headers of the two `Arc`s. What is not counted: free
    /// slots of the hash tables, the nodes of the eviction index, spare
    /// capacity of the reader list and the header of the feed id's `Arc`.
    pub const ENTRY_OVERHEAD: usize = size_of::<ReadyKey>()
        + size_of::<Slot>()
        + size_of::<(FrameKind, ReadyKey)>()
        + size_of::<u64>()
        + 2 * size_of::<usize>();

    /// A store that accounts for at most `capacity_bytes`.
    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            capacity_bytes,
            planned: HashMap::new(),
            latest: HashMap::new(),
            order: BTreeMap::new(),
            tick: 0,
            bytes: 0,
            payload_bytes: 0,
            hits: 0,
            misses: 0,
            denied: 0,
            evictions: 0,
            rejected: 0,
            invalidated: 0,
        }
    }

    /// Whether the shared pool holds a block under `key`. A caller that is
    /// about to encode asks this first and skips the encoder when it is true.
    /// Latest blocks are not in this pool; see [`ReadyStore::contains_latest`].
    pub fn contains(&mut self, key: &ReadyKey) -> bool {
        let found = self.planned.contains_key(key);
        self.count(found);
        found
    }

    /// Whether the private pool holds a block under `key`.
    pub fn contains_latest(&mut self, key: &ReadyKey) -> bool {
        let found = self.latest.contains_key(key);
        self.count(found);
        found
    }

    /// The block of the shared pool under `key`, for `reader`. `None` when
    /// the pool has no block under the key, and `None` when it has one that
    /// `reader` may not read.
    ///
    /// A hit returns the shared block itself: nothing is copied. It also
    /// makes the block the most recently used one.
    pub fn get(&mut self, key: &ReadyKey, reader: Handle) -> Option<Arc<ReadyBlock>> {
        self.lookup(FrameKind::Planned, key, reader)
    }

    /// The block of the private pool under `key`. Only the Trigger of the
    /// key reads it, and only while it is on the block's list of readers.
    pub fn get_latest(&mut self, key: &ReadyKey, reader: Handle) -> Option<Arc<ReadyBlock>> {
        self.lookup(FrameKind::Latest, key, reader)
    }

    /// Stores a block in the pool its kind names.
    ///
    /// When the block does not fit, the least recently read blocks are
    /// evicted, oldest first, until it does. A block that is larger than the
    /// whole store is refused with [`InsertError::OverCapacity`] and nothing
    /// is evicted for it; a key that is already in the pool is refused with
    /// [`InsertError::DuplicateKey`]. A refused block is never dropped in
    /// silence: the caller gets the reason and keeps the block.
    pub fn insert(&mut self, block: ReadyBlock) -> Result<(), InsertError> {
        let kind = block.kind();
        if self.pool(kind).contains_key(block.key()) {
            self.rejected += 1;
            return Err(InsertError::DuplicateKey);
        }
        let needed = block.footprint() + Self::ENTRY_OVERHEAD;
        if needed > self.capacity_bytes {
            self.rejected += 1;
            return Err(InsertError::OverCapacity {
                needed,
                capacity: self.capacity_bytes,
            });
        }
        while self.bytes + needed > self.capacity_bytes {
            if !self.evict_oldest() {
                break;
            }
        }
        let key = block.key().clone();
        self.tick += 1;
        let tick = self.tick;
        self.bytes += needed;
        self.payload_bytes += block.payload_len();
        self.order.insert(tick, (kind, key.clone()));
        self.pool_mut(kind).insert(
            key,
            Slot {
                block: Arc::new(block),
                tick,
            },
        );
        Ok(())
    }

    /// Drops the blocks `reason` makes stale and returns how many were
    /// dropped. Both pools are subject to every reason.
    pub fn invalidate(&mut self, reason: Invalidation) -> usize {
        let mut dropped = 0;
        for kind in [FrameKind::Planned, FrameKind::Latest] {
            let doomed: Vec<ReadyKey> = self
                .pool(kind)
                .iter()
                .filter(|(_, slot)| Self::is_stale(slot, &reason))
                .map(|(key, _)| key.clone())
                .collect();
            for key in doomed {
                if self.remove(kind, &key) {
                    dropped += 1;
                }
            }
        }
        self.invalidated += dropped as u64;
        dropped
    }

    pub fn stats(&self) -> Stats {
        Stats {
            blocks: self.planned.len() + self.latest.len(),
            planned_blocks: self.planned.len(),
            latest_blocks: self.latest.len(),
            bytes: self.bytes,
            payload_bytes: self.payload_bytes,
            capacity_bytes: self.capacity_bytes,
            hits: self.hits,
            misses: self.misses,
            denied: self.denied,
            evictions: self.evictions,
            rejected: self.rejected,
            invalidated: self.invalidated,
        }
    }

    fn is_stale(slot: &Slot, reason: &Invalidation) -> bool {
        let key = slot.block.key();
        match reason {
            Invalidation::All => true,
            Invalidation::Version { trigger, version } => key.trigger == *trigger && key.version != *version,
            Invalidation::Scene { scene } => key.scene != *scene,
            Invalidation::Roi {
                trigger,
                feed_id,
                geometry,
            } => key.trigger == *trigger && key.feed_id == *feed_id && key.geometry != *geometry,
            Invalidation::Format {
                trigger,
                feed_id,
                formats,
                quality,
            } => {
                key.trigger == *trigger
                    && key.feed_id == *feed_id
                    && (key.quality != *quality || !formats.contains(&key.format))
            }
            Invalidation::Revoked { reader } => slot.block.is_readable_by(*reader),
            Invalidation::Feed { trigger, feed_id } => {
                key.trigger == *trigger && key.feed_id == *feed_id
            }
            Invalidation::Expired { now_us } => slot.block.deadline_us() < *now_us,
        }
    }

    fn lookup(&mut self, kind: FrameKind, key: &ReadyKey, reader: Handle) -> Option<Arc<ReadyBlock>> {
        let Some(slot) = self.pool(kind).get(key) else {
            self.misses += 1;
            return None;
        };
        // A latest block never leaves its own Trigger, whoever its readers are.
        let readable = slot.block.is_readable_by(reader) && (kind == FrameKind::Planned || reader == key.trigger);
        if !readable {
            self.denied += 1;
            self.misses += 1;
            return None;
        }
        let previous = slot.tick;
        let block = Arc::clone(&slot.block);
        self.tick += 1;
        let tick = self.tick;
        self.order.remove(&previous);
        self.order.insert(tick, (kind, key.clone()));
        if let Some(slot) = self.pool_mut(kind).get_mut(key) {
            slot.tick = tick;
        }
        self.hits += 1;
        Some(block)
    }

    fn count(&mut self, found: bool) -> bool {
        if found {
            self.hits += 1;
        } else {
            self.misses += 1;
        }
        found
    }

    fn pool(&self, kind: FrameKind) -> &HashMap<ReadyKey, Slot> {
        match kind {
            FrameKind::Planned => &self.planned,
            FrameKind::Latest => &self.latest,
        }
    }

    fn pool_mut(&mut self, kind: FrameKind) -> &mut HashMap<ReadyKey, Slot> {
        match kind {
            FrameKind::Planned => &mut self.planned,
            FrameKind::Latest => &mut self.latest,
        }
    }

    /// Removes the block that was read longest ago. `false` when the store
    /// is empty.
    fn evict_oldest(&mut self) -> bool {
        let Some((&tick, _)) = self.order.iter().next() else {
            return false;
        };
        let (kind, key) = self.order.remove(&tick).expect("the oldest entry was just read");
        if let Some(slot) = self.pool_mut(kind).remove(&key) {
            self.forget(&slot.block);
            self.evictions += 1;
        }
        true
    }

    fn remove(&mut self, kind: FrameKind, key: &ReadyKey) -> bool {
        let Some(slot) = self.pool_mut(kind).remove(key) else {
            return false;
        };
        self.order.remove(&slot.tick);
        self.forget(&slot.block);
        true
    }

    fn forget(&mut self, block: &ReadyBlock) {
        self.bytes -= block.footprint() + Self::ENTRY_OVERHEAD;
        self.payload_bytes -= block.payload_len();
    }
}
