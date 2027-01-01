//! Versioned request segments, an incremental context budget and a bounded
//! assembly queue.
//!
//! A model round repeats the same immutable content every time it fires: the
//! system prefix, the tool catalog and the committed history. Assembling a
//! request the direct way clones that content once per round — the image URLs,
//! the tool definitions and the input array — and walks the whole history again
//! to estimate the context window. The cost is small for a short text round and
//! grows with the history and with the number of pre-rolled images.
//!
//! This module keeps the immutable content out of the per-round path:
//!
//! * [`Segment`] — one immutable piece of a request, serialized once into an
//!   [`Arc<str>`] together with its byte length and its token estimate.
//! * [`AssemblyCache`] — segments by (kind, version, readable scope). The same
//!   key returns the same `Arc`: nothing is serialized again and no content is
//!   copied. A new version replaces exactly one entry. A host that sends to
//!   more than one model keeps one cache per model: a change of model limits
//!   re-derives every estimate in the cache, so two models sharing one cache
//!   would pay that on every switch.
//! * [`assemble`] — writes the segments into one contiguous buffer with
//!   `extend_from_slice` and serializes only the suffix, the part that
//!   actually changed. The budget is the sum of the cached estimates.
//! * [`recompute_full`] — the control: the same request estimated from scratch
//!   with [`budget::estimate`].
//! * [`naive`] — the reference implementation that clones and serializes every
//!   segment each round. Tests compare against it byte for byte and the
//!   benchmark times it.
//! * [`AssemblyQueue`] — a bounded queue that keeps large inputs off the host
//!   thread: the host submits a job and collects the result.
//!
//! A segment that holds no value — an empty checkpoint delta, which is the
//! shape of the root prefix of a fresh instance — contributes nothing to the
//! body, so an empty segment can never leave a stray comma behind. A request
//! that has no item and no suffix block left is refused with
//! [`AssemblyError::Empty`].
//!
//! Nothing here captures, encodes, waits, sends or mutates a checkpoint. The
//! module is a pure function of the segments and the suffix it is given.
//!
//! Layout:
//!
//! * [`Readable`], [`SegmentKind`], [`SegmentKey`] — identity and scope.
//! * [`Estimate`], [`Segment`] — one cached piece.
//! * [`AssemblyCache`], [`CacheStats`] — the version table.
//! * [`SuffixBlock`], [`OwnedBlock`] — the per-round delta.
//! * [`Parts`], [`DegradeRules`], [`Degradation`] — one assembly request.
//! * [`BudgetSummary`], [`SegmentSummary`] — the incremental report.
//! * [`AssembledRequest`], [`AssemblyError`], [`Excluded`] — one result.
//! * [`assemble`], [`recompute_full`] — the two ways to budget a request.
//! * [`AssemblyExecutor`], [`QueueConfig`], [`AssemblyJob`], [`AssemblyQueue`],
//!   [`Ticket`], [`QueueError`], [`QueueStats`] — the queue.
//!
//! Owned by task T-ASSEMBLY (P1-G). See `docs/REQUEST-ASSEMBLY.md`.

use crate::budget::{
    self, BudgetReport, Detail, ImageShape, Item, ModelLimits, Part as BudgetPart, RequestShape,
    Role, SectionKind, Segment as BudgetSegment, ToolShape,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

/// Number of distinct reader ids [`Readable`] can express.
pub const MAX_READERS: u32 = 64;

/// The set of readers a segment may be read by, as a bit mask over reader ids
/// `0..64`.
///
/// The host maps its own principals — instance handles, rings, sources — onto
/// these ids. A scope is never widened to make a cache hit: a segment built for
/// one scope is a different entry than the same content built for another, so a
/// reader never receives bytes its scope does not allow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Readable(u64);

impl Readable {
    /// No reader may read the segment.
    pub const NONE: Self = Self(0);
    /// Every reader may read the segment.
    pub const ALL: Self = Self(u64::MAX);

    /// The empty scope.
    pub fn none() -> Self {
        Self::NONE
    }

    /// The scope every reader is in.
    pub fn all() -> Self {
        Self::ALL
    }

    /// The scope of exactly one reader. A reader id of 64 or more is out of
    /// range and yields the empty scope, which denies.
    pub fn of(reader: u32) -> Self {
        Self::NONE.with(reader)
    }

    /// This scope plus one reader.
    pub fn with(self, reader: u32) -> Self {
        if reader < MAX_READERS {
            Self(self.0 | (1u64 << reader))
        } else {
            self
        }
    }

    /// The union of two scopes.
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether `reader` may read a segment of this scope.
    pub fn allows(self, reader: u32) -> bool {
        reader < MAX_READERS && self.0 & (1u64 << reader) != 0
    }

    /// Whether no reader is in this scope.
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// How many readers are in this scope.
    pub fn readers(self) -> u32 {
        self.0.count_ones()
    }

    /// The mask itself, for a host that stores scopes.
    pub fn bits(self) -> u64 {
        self.0
    }
}

/// What kind of immutable content a segment holds.
///
/// The kind decides how the values are serialized and estimated, and where the
/// fragment lands in the request body: [`System`](Self::System) and
/// [`History`](Self::History) become input items, [`Tools`](Self::Tools)
/// becomes the tool catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SegmentKind {
    /// The system prefix of an instance: instructions that never change.
    System,
    /// One checkpoint delta of the committed history, or a whole prefix.
    History,
    /// The tool catalog of the request.
    Tools,
}

impl SegmentKind {
    /// Whether a segment of this kind becomes an input item.
    pub fn is_item(self) -> bool {
        !matches!(self, Self::Tools)
    }
}

/// The identity of a cached segment: what it is, which version of it, and who
/// may read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SegmentKey {
    pub kind: SegmentKind,
    /// The version the caller assigns. The same version must always mean the
    /// same content; the cache never checks the content behind a version.
    pub version: u64,
    pub readers: Readable,
}

/// The token cost of one segment, as the budget module counts it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Estimate {
    /// Tokens of the text parts.
    pub text_tokens: u64,
    /// Tokens of the image parts.
    pub image_tokens: u64,
    /// Envelope tokens: per item and per content part for items, per tool for
    /// the catalog.
    pub envelope_tokens: u64,
    /// Text, images and envelope together.
    pub tokens: u64,
    /// Items, or tool definitions, the segment holds.
    pub units: usize,
    /// Bytes of the serialized fragment.
    pub bytes: usize,
}

/// One immutable piece of a request, serialized once.
///
/// A segment is never edited: a new version is a new segment. Cloning the
/// `Arc` shares the bytes; nothing copies the content.
#[derive(Debug)]
pub struct Segment {
    kind: SegmentKind,
    version: u64,
    readers: Readable,
    fragment: Arc<str>,
    estimate: Estimate,
    /// The sanitized limits the estimate was made with.
    limits: ModelLimits,
    /// The cache epoch the estimate belongs to.
    epoch: u64,
}

impl Segment {
    /// Serialize `values` into a fragment and estimate it under `limits`.
    ///
    /// The fragment is the comma-joined compact JSON of the values, without the
    /// enclosing brackets, so that segments concatenate into one array.
    pub fn build(
        kind: SegmentKind,
        version: u64,
        readers: Readable,
        values: &[Value],
        limits: &ModelLimits,
    ) -> Self {
        let mut buf: Vec<u8> = Vec::with_capacity(values.len().saturating_mul(64));
        for (index, value) in values.iter().enumerate() {
            if index > 0 {
                buf.push(b',');
            }
            serde_json::to_writer(&mut buf, value)
                .expect("serializing a JSON value into memory cannot fail");
        }
        let fragment: Arc<str> = Arc::from(
            String::from_utf8(buf).expect("serde_json writes well-formed UTF-8"),
        );
        let estimate = estimate_of(kind, values, limits, fragment.len());
        Self {
            kind,
            version,
            readers,
            fragment,
            estimate,
            limits: limits.clone(),
            epoch: 0,
        }
    }

    /// The same bytes under other limits: the estimate is derived again from
    /// the fragment, the fragment itself is shared.
    fn reestimate(&self, limits: &ModelLimits, epoch: u64) -> Arc<Self> {
        let values = parse_fragment(&self.fragment);
        let estimate = estimate_of(self.kind, &values, limits, self.fragment.len());
        Arc::new(Self {
            kind: self.kind,
            version: self.version,
            readers: self.readers,
            fragment: self.fragment.clone(),
            estimate,
            limits: limits.clone(),
            epoch,
        })
    }

    fn with_epoch(mut self, epoch: u64) -> Self {
        self.epoch = epoch;
        self
    }

    pub fn kind(&self) -> SegmentKind {
        self.kind
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn readers(&self) -> Readable {
        self.readers
    }

    /// The serialized fragment: comma-joined compact JSON, no brackets.
    pub fn fragment(&self) -> &Arc<str> {
        &self.fragment
    }

    /// Bytes of the serialized fragment.
    pub fn byte_len(&self) -> usize {
        self.fragment.len()
    }

    pub fn estimate(&self) -> &Estimate {
        &self.estimate
    }

    /// The sanitized limits the estimate was made with.
    pub fn limits(&self) -> &ModelLimits {
        &self.limits
    }

    /// Whether `reader` may read this segment.
    pub fn allows(&self, reader: u32) -> bool {
        self.readers.allows(reader)
    }

    /// Whether two segments share the same serialized bytes, by pointer.
    pub fn shares_fragment(a: &Arc<Self>, b: &Arc<Self>) -> bool {
        Arc::ptr_eq(&a.fragment, &b.fragment)
    }
}

/// What the cache did, for a host that reports its own efficiency.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Segments returned without serializing anything.
    pub hits: u64,
    /// Segments serialized.
    pub builds: u64,
    /// Segments whose estimate was derived again because the model changed.
    pub reestimates: u64,
    /// Times [`AssemblyCache::segment_verified`] found a version that was
    /// reused for other content.
    pub collisions: u64,
    /// Entries dropped by an explicit invalidation.
    pub invalidations: u64,
    /// Entries dropped automatically to stay within [`CacheLimits`].
    pub evictions: u64,
    /// Requests assembled through [`AssemblyCache::assemble`].
    pub assemblies: u64,
    /// Bytes written into request buffers by those assemblies.
    pub copied_bytes: u64,
    /// Bytes of those buffers that came from serializing the suffix.
    pub suffix_bytes: u64,
}

/// Bounds for the in-process segment cache.
///
/// The cache is an optimization and may evict any segment. A caller that
/// needs an entry to survive must retain the returned `Arc<Segment>` itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheLimits {
    /// Maximum number of distinct `(kind, version, readers)` entries.
    pub max_entries: usize,
    /// Maximum serialized bytes retained by the cache.
    pub max_bytes: usize,
}

impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            max_entries: 4096,
            max_bytes: 256 * 1024 * 1024,
        }
    }
}

/// The version table of immutable segments.
///
/// The cache owns no request state: it maps a [`SegmentKey`] to the `Arc` that
/// holds the serialized bytes and the estimate. A host keeps one cache per
/// process (or per model) and shares it behind a mutex.
#[derive(Debug)]
pub struct AssemblyCache {
    entries: HashMap<SegmentKey, Arc<Segment>>,
    access: HashMap<SegmentKey, u64>,
    limits: CacheLimits,
    resident_bytes: usize,
    access_tick: u64,
    raw_limits: Option<ModelLimits>,
    sanitized: ModelLimits,
    epoch: u64,
    stats: CacheStats,
}

impl AssemblyCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::with_limits(CacheLimits::default())
    }

    /// An empty cache with explicit memory and entry bounds.
    pub fn with_limits(limits: CacheLimits) -> Self {
        Self {
            entries: HashMap::new(),
            access: HashMap::new(),
            limits,
            resident_bytes: 0,
            access_tick: 0,
            raw_limits: None,
            sanitized: ModelLimits::default(),
            epoch: 0,
            stats: CacheStats::default(),
        }
    }

    /// The segment of this key, built from `values` when it is not cached yet.
    ///
    /// * Same key, same model limits: the cached `Arc` comes back, nothing is
    ///   serialized and no content is copied.
    /// * Same key, other model limits: the bytes stay, the estimate is derived
    ///   again from the bytes.
    /// * New key: the values are serialized once.
    pub fn segment(
        &mut self,
        kind: SegmentKind,
        version: u64,
        readers: Readable,
        values: &[Value],
        limits: &ModelLimits,
    ) -> Arc<Segment> {
        let epoch = self.sync_limits(limits);
        let key = SegmentKey {
            kind,
            version,
            readers,
        };
        match self.entries.get(&key) {
            Some(existing) if existing.epoch == epoch => {
                self.stats.hits += 1;
                let result = existing.clone();
                self.touch(key);
                result
            }
            Some(existing) => {
                let rebuilt = existing.reestimate(&self.sanitized, epoch);
                self.stats.reestimates += 1;
                self.insert(key, rebuilt.clone());
                rebuilt
            }
            None => {
                let built = Arc::new(
                    Segment::build(kind, version, readers, values, &self.sanitized)
                        .with_epoch(epoch),
                );
                self.stats.builds += 1;
                self.insert(key, built.clone());
                built
            }
        }
    }

    /// The cached segment of this key, without building anything.
    pub fn get(&self, kind: SegmentKind, version: u64, readers: Readable) -> Option<Arc<Segment>> {
        self.entries
            .get(&SegmentKey {
                kind,
                version,
                readers,
            })
            .cloned()
    }

    /// The segment of this key, checked against `values`.
    ///
    /// [`AssemblyCache::segment`] trusts the version: the same key always
    /// returns the same bytes, whatever the caller passes. A version that was
    /// reused for other content therefore goes unnoticed. This lookup
    /// serializes `values` and compares the result with the cached fragment; a
    /// difference counts as a collision, replaces the entry and is reported in
    /// [`CacheStats::collisions`].
    ///
    /// It costs a serialization per call, so a host uses it in a debug build,
    /// in an audit mode or on a sample of rounds — not on every round.
    pub fn segment_verified(
        &mut self,
        kind: SegmentKind,
        version: u64,
        readers: Readable,
        values: &[Value],
        limits: &ModelLimits,
    ) -> Arc<Segment> {
        let epoch = self.sync_limits(limits);
        let key = SegmentKey {
            kind,
            version,
            readers,
        };
        if let Some(existing) = self.entries.get(&key) {
            let fresh = Segment::build(kind, version, readers, values, &self.sanitized);
            if fresh.fragment().as_ref() == existing.fragment().as_ref() {
                if existing.epoch == epoch {
                    self.stats.hits += 1;
                    let result = existing.clone();
                    self.touch(key);
                    return result;
                }
            } else {
                self.stats.collisions += 1;
            }
        }
        let built = Arc::new(
            Segment::build(kind, version, readers, values, &self.sanitized).with_epoch(epoch),
        );
        self.stats.builds += 1;
        self.insert(key, built.clone());
        built
    }

    /// Drop every entry of one kind. Returns how many entries went.
    pub fn invalidate(&mut self, kind: SegmentKind) -> usize {
        let before = self.entries.len();
        let removed: Vec<_> = self
            .entries
            .keys()
            .copied()
            .filter(|key| key.kind == kind)
            .collect();
        for key in removed {
            self.remove(key);
        }
        let dropped = before - self.entries.len();
        self.stats.invalidations += dropped as u64;
        dropped
    }

    /// Drop the entries of one kind whose version is not listed. A host that
    /// holds a checkpoint chain keeps exactly the versions of that chain.
    pub fn prune_to(&mut self, kind: SegmentKind, versions: &[u64]) -> usize {
        let before = self.entries.len();
        let removed: Vec<_> = self
            .entries
            .keys()
            .copied()
            .filter(|key| key.kind == kind && !versions.contains(&key.version))
            .collect();
        for key in removed {
            self.remove(key);
        }
        let dropped = before - self.entries.len();
        self.stats.invalidations += dropped as u64;
        dropped
    }

    /// Drop every entry.
    pub fn clear(&mut self) {
        let dropped = self.entries.len();
        self.entries.clear();
        self.access.clear();
        self.resident_bytes = 0;
        self.stats.invalidations += dropped as u64;
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The serialized fragment bytes currently retained by the cache.
    ///
    /// This is an observability value, not an eviction policy. The host owns
    /// the lifetime of checkpoint versions and should use [`Self::prune_to`]
    /// or [`Self::clear`] at its lifecycle boundaries.
    pub fn resident_bytes(&self) -> usize {
        self.resident_bytes
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    pub fn limits(&self) -> CacheLimits {
        self.limits
    }

    fn touch(&mut self, key: SegmentKey) {
        self.access_tick = self.access_tick.wrapping_add(1);
        self.access.insert(key, self.access_tick);
    }

    fn remove(&mut self, key: SegmentKey) -> Option<Arc<Segment>> {
        let removed = self.entries.remove(&key);
        self.access.remove(&key);
        if let Some(segment) = &removed {
            self.resident_bytes = self.resident_bytes.saturating_sub(segment.byte_len());
        }
        removed
    }

    fn insert(&mut self, key: SegmentKey, segment: Arc<Segment>) {
        self.remove(key);
        if self.limits.max_entries == 0 || self.limits.max_bytes == 0 {
            return;
        }
        self.resident_bytes = self.resident_bytes.saturating_add(segment.byte_len());
        self.entries.insert(key, segment);
        self.touch(key);
        self.evict_to_limits();
    }

    fn evict_to_limits(&mut self) {
        while self.entries.len() > self.limits.max_entries
            || self.resident_bytes > self.limits.max_bytes
        {
            let Some(oldest) = self
                .access
                .iter()
                .min_by_key(|(_, tick)| **tick)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if self.remove(oldest).is_some() {
                self.stats.evictions += 1;
            }
        }
    }

    /// Assemble one request from cached segments and count what it cost.
    ///
    /// The segments themselves come from [`AssemblyCache::segment`]; this only
    /// adds the accounting a host reports.
    pub fn assemble(
        &mut self,
        parts: &Parts<'_>,
        suffix: &[SuffixBlock<'_>],
    ) -> Result<AssembledRequest, AssemblyError> {
        let assembled = assemble(parts, suffix)?;
        self.stats.assemblies += 1;
        self.stats.copied_bytes += assembled.copied_bytes as u64;
        self.stats.suffix_bytes += assembled.suffix_bytes as u64;
        Ok(assembled)
    }

    /// Align the cache with the limits a caller assembles with. A change of
    /// model bumps the epoch, which makes every estimate stale; the bytes stay.
    fn sync_limits(&mut self, limits: &ModelLimits) -> u64 {
        if self.raw_limits.as_ref() != Some(limits) {
            self.raw_limits = Some(limits.clone());
            self.sanitized = limits.sanitized().0;
            self.epoch += 1;
        }
        self.epoch
    }
}

/// One block of the per-round suffix: what this round injects after the
/// immutable segments.
///
/// The host borrows the text and the image URLs it already holds; nothing here
/// copies them into the module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuffixBlock<'a> {
    Text {
        text: &'a str,
        /// A pinned block is never dropped by the budget.
        pinned: bool,
    },
    Image {
        url: &'a str,
        width: u32,
        height: u32,
        pinned: bool,
    },
}

impl SuffixBlock<'_> {
    fn is_image(&self) -> bool {
        matches!(self, Self::Image { .. })
    }

    fn pinned(&self) -> bool {
        match self {
            Self::Text { pinned, .. } | Self::Image { pinned, .. } => *pinned,
        }
    }

    /// An upper bound of the bytes this block occupies in a body.
    fn byte_len(&self) -> usize {
        self.content_len().saturating_add(48)
    }

    /// Bytes of the text or the URL this block carries.
    fn content_len(&self) -> usize {
        match self {
            Self::Text { text, .. } => text.len(),
            Self::Image { url, .. } => url.len(),
        }
    }

    fn budget_part(&self) -> BudgetPart {
        match self {
            Self::Text { text, .. } => BudgetPart::Text((*text).to_owned()),
            Self::Image { width, height, .. } => {
                BudgetPart::Image(ImageShape::new(*width, *height, Detail::High))
            }
        }
    }
}

/// A suffix block that owns its text or URL, for a job that outlives the
/// borrow it was built from.
///
/// An image URL is large: build the `Arc<str>` once per prepared image and
/// clone the pointer, never the string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedBlock {
    Text {
        text: String,
        pinned: bool,
    },
    Image {
        url: Arc<str>,
        width: u32,
        height: u32,
        pinned: bool,
    },
}

impl OwnedBlock {
    /// The borrowed form of this block.
    pub fn as_block(&self) -> SuffixBlock<'_> {
        match self {
            Self::Text { text, pinned } => SuffixBlock::Text {
                text: text.as_str(),
                pinned: *pinned,
            },
            Self::Image {
                url,
                width,
                height,
                pinned,
            } => SuffixBlock::Image {
                url: url.as_ref(),
                width: *width,
                height: *height,
                pinned: *pinned,
            },
        }
    }

    /// An owned text block.
    pub fn text(text: impl Into<String>, pinned: bool) -> Self {
        Self::Text {
            text: text.into(),
            pinned,
        }
    }

    /// An owned image block over a shared URL.
    pub fn image(url: Arc<str>, width: u32, height: u32, pinned: bool) -> Self {
        Self::Image {
            url,
            width,
            height,
            pinned,
        }
    }

    /// The borrowed blocks of a slice, for [`assemble`].
    pub fn as_blocks<'a>(blocks: &'a [Self]) -> Vec<SuffixBlock<'a>> {
        blocks.iter().map(Self::as_block).collect()
    }
}

/// How far the caller lets the module degrade a request that does not fit.
///
/// The rules mirror the host's: the capture budget first, then the context
/// window. History is never edited here — that needs an authorization this
/// path does not hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DegradeRules {
    /// Most images the suffix may carry.
    pub max_images: Option<u64>,
    /// Most image URL bytes the suffix may carry.
    pub max_image_bytes: Option<u64>,
    /// Most visual tokens the suffix may carry.
    pub max_image_tokens: Option<u64>,
    /// Whether the suffix may be cut to fit the context window.
    pub truncate_suffix: bool,
    /// Whether the last remaining block is kept whatever the window says.
    pub keep_last_block: bool,
}

impl DegradeRules {
    /// The rules of a host that never degrades: a request that does not fit is
    /// refused with the reason.
    pub fn strict() -> Self {
        Self::default()
    }

    /// The rules of a host that may cut its own suffix, keeping the last block.
    pub fn truncating() -> Self {
        Self {
            truncate_suffix: true,
            keep_last_block: true,
            ..Self::default()
        }
    }
}

/// One observable degradation of the suffix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Degradation {
    /// The capture budget dropped images; `dropped` is zero when every
    /// remaining image is pinned and the budget cannot be met.
    ImageBudget { dropped: usize, reason: String },
    /// The suffix was cut by cumulative cost to fit the context window.
    SuffixTruncated {
        dropped_blocks: usize,
        tokens: u64,
        reason: String,
    },
}

impl Degradation {
    /// The reason a host reports.
    pub fn reason(&self) -> &str {
        match self {
            Self::ImageBudget { reason, .. } | Self::SuffixTruncated { reason, .. } => reason,
        }
    }
}

/// Why a segment was left out of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExcludeReason {
    /// The reader is not in the scope of the segment.
    NotReadable { reader: u32 },
    /// The segment sits in a slot its kind does not belong to.
    WrongKind { expected: SegmentKind },
}

impl ExcludeReason {
    /// The reason a host reports.
    pub fn reason(&self) -> String {
        match self {
            Self::NotReadable { reader } => {
                format!("reader {reader} is not in the readable scope of the segment")
            }
            Self::WrongKind { expected } => {
                format!("the segment does not belong in the {expected:?} slot")
            }
        }
    }
}

/// A segment that was left out, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Excluded {
    pub kind: SegmentKind,
    pub version: u64,
    pub reason: ExcludeReason,
}

/// One request to assemble: the immutable parts, the model, the reader and the
/// rules.
#[derive(Clone, Copy, Debug)]
pub struct Parts<'a> {
    pub model: &'a str,
    /// Reasoning effort, when the request asks for one.
    pub effort: Option<&'a str>,
    /// Output cap, when the request asks for one.
    pub max_output: Option<u32>,
    /// Tool choice, when the request asks for one.
    pub tool_choice: Option<&'a str>,
    /// Whether the provider sends `tools` and `tool_choice` at all.
    ///
    /// A provider with `send_tools: false` (for example
    /// `transport::ProviderConfig::opendesign_amr`) receives neither, so the
    /// body omits both and the tool catalog counts for nothing in the budget.
    /// The model, effort and output-cap policies of a provider are still the
    /// transport's: this module does not validate them.
    pub send_tools: bool,
    /// System prefix and history deltas, in wire order (root first).
    pub items: &'a [Arc<Segment>],
    /// Index into `items` of the last segment shared with sibling rounds.
    /// Everything up to it is the shared prefix; everything after it is this
    /// branch's own committed delta. `None` makes the whole path the branch.
    ///
    /// An index past the end selects the last included segment; an index that
    /// names only excluded segments selects none.
    pub anchor: Option<usize>,
    /// The tool catalog. At most one segment.
    pub tools: Option<&'a Arc<Segment>>,
    pub limits: &'a ModelLimits,
    /// Who reads the request. A segment outside this reader's scope is left
    /// out and reported.
    pub reader: u32,
    pub rules: DegradeRules,
}

impl<'a> Parts<'a> {
    /// The parts of a request with no segments and no degradation.
    pub fn new(model: &'a str, limits: &'a ModelLimits, reader: u32) -> Self {
        Self {
            model,
            effort: None,
            max_output: None,
            tool_choice: None,
            send_tools: true,
            items: &[],
            anchor: None,
            tools: None,
            limits,
            reader,
            rules: DegradeRules::strict(),
        }
    }

    pub fn with_items(mut self, items: &'a [Arc<Segment>]) -> Self {
        self.items = items;
        self
    }

    pub fn with_tools(mut self, tools: &'a Arc<Segment>) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn with_anchor(mut self, anchor: usize) -> Self {
        self.anchor = Some(anchor);
        self
    }

    pub fn with_rules(mut self, rules: DegradeRules) -> Self {
        self.rules = rules;
        self
    }

    pub fn with_effort(mut self, effort: &'a str) -> Self {
        self.effort = Some(effort);
        self
    }

    pub fn with_max_output(mut self, max_output: u32) -> Self {
        self.max_output = Some(max_output);
        self
    }

    pub fn with_tool_choice(mut self, tool_choice: &'a str) -> Self {
        self.tool_choice = Some(tool_choice);
        self
    }

    /// Whether the provider carries `tools` and `tool_choice`.
    pub fn with_send_tools(mut self, send_tools: bool) -> Self {
        self.send_tools = send_tools;
        self
    }

    /// An **estimate** of the bytes the assembled body will have.
    ///
    /// It counts the serialized segments exactly and assumes the suffix text,
    /// the image URLs, the model and the effort need no escaping, which holds
    /// for base64 data URLs and plain text. A block full of quotes or control
    /// characters makes the body larger than this estimate.
    ///
    /// The queue charges a job with the number the caller gives it and does not
    /// check it against the body. Use [`Parts::max_bytes`] when the in-flight
    /// bound has to hold whatever the content is.
    pub fn estimated_bytes(&self, suffix: &[SuffixBlock<'_>]) -> u64 {
        self.body_bytes(suffix, 1)
    }

    /// A **strict upper bound** of the bytes the assembled body will have.
    ///
    /// Every byte of a string that is serialized here may become six bytes in
    /// the body (a control character is written as `\u00XX`), so the bound is
    /// up to six times the estimate for a block full of them. It is exact for
    /// the segments, which are already serialized.
    pub fn max_bytes(&self, suffix: &[SuffixBlock<'_>]) -> u64 {
        self.body_bytes(suffix, 6)
    }

    fn body_bytes(&self, suffix: &[SuffixBlock<'_>], escape: u64) -> u64 {
        // Segments and separators are exact: a fragment is already serialized
        // and an empty one contributes no separator.
        let items: u64 = self
            .items
            .iter()
            .map(|s| s.byte_len() as u64)
            .sum::<u64>()
            .saturating_add(self.items.len() as u64);
        let tools = if self.send_tools {
            self.tools.map_or(0, |s| s.byte_len() as u64 + 2)
        } else {
            0
        };
        // The suffix blocks and the header strings are serialized here, so
        // their bytes may grow by `escape`.
        let suffix: u64 = suffix
            .iter()
            .map(|block| {
                block
                    .content_len()
                    .saturating_mul(escape as usize)
                    .saturating_add(48) as u64
            })
            .sum::<u64>()
            .saturating_add(suffix.len() as u64);
        let strings = self.model.len() as u64
            + self.effort.map_or(0, |e| e.len() as u64)
            + self.tool_choice.map_or(0, |c| c.len() as u64);
        items
            .saturating_add(tools)
            .saturating_add(suffix)
            .saturating_add(strings.saturating_mul(escape))
            .saturating_add(256)
    }
}

/// The cost of one segment of the path, as the summary reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentSummary {
    pub version: u64,
    pub items: usize,
    pub tokens: u64,
}

/// The budget of one request, maintained incrementally.
///
/// Every number is the number [`budget::estimate`] computes for the same
/// request; the difference is that this one adds cached per-segment estimates
/// instead of walking the history.
#[derive(Clone, Debug, PartialEq)]
pub struct BudgetSummary {
    /// The limits the estimate was made with, after sanitizing.
    pub limits: ModelLimits,
    pub framing_tokens: u64,
    pub prefix_tokens: u64,
    pub branch_tokens: u64,
    pub suffix_tokens: u64,
    pub tool_tokens: u64,
    pub output_reserve: u64,
    pub text_tokens: u64,
    pub image_tokens: u64,
    pub overhead_tokens: u64,
    pub input_tokens: u64,
    pub reserved_output: u64,
    pub total_tokens: u64,
    pub limit: u64,
    pub over_tokens: u64,
    pub fits: bool,
    pub prefix_items: usize,
    pub branch_items: usize,
    pub path_items: usize,
    pub suffix_blocks: usize,
    pub tools: usize,
    pub segments: Vec<SegmentSummary>,
    pub notes: Vec<String>,
}

impl BudgetSummary {
    /// The same numbers, read off a full [`BudgetReport`].
    pub fn from_report(report: &BudgetReport) -> Self {
        Self {
            limits: report.model.clone(),
            framing_tokens: report.section(SectionKind::Framing),
            prefix_tokens: report.section(SectionKind::Prefix),
            branch_tokens: report.section(SectionKind::Branch),
            suffix_tokens: report.section(SectionKind::Suffix),
            tool_tokens: report.section(SectionKind::Tools),
            output_reserve: report.section(SectionKind::OutputReserve),
            text_tokens: report.text_tokens,
            image_tokens: report.image_tokens,
            overhead_tokens: report.overhead_tokens,
            input_tokens: report.input_tokens,
            reserved_output: report.reserved_output,
            total_tokens: report.total_tokens,
            limit: report.limit,
            over_tokens: report.over_tokens,
            fits: report.fits,
            prefix_items: units(report, SectionKind::Prefix),
            branch_items: units(report, SectionKind::Branch),
            path_items: report.items.len(),
            suffix_blocks: units(report, SectionKind::Suffix),
            tools: units(report, SectionKind::Tools),
            segments: report
                .segments
                .iter()
                .map(|segment| SegmentSummary {
                    version: segment.id,
                    items: segment.items,
                    tokens: segment.tokens,
                })
                .collect(),
            notes: report.notes.clone(),
        }
    }

    /// Tokens no compaction step can free: framing, suffix, tools and the
    /// output reserve. Compaction only edits the path.
    pub fn fixed_tokens(&self) -> u64 {
        self.framing_tokens
            .saturating_add(self.suffix_tokens)
            .saturating_add(self.tool_tokens)
            .saturating_add(self.output_reserve)
    }

    /// The fields that differ from a full recomputation, by name. Empty when
    /// the incremental budget and the full one agree.
    pub fn differences(&self, full: &BudgetSummary) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        let mut check = |name: &'static str, a: u64, b: u64| {
            if a != b {
                out.push(name);
            }
        };
        check("framing_tokens", self.framing_tokens, full.framing_tokens);
        check("prefix_tokens", self.prefix_tokens, full.prefix_tokens);
        check("branch_tokens", self.branch_tokens, full.branch_tokens);
        check("suffix_tokens", self.suffix_tokens, full.suffix_tokens);
        check("tool_tokens", self.tool_tokens, full.tool_tokens);
        check("output_reserve", self.output_reserve, full.output_reserve);
        check("text_tokens", self.text_tokens, full.text_tokens);
        check("image_tokens", self.image_tokens, full.image_tokens);
        check("overhead_tokens", self.overhead_tokens, full.overhead_tokens);
        check("input_tokens", self.input_tokens, full.input_tokens);
        check("reserved_output", self.reserved_output, full.reserved_output);
        check("total_tokens", self.total_tokens, full.total_tokens);
        check("limit", self.limit, full.limit);
        check("over_tokens", self.over_tokens, full.over_tokens);
        check(
            "prefix_items",
            self.prefix_items as u64,
            full.prefix_items as u64,
        );
        check(
            "branch_items",
            self.branch_items as u64,
            full.branch_items as u64,
        );
        check("path_items", self.path_items as u64, full.path_items as u64);
        check(
            "suffix_blocks",
            self.suffix_blocks as u64,
            full.suffix_blocks as u64,
        );
        check("tools", self.tools as u64, full.tools as u64);
        if self.fits != full.fits {
            out.push("fits");
        }
        if self.limits != full.limits {
            out.push("limits");
        }
        if self.segments != full.segments {
            out.push("segments");
        }
        if self.notes != full.notes {
            out.push("notes");
        }
        out
    }
}

fn units(report: &BudgetReport, kind: SectionKind) -> usize {
    report
        .sections
        .iter()
        .find(|section| section.kind == kind)
        .map_or(0, |section| section.units)
}

/// Why a request could not be assembled. Every variant is a reason; none of
/// them sends anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssemblyError {
    /// Even after the allowed degradation the request does not fit.
    OverBudget {
        over_by: u64,
        fixed_tokens: u64,
        reason: String,
    },
    /// The request carries no item and no suffix block: there is nothing to
    /// send.
    Empty,
    /// A segment was estimated under other model limits. Rebuild it with
    /// [`AssemblyCache::segment`] under the limits of this request.
    StaleEstimate { kind: SegmentKind, version: u64 },
    /// The queue could not produce a request: the work panicked, or the
    /// executor dropped the job without running it. The bytes of the job are
    /// charged back either way.
    WorkerFailed { reason: String },
}

impl std::fmt::Display for AssemblyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OverBudget { reason, .. } => f.write_str(reason),
            Self::Empty => f.write_str("the request carries no input item and no suffix block"),
            Self::StaleEstimate { kind, version } => write!(
                f,
                "the {kind:?} segment of version {version} was estimated under other model limits"
            ),
            Self::WorkerFailed { reason } => f.write_str(reason),
        }
    }
}

impl std::error::Error for AssemblyError {}

/// One assembled request.
#[derive(Debug)]
pub struct AssembledRequest {
    /// The contiguous request body: one JSON document.
    pub bytes: Vec<u8>,
    /// Bytes written into `bytes`, framing included.
    pub copied_bytes: usize,
    /// Bytes of `bytes` that came from serializing the suffix. The rest is
    /// copied from the segments and the framing.
    pub suffix_bytes: usize,
    pub budget: BudgetSummary,
    /// Whether any degradation happened.
    pub degraded: bool,
    pub degradations: Vec<Degradation>,
    /// Segments that were left out, and why.
    pub excluded: Vec<Excluded>,
    /// Item segments the body carries.
    pub item_segments: usize,
    /// Included item segments that hold no value and therefore contributed
    /// nothing. An empty checkpoint delta is the normal shape of a fresh root
    /// prefix.
    pub empty_segments: usize,
    /// Tool definitions the body carries.
    pub tools: usize,
    /// Suffix blocks the body carries.
    pub suffix_blocks: usize,
}

impl AssembledRequest {
    /// Bytes of the body.
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// The body as text. The buffer is UTF-8 by construction: every byte comes
    /// from `serde_json` or from ASCII framing.
    pub fn body_str(&self) -> &str {
        std::str::from_utf8(&self.bytes).expect("the assembled body is UTF-8 by construction")
    }
}

/// The cost of one part of a request, before it is summed into a summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cost {
    text: u64,
    image: u64,
    envelope: u64,
    tokens: u64,
    units: usize,
}

/// What a caller offers the selection: a segment of the cached path or of the
/// naive path.
trait Candidate {
    fn kind(&self) -> SegmentKind;
    fn version(&self) -> u64;
    fn readers(&self) -> Readable;
}

impl Candidate for Arc<Segment> {
    fn kind(&self) -> SegmentKind {
        Segment::kind(self)
    }

    fn version(&self) -> u64 {
        Segment::version(self)
    }

    fn readers(&self) -> Readable {
        Segment::readers(self)
    }
}

/// The segments one request may carry.
struct Selection<'c, C> {
    /// Included item segments, in wire order.
    items: Vec<&'c C>,
    /// The included tool catalog.
    tools: Option<&'c C>,
    /// One flag per entry of the caller's item slice.
    included: Vec<bool>,
    excluded: Vec<Excluded>,
}

fn select<'c, C: Candidate>(
    items: &'c [C],
    tools: Option<&'c C>,
    reader: u32,
) -> Selection<'c, C> {
    let mut selection = Selection {
        items: Vec::with_capacity(items.len()),
        tools: None,
        included: Vec::with_capacity(items.len()),
        excluded: Vec::new(),
    };
    for candidate in items {
        if !candidate.kind().is_item() {
            selection.included.push(false);
            selection.excluded.push(Excluded {
                kind: candidate.kind(),
                version: candidate.version(),
                reason: ExcludeReason::WrongKind {
                    expected: SegmentKind::History,
                },
            });
        } else if !candidate.readers().allows(reader) {
            selection.included.push(false);
            selection.excluded.push(Excluded {
                kind: candidate.kind(),
                version: candidate.version(),
                reason: ExcludeReason::NotReadable { reader },
            });
        } else {
            selection.included.push(true);
            selection.items.push(candidate);
        }
    }
    if let Some(candidate) = tools {
        if candidate.kind() != SegmentKind::Tools {
            selection.excluded.push(Excluded {
                kind: candidate.kind(),
                version: candidate.version(),
                reason: ExcludeReason::WrongKind {
                    expected: SegmentKind::Tools,
                },
            });
        } else if !candidate.readers().allows(reader) {
            selection.excluded.push(Excluded {
                kind: candidate.kind(),
                version: candidate.version(),
                reason: ExcludeReason::NotReadable { reader },
            });
        } else {
            selection.tools = Some(candidate);
        }
    }
    selection
}

/// The anchor as the estimator sees it: an index into the included items.
fn effective_anchor(anchor: Option<usize>, included: &[bool]) -> Option<usize> {
    anchor.and_then(|anchor| {
        let count = included
            .iter()
            .take(anchor.saturating_add(1))
            .filter(|flag| **flag)
            .count();
        count.checked_sub(1)
    })
}

/// The cost of the path, split at the anchor.
struct PathCost {
    text: u64,
    image: u64,
    envelope: u64,
    tokens: u64,
    units: usize,
    prefix_tokens: u64,
    prefix_units: usize,
    segments: Vec<SegmentSummary>,
}

fn path_cost(items: &[&Arc<Segment>], anchor: Option<usize>) -> PathCost {
    let mut cost = PathCost {
        text: 0,
        image: 0,
        envelope: 0,
        tokens: 0,
        units: 0,
        prefix_tokens: 0,
        prefix_units: 0,
        segments: Vec::with_capacity(items.len()),
    };
    for (index, segment) in items.iter().enumerate() {
        let estimate = segment.estimate();
        cost.text = cost.text.saturating_add(estimate.text_tokens);
        cost.image = cost.image.saturating_add(estimate.image_tokens);
        cost.envelope = cost.envelope.saturating_add(estimate.envelope_tokens);
        cost.tokens = cost.tokens.saturating_add(estimate.tokens);
        cost.units += estimate.units;
        cost.segments.push(SegmentSummary {
            version: segment.version(),
            items: estimate.units,
            tokens: estimate.tokens,
        });
        if anchor.is_some_and(|anchor| index <= anchor) {
            cost.prefix_tokens = cost.prefix_tokens.saturating_add(estimate.tokens);
            cost.prefix_units += estimate.units;
        }
    }
    cost
}

/// The cost of the suffix blocks, as `budget::estimate` counts them: one item
/// envelope when there is any block, then one part envelope per block.
fn suffix_cost(blocks: &[&SuffixBlock<'_>], limits: &ModelLimits) -> Cost {
    let rule = &limits.text;
    let mut cost = Cost {
        units: blocks.len(),
        ..Cost::default()
    };
    if !blocks.is_empty() {
        cost.envelope = rule.per_item;
        cost.tokens = rule.per_item;
    }
    for block in blocks {
        let (text, image) = match block {
            SuffixBlock::Text { text, .. } => (rule.text_tokens(text), 0),
            SuffixBlock::Image { width, height, .. } => (
                0,
                limits.image_tokens(&ImageShape::new(*width, *height, Detail::High)),
            ),
        };
        cost.text = cost.text.saturating_add(text);
        cost.image = cost.image.saturating_add(image);
        cost.envelope = cost.envelope.saturating_add(rule.per_block);
        cost.tokens = cost
            .tokens
            .saturating_add(text)
            .saturating_add(image)
            .saturating_add(rule.per_block);
    }
    cost
}

/// Apply the caller's rules to the suffix.
///
/// `fixed` is everything the suffix cannot change: framing, path, tools and
/// the output reserve. Both assembly paths use this one function, so they
/// degrade a request the same way.
fn plan_suffix<'a>(
    suffix: &'a [SuffixBlock<'a>],
    rules: &DegradeRules,
    limits: &ModelLimits,
    fixed: u64,
) -> (Vec<&'a SuffixBlock<'a>>, Vec<Degradation>) {
    let mut kept: Vec<&'a SuffixBlock<'a>> = suffix.iter().collect();
    let mut degradations = Vec::new();
    let before = kept.len();

    let bytes = |block: &SuffixBlock<'_>| match block {
        SuffixBlock::Image { url, .. } => url.len() as u64,
        SuffixBlock::Text { .. } => 0,
    };
    let tokens = |block: &SuffixBlock<'_>| match block {
        SuffixBlock::Image { width, height, .. } => {
            limits.image_tokens(&ImageShape::new(*width, *height, Detail::High))
        }
        SuffixBlock::Text { .. } => 0,
    };
    let mut unmet = |label: &str, limit: u64| {
        degradations.push(Degradation::ImageBudget {
            dropped: 0,
            reason: format!(
                "the capture budget of {limit} {label} cannot be met: every remaining image is pinned"
            ),
        });
    };
    if let Some(limit) = rules.max_images
        && !trim_images(&mut kept, limit, |_| 1)
    {
        unmet("images", limit);
    }
    if let Some(limit) = rules.max_image_bytes
        && !trim_images(&mut kept, limit, bytes)
    {
        unmet("bytes", limit);
    }
    if let Some(limit) = rules.max_image_tokens
        && !trim_images(&mut kept, limit, tokens)
    {
        unmet("visual tokens", limit);
    }
    let dropped = before - kept.len();
    if dropped > 0 {
        degradations.push(Degradation::ImageBudget {
            dropped,
            reason: format!("the capture budget dropped {dropped} oldest unpinned image(s)"),
        });
    }

    if rules.truncate_suffix {
        let floor = usize::from(rules.keep_last_block);
        let before = kept.len();
        while kept.len() > floor
            && fixed.saturating_add(suffix_cost(&kept, limits).tokens) > limits.context
        {
            // A pinned block is never dropped by the budget: when every
            // remaining block is pinned, stop and let the over-budget check
            // below refuse the request instead of discarding a pinned block.
            let Some(index) = kept
                .iter()
                .position(|block| block.is_image() && !block.pinned())
                .or_else(|| kept.iter().position(|block| !block.pinned()))
            else {
                break;
            };
            kept.remove(index);
        }
        let dropped = before - kept.len();
        if dropped > 0 {
            let tokens = fixed.saturating_add(suffix_cost(&kept, limits).tokens);
            degradations.push(Degradation::SuffixTruncated {
                dropped_blocks: dropped,
                tokens,
                reason: format!(
                    "the suffix lost {dropped} oldest block(s) to fit the context window"
                ),
            });
        }
    }
    (kept, degradations)
}

/// Drop the oldest unpinned images until the capture budget holds. Pinned
/// images are never dropped, so their cost is charged first; then one
/// right-to-left pass keeps the newest unpinned images that still fit and
/// marks every older unpinned image for a single filtering pass. Returns
/// whether the budget holds afterwards.
fn trim_images(
    blocks: &mut Vec<&SuffixBlock<'_>>,
    limit: u64,
    measure: impl Fn(&SuffixBlock<'_>) -> u64,
) -> bool {
    let mut total = 0u64;
    let mut pinned_overflow = false;
    for &block in blocks
        .iter()
        .filter(|block| block.is_image() && block.pinned())
    {
        match total.checked_add(measure(block)) {
            Some(next) => total = next,
            None => {
                pinned_overflow = true;
                total = u64::MAX;
            }
        }
    }
    let mut cutoff = if pinned_overflow || total > limit {
        Some(usize::MAX)
    } else {
        None
    };
    if cutoff.is_none() {
        for (index, &block) in blocks.iter().enumerate().rev() {
            if !block.is_image() || block.pinned() {
                continue;
            }
            match total.checked_add(measure(block)) {
                Some(next) if next <= limit => total = next,
                _ => {
                    cutoff = Some(index);
                    break;
                }
            }
        }
    }
    if let Some(cutoff) = cutoff {
        let mut index = 0usize;
        blocks.retain(|&block| {
            let keep = !(block.is_image() && !block.pinned() && index <= cutoff);
            index += 1;
            keep
        });
    }
    !pinned_overflow && total <= limit
}

/// The header of the request body.
#[derive(Clone, Copy, Debug)]
struct Frame<'a> {
    model: &'a str,
    effort: Option<&'a str>,
    max_output: Option<u32>,
    tool_choice: Option<&'a str>,
    send_tools: bool,
}

impl<'a> From<&Parts<'a>> for Frame<'a> {
    fn from(parts: &Parts<'a>) -> Self {
        Self {
            model: parts.model,
            effort: parts.effort,
            max_output: parts.max_output,
            tool_choice: parts.tool_choice,
            send_tools: parts.send_tools,
        }
    }
}

/// Bytes written into `buf` by [`write_body`]: the whole body, and the part of
/// it that came from serializing the suffix item.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Written {
    body: usize,
    suffix: usize,
}

/// Append the request body to `buf`.
///
/// The layout is fixed, with every object key in sorted order — the order
/// `serde_json` writes the keys of a `Value` in:
///
/// ```text
/// {"input":[ITEMS[,SUFFIX_ITEM]][,"max_output_tokens":N],"model":M,
///  ["reasoning":{"effort":E}],"stream":true[,"tool_choice":C][,"tools":[TOOLS]]}
/// ```
///
/// A body built from `json!` values and serialized with `serde_json` is
/// therefore byte-identical to this one, which is what the protocol-equivalence
/// test checks.
///
/// A segment that holds no value contributes nothing: an empty fragment is
/// skipped and no separator is written for it, so an empty checkpoint delta
/// (the root prefix of a fresh instance is exactly that) cannot leave a stray
/// comma behind.
fn write_body(
    buf: &mut Vec<u8>,
    frame: &Frame<'_>,
    items: &[&str],
    tools: &[&str],
    kept: &[&SuffixBlock<'_>],
) -> Written {
    let start = buf.len();
    buf.extend_from_slice(b"{\"input\":[");
    let mut written_items = 0usize;
    for fragment in items.iter().filter(|fragment| !fragment.is_empty()) {
        if written_items > 0 {
            buf.push(b',');
        }
        buf.extend_from_slice(fragment.as_bytes());
        written_items += 1;
    }
    let mut suffix = 0;
    if !kept.is_empty() {
        if written_items > 0 {
            buf.push(b',');
        }
        let suffix_start = buf.len();
        buf.extend_from_slice(b"{\"content\":[");
        for (index, block) in kept.iter().enumerate() {
            if index > 0 {
                buf.push(b',');
            }
            match block {
                SuffixBlock::Text { text, .. } => {
                    buf.extend_from_slice(b"{\"text\":");
                    push_json_string(buf, text);
                    buf.extend_from_slice(b",\"type\":\"input_text\"}");
                }
                SuffixBlock::Image { url, .. } => {
                    buf.extend_from_slice(b"{\"image_url\":");
                    push_json_string(buf, url);
                    buf.extend_from_slice(b",\"type\":\"input_image\"}");
                }
            }
        }
        buf.extend_from_slice(b"],\"role\":\"user\"}");
        suffix = buf.len() - suffix_start;
    }
    buf.push(b']');
    if let Some(max_output) = frame.max_output {
        use std::io::Write as _;
        let _ = write!(buf, ",\"max_output_tokens\":{max_output}");
    }
    buf.extend_from_slice(b",\"model\":");
    push_json_string(buf, frame.model);
    if let Some(effort) = frame.effort {
        buf.extend_from_slice(b",\"reasoning\":{\"effort\":");
        push_json_string(buf, effort);
        buf.push(b'}');
    }
    buf.extend_from_slice(b",\"stream\":true");
    if frame.send_tools {
        if let Some(tool_choice) = frame.tool_choice {
            buf.extend_from_slice(b",\"tool_choice\":");
            push_json_string(buf, tool_choice);
        }
        if !tools.is_empty() {
            buf.extend_from_slice(b",\"tools\":[");
            for (index, fragment) in tools.iter().enumerate() {
                if index > 0 {
                    buf.push(b',');
                }
                buf.extend_from_slice(fragment.as_bytes());
            }
            buf.push(b']');
        }
    }
    buf.push(b'}');
    Written {
        body: buf.len() - start,
        suffix,
    }
}

fn push_json_string(buf: &mut Vec<u8>, text: &str) {
    serde_json::to_writer(&mut *buf, text).expect("writing a JSON string into memory cannot fail");
}

/// The token cost of a slice of values, as the budget module counts it.
fn estimate_of(kind: SegmentKind, values: &[Value], limits: &ModelLimits, bytes: usize) -> Estimate {
    let rule = &limits.text;
    let mut estimate = Estimate {
        bytes,
        units: values.len(),
        ..Estimate::default()
    };
    match kind {
        SegmentKind::Tools => {
            let mut wire_buf = Vec::new();
            for value in values {
                wire_buf.clear();
                serde_json::to_writer(&mut wire_buf, value)
                    .expect("serializing a JSON tool value into memory cannot fail");
                let wire = std::str::from_utf8(&wire_buf)
                    .expect("serde_json outputs valid UTF-8");
                let text = rule.text_tokens(wire);
                estimate.text_tokens = estimate.text_tokens.saturating_add(text);
                estimate.envelope_tokens = estimate.envelope_tokens.saturating_add(rule.per_tool);
                estimate.tokens = estimate
                    .tokens
                    .saturating_add(rule.per_tool)
                    .saturating_add(text);
            }
        }
        SegmentKind::System | SegmentKind::History => {
            for value in values {
                let (text, image, parts) = item_cost(value, limits);
                let envelope = rule
                    .per_item
                    .saturating_add(rule.per_block.saturating_mul(parts as u64));
                estimate.text_tokens = estimate.text_tokens.saturating_add(text);
                estimate.image_tokens = estimate.image_tokens.saturating_add(image);
                estimate.envelope_tokens = estimate.envelope_tokens.saturating_add(envelope);
                estimate.tokens = estimate
                    .tokens
                    .saturating_add(text)
                    .saturating_add(image)
                    .saturating_add(envelope);
            }
        }
    }
    estimate
}

/// Text tokens, image tokens and part count of one Responses item.
///
/// Mirrors `host::assembly.rs::item_of`: content parts, then the `arguments`
/// and `output` strings of a tool call or its result. A whole-item string
/// content (the `{"role":"user","content":"..."}` shape `history::edit_as`
/// produces) counts as one text part, exactly like `host::assembly.rs::item_of`.
fn item_cost(value: &Value, limits: &ModelLimits) -> (u64, u64, usize) {
    let mut text = 0u64;
    let mut image = 0u64;
    let mut parts = 0usize;
    if let Some(content) = value["content"].as_array() {
        for part in content {
            match part["type"].as_str() {
                Some("input_image") => {
                    image = image.saturating_add(limits.image_tokens(&ImageShape::new(
                        u32::MAX,
                        u32::MAX,
                        Detail::from_image_part(part),
                    )));
                    parts += 1;
                }
                _ => {
                    if let Some(text_part) = part["text"].as_str() {
                        text = text.saturating_add(limits.text.text_tokens(text_part));
                        parts += 1;
                    }
                }
            }
        }
    } else if let Some(content) = value["content"].as_str() {
        text = text.saturating_add(limits.text.text_tokens(content));
        parts += 1;
    }
    if let Some(arguments) = value["arguments"].as_str() {
        text = text.saturating_add(limits.text.text_tokens(arguments));
        parts += 1;
    }
    if let Some(output) = value["output"].as_str() {
        text = text.saturating_add(limits.text.text_tokens(output));
        parts += 1;
    }
    (text, image, parts)
}

/// The budget parts of one Responses item, as `host::assembly.rs::item_of`
/// builds them.
fn item_parts(value: &Value) -> Vec<BudgetPart> {
    let mut parts = Vec::new();
    if let Some(content) = value["content"].as_array() {
        for part in content {
            match part["type"].as_str() {
                Some("input_image") => parts.push(BudgetPart::Image(ImageShape::new(
                    u32::MAX,
                    u32::MAX,
                    Detail::from_image_part(part),
                ).pinned(crate::prompt::image_pinned(part)))),
                _ => {
                    if let Some(text) = part["text"].as_str() {
                        parts.push(BudgetPart::Text(text.to_owned()));
                    }
                }
            }
        }
    } else if let Some(content) = value["content"].as_str() {
        parts.push(BudgetPart::Text(content.to_owned()));
    }
    if let Some(arguments) = value["arguments"].as_str() {
        parts.push(BudgetPart::Text(arguments.to_owned()));
    }
    if let Some(output) = value["output"].as_str() {
        parts.push(BudgetPart::Text(output.to_owned()));
    }
    parts
}

/// One Responses item with the role the planner needs.
fn item_of(value: &Value) -> Item {
    let kind = value["type"].as_str().unwrap_or("message");
    let role = match kind {
        "function_call" | "custom_tool_call" | "tool_search_call" => Role::ToolCall,
        "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
            Role::ToolResult
        }
        _ => match value["role"].as_str() {
            Some("system") => Role::System,
            Some("developer") => Role::Developer,
            Some("assistant") => Role::Assistant,
            Some("user") => Role::User,
            _ => Role::Other,
        },
    };
    let mut item = Item::new(role, item_parts(value));
    if let Some(call_id) = value["call_id"].as_str() {
        item = item.call(call_id);
    }
    item
}

/// The values behind a fragment: the fragment is a comma-joined array body.
fn parse_fragment(fragment: &str) -> Vec<Value> {
    if fragment.is_empty() {
        return Vec::new();
    }
    let wrapped = format!("[{fragment}]");
    serde_json::from_str(&wrapped).expect("a segment fragment is a comma-joined JSON array body")
}

/// Assemble one request from cached segments.
///
/// The immutable segments are copied into one contiguous buffer; only the
/// suffix is serialized. The budget is the sum of the cached estimates plus
/// the suffix, so the history is never walked.
pub fn assemble(
    parts: &Parts<'_>,
    suffix: &[SuffixBlock<'_>],
) -> Result<AssembledRequest, AssemblyError> {
    let (limits, notes) = parts.limits.sanitized();
    let selection = select(parts.items, parts.tools, parts.reader);
    // A provider that does not carry tools receives none, and they cost it
    // nothing.
    let tools = if parts.send_tools {
        selection.tools
    } else {
        None
    };
    for segment in &selection.items {
        check_limits(segment, &limits)?;
    }
    if let Some(tools) = tools {
        check_limits(tools, &limits)?;
    }
    let anchor = effective_anchor(parts.anchor, &selection.included);
    let path = path_cost(&selection.items, anchor);
    let tool_estimate = tools.map_or(Estimate::default(), |tools| *tools.estimate());
    let reserved = limits.reserved_output(parts.max_output.map(u64::from));
    let fixed = limits
        .text
        .per_request
        .saturating_add(path.tokens)
        .saturating_add(tool_estimate.tokens)
        .saturating_add(reserved);

    let (kept, degradations) = plan_suffix(suffix, &parts.rules, &limits, fixed);
    let suffix_cost = suffix_cost(&kept, &limits);
    let budget = summary(
        &limits,
        notes,
        &path,
        tool_estimate.tokens,
        tool_estimate.units,
        &suffix_cost,
        reserved,
    );

    // A segment that holds no value contributes nothing to the body, so it
    // cannot make a request that has nothing else to send look non-empty.
    // The capacity is the number of segments: a filtered iterator would lose
    // its size hint and grow the vector twice.
    let mut item_fragments: Vec<&str> = Vec::with_capacity(selection.items.len());
    for segment in &selection.items {
        let fragment = segment.fragment().as_ref();
        if !fragment.is_empty() {
            item_fragments.push(fragment);
        }
    }
    let empty_segments = selection.items.len() - item_fragments.len();
    let single_tool = tools.map(|tools| tools.fragment().as_ref());
    let tool_fragments: &[&str] = single_tool.as_slice();

    if item_fragments.is_empty() && kept.is_empty() {
        return Err(AssemblyError::Empty);
    }
    if !budget.fits {
        return Err(AssemblyError::OverBudget {
            over_by: budget.over_tokens,
            fixed_tokens: budget.fixed_tokens(),
            reason: format!(
                "the request needs {} tokens and the window holds {}; {} token(s) over",
                budget.total_tokens, budget.limit, budget.over_tokens
            ),
        });
    }

    let capacity = item_fragments
        .iter()
        .map(|fragment| fragment.len())
        .sum::<usize>()
        .saturating_add(tool_fragments.iter().map(|f| f.len()).sum::<usize>())
        .saturating_add(kept.iter().map(|block| block.byte_len()).sum::<usize>())
        .saturating_add(parts.model.len())
        .saturating_add(parts.effort.map_or(0, |e| e.len()))
        .saturating_add(parts.tool_choice.map_or(0, |c| c.len()))
        .saturating_add(256);
    let mut bytes = Vec::with_capacity(capacity);
    let written = write_body(
        &mut bytes,
        &Frame::from(parts),
        &item_fragments,
        tool_fragments,
        &kept,
    );

    Ok(AssembledRequest {
        bytes,
        copied_bytes: written.body,
        suffix_bytes: written.suffix,
        budget,
        degraded: !degradations.is_empty(),
        degradations,
        excluded: selection.excluded,
        item_segments: item_fragments.len(),
        empty_segments,
        tools: tool_estimate.units,
        suffix_blocks: kept.len(),
    })
}

fn check_limits(segment: &Arc<Segment>, limits: &ModelLimits) -> Result<(), AssemblyError> {
    if segment.limits() == limits {
        Ok(())
    } else {
        Err(AssemblyError::StaleEstimate {
            kind: segment.kind(),
            version: segment.version(),
        })
    }
}

fn summary(
    limits: &ModelLimits,
    mut notes: Vec<String>,
    path: &PathCost,
    tool_tokens: u64,
    tools: usize,
    suffix: &Cost,
    reserved: u64,
) -> BudgetSummary {
    let overhead = limits
        .text
        .per_request
        .saturating_add(path.envelope)
        .saturating_add(suffix.envelope);
    let text = path.text.saturating_add(suffix.text);
    let image = path.image.saturating_add(suffix.image);
    let input = overhead
        .saturating_add(text)
        .saturating_add(image)
        .saturating_add(tool_tokens);
    let total = input.saturating_add(reserved);
    let (over_tokens, fits) = budget::fit_status(total, limits.context);
    if total == u64::MAX {
        notes.push("estimated token total saturated at u64::MAX; request fails closed".to_owned());
    }
    BudgetSummary {
        limits: limits.clone(),
        framing_tokens: limits.text.per_request,
        prefix_tokens: path.prefix_tokens,
        branch_tokens: path.tokens.saturating_sub(path.prefix_tokens),
        suffix_tokens: suffix.tokens,
        tool_tokens,
        output_reserve: reserved,
        text_tokens: text,
        image_tokens: image,
        overhead_tokens: overhead,
        input_tokens: input,
        reserved_output: reserved,
        total_tokens: total,
        limit: limits.context,
        over_tokens,
        fits,
        prefix_items: path.prefix_units,
        branch_items: path.units.saturating_sub(path.prefix_units),
        path_items: path.units,
        suffix_blocks: suffix.units,
        tools,
        segments: path.segments.clone(),
        notes,
    }
}

/// A full recomputation of the same request, as the control for the
/// incremental budget.
///
/// It walks every item of every included segment, rebuilds the budget shapes
/// and calls [`budget::estimate`]. It applies the same authorization and the
/// same degradation rules, and it never fails: the caller reads `report.fits`.
#[derive(Debug)]
pub struct FullEstimate {
    pub report: BudgetReport,
    pub degradations: Vec<Degradation>,
    pub excluded: Vec<Excluded>,
}

pub fn recompute_full(parts: &Parts<'_>, suffix: &[SuffixBlock<'_>]) -> FullEstimate {
    let (limits, _) = parts.limits.sanitized();
    let selection = select(parts.items, parts.tools, parts.reader);
    let anchor = effective_anchor(parts.anchor, &selection.included);

    let path: Vec<BudgetSegment> = selection
        .items
        .iter()
        .map(|segment| {
            BudgetSegment::new(
                segment.version(),
                parse_fragment(segment.fragment())
                    .iter()
                    .map(item_of)
                    .collect(),
            )
        })
        .collect();
    let tools: Vec<ToolShape> = if parts.send_tools {
        selection
            .tools
            .map(|tools| {
                parse_fragment(tools.fragment())
                    .into_iter()
                    .map(ToolShape::raw)
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let shape = |blocks: &[&SuffixBlock<'_>]| RequestShape {
        path: path.clone(),
        anchor,
        suffix: blocks.iter().map(|block| block.budget_part()).collect(),
        tools: tools.clone(),
        max_output: parts.max_output.map(u64::from),
    };

    let all: Vec<&SuffixBlock<'_>> = suffix.iter().collect();
    let first = budget::estimate(&shape(&all), &limits);
    let fixed = first
        .total_tokens
        .saturating_sub(first.section(SectionKind::Suffix));
    let (kept, degradations) = plan_suffix(suffix, &parts.rules, &limits, fixed);
    let report = if kept.len() == suffix.len() {
        first
    } else {
        budget::estimate(&shape(&kept), &limits)
    };
    FullEstimate {
        report,
        degradations,
        excluded: selection.excluded,
    }
}

/// The reference implementation: every segment is cloned and serialized again
/// on every round.
///
/// Tests compare the cached assembly against it byte for byte, and
/// `examples/bench_assembly.rs` times it. It is deliberately simple and is not
/// meant for a host.
#[doc(hidden)]
pub mod naive {
    use super::{
        AssembledRequest, AssemblyError, BudgetSummary, Candidate, DegradeRules, ExcludeReason,
        Excluded, Frame, Parts, Readable, SegmentKind, SuffixBlock, effective_anchor, item_of,
        plan_suffix, select, write_body,
    };
    use crate::budget::{
        self, ModelLimits, RequestShape, SectionKind, Segment as BudgetSegment, ToolShape,
    };
    use serde_json::Value;

    /// One segment of the naive path: the values a host holds before anything
    /// is cached.
    #[derive(Clone, Copy, Debug)]
    pub struct NaiveSegment<'a> {
        pub kind: SegmentKind,
        pub version: u64,
        pub readers: Readable,
        pub values: &'a [Value],
    }

    impl Candidate for NaiveSegment<'_> {
        fn kind(&self) -> SegmentKind {
            self.kind
        }

        fn version(&self) -> u64 {
            self.version
        }

        fn readers(&self) -> Readable {
            self.readers
        }
    }

    /// The parts of a naive assembly. `segments` holds every piece in wire
    /// order; the first tool segment is the catalog.
    #[derive(Clone, Copy, Debug)]
    pub struct NaiveParts<'a> {
        pub model: &'a str,
        pub effort: Option<&'a str>,
        pub max_output: Option<u32>,
        pub tool_choice: Option<&'a str>,
        /// Whether the provider carries `tools` and `tool_choice`.
        pub send_tools: bool,
        pub segments: &'a [NaiveSegment<'a>],
        pub anchor: Option<usize>,
        pub limits: &'a ModelLimits,
        pub reader: u32,
        pub rules: DegradeRules,
    }

    impl<'a> NaiveParts<'a> {
        /// The same request as cached [`Parts`], without the caching.
        pub fn from_parts(parts: &Parts<'a>, segments: &'a [NaiveSegment<'a>]) -> Self {
            Self {
                model: parts.model,
                effort: parts.effort,
                max_output: parts.max_output,
                tool_choice: parts.tool_choice,
                send_tools: parts.send_tools,
                segments,
                anchor: parts.anchor,
                limits: parts.limits,
                reader: parts.reader,
                rules: parts.rules,
            }
        }
    }

    /// Assemble one request the direct way.
    ///
    /// Every value of every segment is cloned and serialized again, and the
    /// whole request is estimated from scratch with [`budget::estimate`].
    pub fn assemble_naive(
        parts: &NaiveParts<'_>,
        suffix: &[SuffixBlock<'_>],
    ) -> Result<AssembledRequest, AssemblyError> {
        let (limits, notes) = parts.limits.sanitized();

        // The naive path holds one mixed list; the shared selection wants items
        // and the catalog apart.
        let mut item_segments: Vec<NaiveSegment<'_>> = Vec::new();
        let mut tool_segment: Option<NaiveSegment<'_>> = None;
        let mut extras: Vec<Excluded> = Vec::new();
        for segment in parts.segments {
            if segment.kind == SegmentKind::Tools {
                match tool_segment {
                    None => tool_segment = Some(*segment),
                    Some(_) => extras.push(Excluded {
                        kind: segment.kind,
                        version: segment.version,
                        reason: ExcludeReason::WrongKind {
                            expected: SegmentKind::Tools,
                        },
                    }),
                }
            } else {
                item_segments.push(*segment);
            }
        }
        let selection = select(&item_segments, tool_segment.as_ref(), parts.reader);
        let anchor = effective_anchor(parts.anchor, &selection.included);
        let item_count = selection.items.len();
        let tools_segment = if parts.send_tools {
            selection.tools
        } else {
            None
        };

        // Clone every value of every segment and serialize it again.
        let mut item_fragments: Vec<String> = Vec::with_capacity(item_count);
        let mut path: Vec<BudgetSegment> = Vec::with_capacity(item_count);
        for segment in &selection.items {
            let cloned: Vec<Value> = segment.values.to_vec();
            let mut fragment = String::new();
            for (index, value) in cloned.iter().enumerate() {
                if index > 0 {
                    fragment.push(',');
                }
                fragment.push_str(&value.to_string());
            }
            item_fragments.push(fragment);
            path.push(BudgetSegment::new(
                segment.version,
                cloned.iter().map(item_of).collect(),
            ));
        }
        let mut tool_fragments: Vec<String> = Vec::new();
        let mut tools: Vec<ToolShape> = Vec::new();
        if let Some(segment) = tools_segment {
            let cloned: Vec<Value> = segment.values.to_vec();
            let mut fragment = String::new();
            for (index, value) in cloned.iter().enumerate() {
                if index > 0 {
                    fragment.push(',');
                }
                fragment.push_str(&value.to_string());
            }
            tool_fragments.push(fragment);
            tools = cloned.into_iter().map(ToolShape::raw).collect();
        }

        let shape = |blocks: &[&SuffixBlock<'_>]| RequestShape {
            path: path.clone(),
            anchor,
            suffix: blocks.iter().map(|block| block.budget_part()).collect(),
            tools: tools.clone(),
            max_output: parts.max_output.map(u64::from),
        };
        let all: Vec<&SuffixBlock<'_>> = suffix.iter().collect();
        let first = budget::estimate(&shape(&all), &limits);
        let fixed = first
            .total_tokens
            .saturating_sub(first.section(SectionKind::Suffix));
        let (kept, degradations) = plan_suffix(suffix, &parts.rules, &limits, fixed);
        let report = if kept.len() == suffix.len() {
            first
        } else {
            budget::estimate(&shape(&kept), &limits)
        };
        let mut summary = BudgetSummary::from_report(&report);
        let mut all_notes = notes;
        all_notes.append(&mut summary.notes);
        summary.notes = all_notes;

        // A segment that holds no value contributes nothing to the body. The
        // capacity is the number of segments: a filtered iterator would lose
        // its size hint and grow the vector twice.
        let mut item_refs: Vec<&str> = Vec::with_capacity(item_count);
        for fragment in &item_fragments {
            if !fragment.is_empty() {
                item_refs.push(fragment.as_str());
            }
        }
        let empty_segments = item_count - item_refs.len();
        if item_refs.is_empty() && kept.is_empty() {
            return Err(AssemblyError::Empty);
        }
        if !summary.fits {
            return Err(AssemblyError::OverBudget {
                over_by: summary.over_tokens,
                fixed_tokens: summary.fixed_tokens(),
                reason: format!(
                    "the request needs {} tokens and the window holds {}; {} token(s) over",
                    summary.total_tokens, summary.limit, summary.over_tokens
                ),
            });
        }

        let tool_refs: Vec<&str> = tool_fragments.iter().map(String::as_str).collect();
        let mut bytes = Vec::with_capacity(
            item_refs
                .iter()
                .map(|f| f.len())
                .sum::<usize>()
                .saturating_add(tool_refs.iter().map(|f| f.len()).sum::<usize>())
                .saturating_add(kept.iter().map(|b| b.byte_len()).sum::<usize>())
                .saturating_add(256),
        );
        let written = write_body(
            &mut bytes,
            &Frame {
                model: parts.model,
                effort: parts.effort,
                max_output: parts.max_output,
                tool_choice: parts.tool_choice,
                send_tools: parts.send_tools,
            },
            &item_refs,
            &tool_refs,
            &kept,
        );
        let mut excluded = selection.excluded;
        excluded.extend(extras);

        Ok(AssembledRequest {
            bytes,
            copied_bytes: written.body,
            suffix_bytes: written.suffix,
            budget: summary,
            degraded: !degradations.is_empty(),
            degradations,
            excluded,
            item_segments: item_refs.len(),
            empty_segments,
            tools: tools.len(),
            suffix_blocks: kept.len(),
        })
    }
}

/// Where the queue runs a job the submitting thread must not run.
pub trait AssemblyExecutor: Send + Sync + 'static {
    /// Run `job` exactly once, on a thread that is not the host thread.
    ///
    /// An executor that drops the job without running it does not leak the
    /// accounting: the job reports [`AssemblyError::WorkerFailed`] and its
    /// bytes are charged back.
    fn execute(&self, job: Box<dyn FnOnce() + Send + 'static>);
}

impl<F> AssemblyExecutor for F
where
    F: Fn(Box<dyn FnOnce() + Send + 'static>) + Send + Sync + 'static,
{
    fn execute(&self, job: Box<dyn FnOnce() + Send + 'static>) {
        (self)(job)
    }
}

/// Which lane a job travels in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Lane {
    /// At most [`QueueConfig::small_bytes`]: assembled on the submitting
    /// thread unless [`QueueConfig::inline_small`] is off.
    Small,
    /// More than [`QueueConfig::small_bytes`]: always handed to the executor.
    Large,
}

/// The bounds of one queue.
///
/// **Fairness, and when it holds.** A large request never takes the bytes
/// reserved for small ones, and never occupies more than
/// [`max_large_inflight`](Self::max_large_inflight) slots. A small request is
/// therefore never *refused* behind a large one: it is admitted while the large
/// lane is busy. Whether it is also *finished* without waiting for the large
/// one depends on who runs it:
///
/// * `inline_small: true` (the default) — a small request is assembled on the
///   submitting thread, so it completes while the large job is still running.
///   This is the configuration the fairness test covers.
/// * `inline_small: false` — a small request goes to the executor like any
///   other. It is admitted, but it completes only when the executor has a free
///   worker; with a single worker held by a large job it waits. A host that
///   turns `inline_small` off and still wants the guarantee has to give the
///   executor at least two workers.
///
/// A large request that does not fit its lane is refused outright; nothing
/// waits silently behind a job that may take milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueConfig {
    /// Bytes in flight at once, both lanes together.
    pub max_inflight_bytes: u64,
    /// Bytes of that budget only small jobs may charge.
    pub reserved_small_bytes: u64,
    /// A job of at most this many bytes is small.
    pub small_bytes: u64,
    /// Large jobs in flight at once.
    pub max_large_inflight: usize,
    /// Small jobs in flight at once.
    pub max_small_inflight: usize,
    /// Assemble small jobs on the submitting thread. A host that wants its
    /// thread to do nothing but submit and collect turns this off, and every
    /// job goes to the executor.
    pub inline_small: bool,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            max_inflight_bytes: 8 * 1024 * 1024,
            reserved_small_bytes: 1024 * 1024,
            small_bytes: 64 * 1024,
            max_large_inflight: 1,
            max_small_inflight: 64,
            inline_small: true,
        }
    }
}

impl QueueConfig {
    /// The configuration with unusable bounds clamped.
    pub fn sanitized(self) -> Self {
        let mut out = self;
        if out.max_inflight_bytes == 0 {
            out.max_inflight_bytes = 1;
        }
        out.reserved_small_bytes = out.reserved_small_bytes.min(out.max_inflight_bytes);
        out.small_bytes = out.small_bytes.min(out.max_inflight_bytes);
        if out.max_large_inflight == 0 {
            out.max_large_inflight = 1;
        }
        if out.max_small_inflight == 0 {
            out.max_small_inflight = 1;
        }
        out
    }

    /// The byte budget a job of this lane may charge.
    pub fn lane_bytes(&self, lane: Lane) -> u64 {
        match lane {
            Lane::Small => self.max_inflight_bytes,
            Lane::Large => self
                .max_inflight_bytes
                .saturating_sub(self.reserved_small_bytes),
        }
    }

    /// The lane a job of this size travels in.
    pub fn lane_of(&self, bytes: u64) -> Lane {
        if bytes > self.small_bytes {
            Lane::Large
        } else {
            Lane::Small
        }
    }
}

/// Why a job was refused. Every variant is an explicit refusal: nothing is
/// queued behind a job that may take milliseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueError {
    /// The job alone is larger than everything its lane may ever charge.
    TooLarge { bytes: u64, limit: u64, lane: Lane },
    /// Charging the job would exceed the in-flight bytes of its lane.
    BytesExhausted {
        bytes: u64,
        inflight: u64,
        limit: u64,
        lane: Lane,
    },
    /// The lane already holds as many jobs as it may.
    LaneBusy {
        lane: Lane,
        inflight: usize,
        limit: usize,
    },
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { bytes, limit, lane } => write!(
                f,
                "a {lane:?} job of {bytes} bytes exceeds the {limit} bytes its lane may charge"
            ),
            Self::BytesExhausted {
                bytes,
                inflight,
                limit,
                lane,
            } => write!(
                f,
                "a {lane:?} job of {bytes} bytes does not fit: {inflight} of {limit} bytes are in flight"
            ),
            Self::LaneBusy {
                lane,
                inflight,
                limit,
            } => write!(f, "the {lane:?} lane holds {inflight} of {limit} jobs"),
        }
    }
}

impl std::error::Error for QueueError {}

/// One assembly job: what it costs in flight and what it produces.
pub struct AssemblyJob {
    /// Bytes the queue charges while the job is in flight. An estimate of the
    /// assembled body, for example [`Parts::estimated_bytes`], or a strict
    /// bound, [`Parts::max_bytes`]. The queue charges what the caller says and
    /// does not check it against the body.
    pub bytes: u64,
    /// The work. It runs on the submitting thread only for a small job with
    /// [`QueueConfig::inline_small`] on.
    pub work: Box<dyn FnOnce() -> Result<AssembledRequest, AssemblyError> + Send + 'static>,
}

impl AssemblyJob {
    pub fn new(
        bytes: u64,
        work: impl FnOnce() -> Result<AssembledRequest, AssemblyError> + Send + 'static,
    ) -> Self {
        Self {
            bytes,
            work: Box::new(work),
        }
    }
}

impl std::fmt::Debug for AssemblyJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssemblyJob")
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

/// What the queue did, for a host that reports its own backpressure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueStats {
    pub submitted: u64,
    pub rejected: u64,
    pub finished: u64,
    pub abandoned: u64,
    pub inflight_bytes: u64,
    pub inflight_jobs: usize,
    pub large_inflight: usize,
    pub small_inflight: usize,
}

#[derive(Debug, Default)]
struct Ledger {
    inflight_bytes: u64,
    large_jobs: usize,
    small_jobs: usize,
    submitted: u64,
    rejected: u64,
    finished: u64,
    abandoned: u64,
}

#[derive(Default)]
struct Slot {
    result: Option<Result<AssembledRequest, AssemblyError>>,
    abandoned: bool,
    /// The result was taken; dropping the ticket afterwards abandons nothing.
    taken: bool,
}

struct JobState {
    id: u64,
    bytes: u64,
    lane: Lane,
    slot: Mutex<Slot>,
    ready: Condvar,
    released: AtomicBool,
    inner: Weak<Inner>,
}

impl Drop for JobState {
    /// The last reference to a job is gone — ticket dropped, worker finished or
    /// the executor never ran the job — so whatever is still charged goes back.
    fn drop(&mut self) {
        self.release();
    }
}

impl JobState {
    fn finish(&self, result: Result<AssembledRequest, AssemblyError>) {
        let abandoned = {
            let mut slot = self.lock();
            if slot.abandoned {
                true
            } else {
                slot.result = Some(result);
                false
            }
        };
        if abandoned {
            self.release();
        } else {
            self.ready.notify_all();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_ready(&self) -> bool {
        self.lock().result.is_some()
    }

    /// Charge the job's bytes back exactly once.
    fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let mut ledger = inner.lock();
        ledger.inflight_bytes = ledger.inflight_bytes.saturating_sub(self.bytes);
        match self.lane {
            Lane::Large => ledger.large_jobs = ledger.large_jobs.saturating_sub(1),
            Lane::Small => ledger.small_jobs = ledger.small_jobs.saturating_sub(1),
        }
        ledger.finished += 1;
    }
}

/// The work of one job, wrapped so that a job which never runs, or whose work
/// panics, still reports a result and charges its bytes back.
struct Job {
    state: Arc<JobState>,
    work: Option<Box<dyn FnOnce() -> Result<AssembledRequest, AssemblyError> + Send + 'static>>,
    started: bool,
}

impl Job {
    fn run(mut self) {
        self.started = true;
        let Some(work) = self.work.take() else {
            return;
        };
        // A panic in the work is a failed job, not a hole in the accounting:
        // the ticket becomes ready with the reason.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        self.state.finish(result.unwrap_or_else(|_| {
            Err(AssemblyError::WorkerFailed {
                reason: "the assembly job panicked".to_owned(),
            })
        }));
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if !self.started {
            self.state.finish(Err(AssemblyError::WorkerFailed {
                reason: "the executor dropped the job without running it".to_owned(),
            }));
        }
    }
}

struct Inner {
    config: QueueConfig,
    executor: Arc<dyn AssemblyExecutor>,
    ledger: Mutex<Ledger>,
    next_id: AtomicU64,
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A bounded queue that keeps large assembly off the host thread.
///
/// The host submits a job and gets a [`Ticket`]; it polls the ticket and takes
/// the result when it is ready. The bytes of every admitted job are charged
/// until the job is done with them: its result is taken, its ticket is dropped
/// or cancelled, or — when a job never ran or its work panicked — the job
/// itself reports [`AssemblyError::WorkerFailed`] and charges them back.
pub struct AssemblyQueue {
    inner: Arc<Inner>,
}

impl AssemblyQueue {
    /// A queue with these bounds that runs large jobs on `executor`.
    pub fn new(config: QueueConfig, executor: impl AssemblyExecutor) -> Self {
        Self {
            inner: Arc::new(Inner {
                config: config.sanitized(),
                executor: Arc::new(executor),
                ledger: Mutex::new(Ledger::default()),
                next_id: AtomicU64::new(1),
            }),
        }
    }

    /// The bounds this queue runs with.
    pub fn config(&self) -> QueueConfig {
        self.inner.config
    }

    /// Bytes in flight right now.
    pub fn inflight_bytes(&self) -> u64 {
        self.inner.lock().inflight_bytes
    }

    /// Jobs in flight right now.
    pub fn inflight_jobs(&self) -> usize {
        let ledger = self.inner.lock();
        ledger.large_jobs + ledger.small_jobs
    }

    /// A snapshot of the counters.
    pub fn stats(&self) -> QueueStats {
        let ledger = self.inner.lock();
        QueueStats {
            submitted: ledger.submitted,
            rejected: ledger.rejected,
            finished: ledger.finished,
            abandoned: ledger.abandoned,
            inflight_bytes: ledger.inflight_bytes,
            inflight_jobs: ledger.large_jobs + ledger.small_jobs,
            large_inflight: ledger.large_jobs,
            small_inflight: ledger.small_jobs,
        }
    }

    /// Admit one job, or refuse it with the reason.
    ///
    /// The admission itself is cheap: it charges the bytes and hands the work
    /// to the executor, or — for a small job with `inline_small` on — runs it
    /// before returning.
    pub fn submit(&self, job: AssemblyJob) -> Result<Ticket, QueueError> {
        let config = self.inner.config;
        let lane = config.lane_of(job.bytes);
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);

        {
            let mut ledger = self.inner.lock();
            let limit = config.lane_bytes(lane);
            let jobs = match lane {
                Lane::Large => ledger.large_jobs,
                Lane::Small => ledger.small_jobs,
            };
            let job_limit = match lane {
                Lane::Large => config.max_large_inflight,
                Lane::Small => config.max_small_inflight,
            };
            if job.bytes > limit {
                ledger.rejected += 1;
                return Err(QueueError::TooLarge {
                    bytes: job.bytes,
                    limit,
                    lane,
                });
            }
            if jobs >= job_limit {
                ledger.rejected += 1;
                return Err(QueueError::LaneBusy {
                    lane,
                    inflight: jobs,
                    limit: job_limit,
                });
            }
            if ledger.inflight_bytes.saturating_add(job.bytes) > limit {
                ledger.rejected += 1;
                return Err(QueueError::BytesExhausted {
                    bytes: job.bytes,
                    inflight: ledger.inflight_bytes,
                    limit,
                    lane,
                });
            }
            ledger.inflight_bytes = ledger.inflight_bytes.saturating_add(job.bytes);
            match lane {
                Lane::Large => ledger.large_jobs += 1,
                Lane::Small => ledger.small_jobs += 1,
            }
            ledger.submitted += 1;
        }

        let state = Arc::new(JobState {
            id,
            bytes: job.bytes,
            lane,
            slot: Mutex::new(Slot::default()),
            ready: Condvar::new(),
            released: AtomicBool::new(false),
            inner: Arc::downgrade(&self.inner),
        });
        let ticket = Ticket {
            state: state.clone(),
            inner: self.inner.clone(),
        };
        let work = Job {
            state: state.clone(),
            work: Some(job.work),
            started: false,
        };
        if lane == Lane::Small && config.inline_small {
            work.run();
        } else {
            self.inner.executor.execute(Box::new(move || work.run()));
        }
        Ok(ticket)
    }
}

impl std::fmt::Debug for AssemblyQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssemblyQueue")
            .field("config", &self.inner.config)
            .field("stats", &self.stats())
            .finish()
    }
}

/// The handle of one admitted job.
///
/// Dropping the ticket abandons the job: its bytes are charged back at once
/// when the result is already there, and when the worker finishes otherwise.
pub struct Ticket {
    state: Arc<JobState>,
    inner: Arc<Inner>,
}

impl Ticket {
    /// The id the queue gave this job.
    pub fn id(&self) -> u64 {
        self.state.id
    }

    /// Bytes charged for this job.
    pub fn bytes(&self) -> u64 {
        self.state.bytes
    }

    /// The lane this job travels in.
    pub fn lane(&self) -> Lane {
        self.state.lane
    }

    /// Whether the result is there.
    pub fn is_ready(&self) -> bool {
        self.state.is_ready()
    }

    /// Take the result if it is there. The bytes are charged back when it is.
    pub fn try_take(&self) -> Option<Result<AssembledRequest, AssemblyError>> {
        let taken = {
            let mut slot = self.state.lock();
            let result = slot.result.take();
            if result.is_some() {
                slot.taken = true;
            }
            result
        };
        if taken.is_some() {
            self.state.release();
        }
        taken
    }

    /// Block until the result is there or `timeout` runs out. Returns whether
    /// it is there.
    ///
    /// For tests and for callers that are not the host thread: the host polls
    /// with [`Ticket::try_take`] instead.
    pub fn wait_ready(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut slot = self.state.lock();
        while slot.result.is_none() {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .state
                .ready
                .wait_timeout(slot, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            slot = guard;
        }
        true
    }

    /// Abandon the job. Returns whether its result had already arrived.
    ///
    /// A ticket whose result was taken abandons nothing; one that is dropped
    /// or cancelled before that counts as one abandoned job.
    pub fn cancel(&self) -> bool {
        let (ready, result, count) = {
            let mut slot = self.state.lock();
            let first = !slot.abandoned;
            slot.abandoned = true;
            let ready = slot.result.is_some();
            (ready, slot.result.take(), first && !slot.taken)
        };
        drop(result);
        if ready {
            self.state.release();
        }
        self.state.ready.notify_all();
        if count {
            let mut ledger = self.inner.lock();
            ledger.abandoned += 1;
        }
        ready
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl std::fmt::Debug for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ticket")
            .field("id", &self.state.id)
            .field("bytes", &self.state.bytes)
            .field("lane", &self.state.lane)
            .field("ready", &self.state.is_ready())
            .finish()
    }
}

#[test]
fn replay_cost_and_parts_agree_on_capture_detail() {
    let limits = ModelLimits::deepseek();
    for (hint, expected) in [("low", Detail::Low), ("high", Detail::High), ("unknown", Detail::High)] {
        let message = serde_json::json!({"role":"user", "content":[
            {"type":"input_image","image_url":"a","detail":hint}
        ]});
        let shape = ImageShape::new(u32::MAX, u32::MAX, expected);
        assert_eq!(item_cost(&message, &limits).1, limits.image_tokens(&shape));
        assert_eq!(item_parts(&message), vec![BudgetPart::Image(shape)]);
    }
}

#[test]
fn trim_images_meets_the_budget_beyond_4096_unpinned_images() {
    let urls: Vec<String> = (0..5000).map(|index| format!("data:image/png;base64,{index}")).collect();
    let owned: Vec<SuffixBlock<'_>> = urls
        .iter()
        .map(|url| SuffixBlock::Image { url: url.as_str(), width: 1, height: 1, pinned: false })
        .collect();
    let mut blocks: Vec<&SuffixBlock<'_>> = owned.iter().collect();
    assert!(trim_images(&mut blocks, 1, |_| 1));
    assert_eq!(blocks.len(), 1, "the one-image budget is met, not stopped at 4096 removals");
    assert!(matches!(blocks[0], SuffixBlock::Image { url, .. } if *url == urls[4999]));

    let pinned_owned: Vec<SuffixBlock<'_>> = urls[..2]
        .iter()
        .map(|url| SuffixBlock::Image { url: url.as_str(), width: 1, height: 1, pinned: true })
        .collect();
    let mut pinned: Vec<&SuffixBlock<'_>> = pinned_owned.iter().collect();
    assert!(!trim_images(&mut pinned, 1, |_| 1));
    assert_eq!(pinned.len(), 2, "pinned images are never dropped");
}

#[test]
fn trim_images_uses_bounded_measure_passes() {
    let urls: Vec<String> = (0..5000)
        .map(|index| format!("data:image/png;base64,{index}"))
        .collect();
    let owned: Vec<SuffixBlock<'_>> = urls
        .iter()
        .map(|url| SuffixBlock::Image {
            url: url.as_str(),
            width: 1,
            height: 1,
            pinned: false,
        })
        .collect();
    let mut blocks: Vec<&SuffixBlock<'_>> = owned.iter().collect();
    let calls = std::cell::Cell::new(0usize);
    let measure = |block: &SuffixBlock<'_>| {
        calls.set(calls.get() + 1);
        u64::from(block.is_image())
    };
    assert!(trim_images(&mut blocks, 1, measure));
    assert_eq!(blocks.len(), 1);
    assert!(matches!(blocks[0], SuffixBlock::Image { url, .. } if *url == urls[4999]));
    assert!(
        calls.get() <= 2,
        "measure passes must be bounded, not one per removed image: {} calls for 5000 images",
        calls.get()
    );

    // The oldest pinned image stays while the newest unpinned image fills the
    // remaining budget; no pinned image is blamed for the trim.
    let mixed_owned: Vec<SuffixBlock<'_>> = std::iter::once(SuffixBlock::Image {
        url: urls[0].as_str(),
        width: 1,
        height: 1,
        pinned: true,
    })
    .chain(urls[1..].iter().map(|url| SuffixBlock::Image {
        url: url.as_str(),
        width: 1,
        height: 1,
        pinned: false,
    }))
    .collect();
    let mut mixed: Vec<&SuffixBlock<'_>> = mixed_owned.iter().collect();
    let mixed_calls = std::cell::Cell::new(0usize);
    let measure_mixed = |block: &SuffixBlock<'_>| {
        mixed_calls.set(mixed_calls.get() + 1);
        u64::from(block.is_image())
    };
    assert!(trim_images(&mut mixed, 2, measure_mixed));
    assert_eq!(mixed.len(), 2);
    assert!(
        matches!(mixed[0], SuffixBlock::Image { url, pinned: true, .. } if *url == urls[0]),
        "the oldest pinned image survives"
    );
    assert!(
        matches!(mixed[1], SuffixBlock::Image { url, pinned: false, .. } if *url == urls[4999]),
        "the newest unpinned image survives"
    );
    assert!(
        mixed_calls.get() <= 3,
        "one pinned measure plus newest unpinned images until the budget fills: {} calls",
        mixed_calls.get()
    );

    let pinned_owned: Vec<SuffixBlock<'_>> = urls[..2]
        .iter()
        .map(|url| SuffixBlock::Image {
            url: url.as_str(),
            width: 1,
            height: 1,
            pinned: true,
        })
        .collect();
    let mut pinned: Vec<&SuffixBlock<'_>> = pinned_owned.iter().collect();
    let pinned_calls = std::cell::Cell::new(0usize);
    let measure_pinned = |block: &SuffixBlock<'_>| {
        pinned_calls.set(pinned_calls.get() + 1);
        u64::from(block.is_image())
    };
    assert!(!trim_images(&mut pinned, 1, measure_pinned));
    assert_eq!(
        pinned_calls.get(),
        2,
        "only each pinned image is measured once"
    );
    assert_eq!(pinned.len(), 2, "pinned images are never dropped");
}

#[test]
fn trim_images_handles_pinned_limits_middle_pins_and_empty_lists() {
    let no_images_owned = [SuffixBlock::Text {
        text: "keep",
        pinned: false,
    }];
    let mut no_images: Vec<&SuffixBlock<'_>> = no_images_owned.iter().collect();
    let no_image_calls = std::cell::Cell::new(0usize);
    let measure_no_images = |block: &SuffixBlock<'_>| {
        no_image_calls.set(no_image_calls.get() + 1);
        u64::from(block.is_image())
    };
    assert!(trim_images(&mut no_images, 0, measure_no_images));
    assert_eq!(no_images.len(), 1);
    assert_eq!(
        no_image_calls.get(),
        0,
        "non-image suffix blocks need no image measure"
    );
    let mut empty: Vec<&SuffixBlock<'_>> = Vec::new();
    let empty_calls = std::cell::Cell::new(0usize);
    let measure_empty = |block: &SuffixBlock<'_>| {
        empty_calls.set(empty_calls.get() + 1);
        u64::from(block.is_image())
    };
    assert!(trim_images(&mut empty, 0, measure_empty));
    assert!(empty.is_empty());
    assert_eq!(empty_calls.get(), 0);

    // All pinned images stay when they exactly meet or stay under the limit.
    let limit_urls = ["pin-a", "pin-b"];
    let limit_owned = [
        SuffixBlock::Image {
            url: limit_urls[0],
            width: 1,
            height: 1,
            pinned: true,
        },
        SuffixBlock::Image {
            url: limit_urls[1],
            width: 1,
            height: 1,
            pinned: true,
        },
    ];
    let mut at_limit: Vec<&SuffixBlock<'_>> = limit_owned.iter().collect();
    let at_limit_calls = std::cell::Cell::new(0usize);
    let measure_at_limit = |block: &SuffixBlock<'_>| {
        at_limit_calls.set(at_limit_calls.get() + 1);
        u64::from(block.is_image())
    };
    assert!(trim_images(&mut at_limit, 2, measure_at_limit));
    assert_eq!(at_limit.len(), 2, "pinned images exactly at the limit stay");
    assert_eq!(at_limit_calls.get(), 2);
    let under_owned = [SuffixBlock::Image {
        url: "pin",
        width: 1,
        height: 1,
        pinned: true,
    }];
    let mut under: Vec<&SuffixBlock<'_>> = under_owned.iter().collect();
    assert!(trim_images(&mut under, 2, |_| 1));
    assert_eq!(under.len(), 1, "pinned images under the limit stay");

    // Pinned in the middle: keep the pinned image and the newest unpinned image.
    let middle_urls = ["a", "b", "c"];
    let middle_owned = [
        SuffixBlock::Image {
            url: middle_urls[0],
            width: 1,
            height: 1,
            pinned: false,
        },
        SuffixBlock::Image {
            url: middle_urls[1],
            width: 1,
            height: 1,
            pinned: true,
        },
        SuffixBlock::Image {
            url: middle_urls[2],
            width: 1,
            height: 1,
            pinned: false,
        },
    ];
    let mut middle: Vec<&SuffixBlock<'_>> = middle_owned.iter().collect();
    let middle_calls = std::cell::Cell::new(0usize);
    let measure_middle = |block: &SuffixBlock<'_>| {
        middle_calls.set(middle_calls.get() + 1);
        u64::from(block.is_image())
    };
    assert!(trim_images(&mut middle, 2, measure_middle));
    assert_eq!(middle.len(), 2);
    assert!(
        matches!(middle[0], SuffixBlock::Image { url, pinned: true, .. } if *url == middle_urls[1])
    );
    assert!(
        matches!(middle[1], SuffixBlock::Image { url, pinned: false, .. } if *url == middle_urls[2])
    );
    assert_eq!(
        middle_calls.get(),
        3,
        "one pinned plus both unpinned images scanned"
    );

    // A pinned middle image alone over budget keeps every pinned image and fails closed.
    let mut pinned_only: Vec<&SuffixBlock<'_>> = middle_owned.iter().collect();
    assert!(!trim_images(&mut pinned_only, 0, |_| 1));
    assert_eq!(pinned_only.len(), 1);
    assert!(
        matches!(pinned_only[0], SuffixBlock::Image { url, pinned: true, .. } if *url == middle_urls[1])
    );
}

#[test]
fn trim_images_uses_checked_measure_sums() {
    let cost = |block: &SuffixBlock<'_>| match block {
        SuffixBlock::Image { url, .. } if *url == "max" => u64::MAX,
        SuffixBlock::Image { .. } => 1,
        SuffixBlock::Text { .. } => 0,
    };

    // Adding the oldest unpinned u64::MAX image overflows; it is dropped, newest survives.
    let overflow_owned = [
        SuffixBlock::Image {
            url: "max",
            width: 1,
            height: 1,
            pinned: false,
        },
        SuffixBlock::Image {
            url: "newest",
            width: 1,
            height: 1,
            pinned: false,
        },
    ];
    let mut overflow: Vec<&SuffixBlock<'_>> = overflow_owned.iter().collect();
    assert!(trim_images(&mut overflow, u64::MAX, cost));
    assert_eq!(overflow.len(), 1);
    assert!(matches!(overflow[0], SuffixBlock::Image { url, .. } if *url == "newest"));

    // A single unpinned image exactly at u64::MAX still fits without overflowing.
    let exact_owned = [SuffixBlock::Image {
        url: "max",
        width: 1,
        height: 1,
        pinned: false,
    }];
    let mut exact: Vec<&SuffixBlock<'_>> = exact_owned.iter().collect();
    assert!(trim_images(&mut exact, u64::MAX, cost));
    assert_eq!(exact.len(), 1);

    // Two pinned u64::MAX images overflow the pinned sum: keep them and fail closed.
    let pinned_overflow_owned = [
        SuffixBlock::Image {
            url: "max",
            width: 1,
            height: 1,
            pinned: true,
        },
        SuffixBlock::Image {
            url: "max",
            width: 1,
            height: 1,
            pinned: true,
        },
    ];
    let mut pinned_overflow: Vec<&SuffixBlock<'_>> = pinned_overflow_owned.iter().collect();
    assert!(!trim_images(&mut pinned_overflow, u64::MAX, cost));
    assert_eq!(pinned_overflow.len(), 2);

    // Pinned at u64::MAX plus an unpinned image overflows; only the unpinned image goes.
    let pinned_plus_owned = [
        SuffixBlock::Image {
            url: "max",
            width: 1,
            height: 1,
            pinned: true,
        },
        SuffixBlock::Image {
            url: "newest",
            width: 1,
            height: 1,
            pinned: false,
        },
    ];
    let mut pinned_plus: Vec<&SuffixBlock<'_>> = pinned_plus_owned.iter().collect();
    assert!(trim_images(&mut pinned_plus, u64::MAX, cost));
    assert_eq!(pinned_plus.len(), 1);
    assert!(
        matches!(pinned_plus[0], SuffixBlock::Image { url, pinned: true, .. } if *url == "max")
    );
}
