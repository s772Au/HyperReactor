//! Input assembly of a model round.
//!
//! A round sends the immutable checkpoint prefix the kernel already holds plus
//! an ordered suffix built from the configuration snapshot: text blocks, the
//! capture blocks the host prepared, timing, tool menus, action receipts, SQL
//! results and program output. The tool catalog and the model parameters come
//! from the same snapshot. Nothing here captures, encodes or waits: a block
//! that is not ready is reported, never invented.
//!
//! Budget rules (`docs/BUDGET.md`): the request is estimated before it is
//! sent. A request over its window is never trimmed silently. Compaction that
//! would edit the committed history needs an authorization this round does not
//! hold, so it is planned and reported, never executed; what the host may do
//! is degrade its own suffix — drop the oldest unpinned images, then cut the
//! oldest blocks by cumulative cost — and say so. A request that still does
//! not fit is refused with the reason.
//!
//! Owned by task T05. See `docs/ARCHITECTURE.md` section 6 and `docs/HOST-LLM.md`.
use super::{Host, ImageEvidenceKey, UsedImageEvidence, image_evidence_key, round::RoundState};
use std::collections::HashSet;
use crate::{
    budget::{
        self, BudgetReport, CompactionPolicy, Detail, HistoryShape, ImageShape, Item, ModelLimits,
        Part, RequestShape, Role, Segment, ToolShape,
    },
    contract::{
        TriggerConfig,
        config::{BlockKind, TargetKind},
    },
    inference::Protocol,
    prompt::{self, Block, CachePoint, Feed, Kind, Recipe, Sample},
    timing::{ImageLoad, Timing},
    transport::{DispatchRequest, ImageSlots, InputModality, ModelCapabilities, ModelRequest},
};
use crate::media::frame::Annotation;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// One image a feed prepared for a round.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedImage {
    /// Data URL or provider URL the request carries.
    pub url: String,
    pub width: u32,
    pub height: u32,
    /// A pinned image is never dropped by the budget.
    pub pinned: bool,
    /// Host monotonic microseconds the frame was captured at.
    pub captured_us: u64,
    /// What the image shows: the base region and every overlay, as generated
    /// with the image. They travel with the image only while it is present.
    pub annotations: Vec<Annotation>,
}

/// What one feed contributes to the suffix of a round.
#[derive(Debug, Clone, PartialEq)]
pub enum PreparedSample {
    Images(Vec<PreparedImage>),
    Text(String),
    /// Audio clips (URLs or data URLs) prepared for an `audio` block.
    Audio(Vec<String>),
}

/// One prepared block, keyed by the feed id the recipe binds.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedBlock {
    pub feed: u32,
    pub sample: PreparedSample,
    /// Host monotonic microseconds the block became ready.
    pub prepared_us: u64,
    /// Scene generation the block was prepared under.
    pub generation: u64,
}

/// One installed prepared block plus the image evidence keys precomputed once
/// from its final, immutable PreparedSample::Images URLs. This is a private
/// sidecar: the public PreparedBlock/PreparedImage shapes stay unchanged.
#[derive(Debug, Clone)]
pub(crate) struct PreparedEntry {
    block: Arc<PreparedBlock>,
    evidence: Arc<[ImageEvidenceKey]>,
}

impl PreparedEntry {
    /// Compute the existing image_evidence_key for every real image URL of
    /// this final block, once. Text/Audio blocks carry no image evidence keys.
    pub(crate) fn new(block: PreparedBlock) -> Self {
        let evidence: Arc<[ImageEvidenceKey]> = match &block.sample {
            PreparedSample::Images(images) => images.iter().map(|image| image_evidence_key(&image.url)).collect::<Vec<_>>().into(),
            PreparedSample::Text(_) | PreparedSample::Audio(_) => Vec::new().into(),
        };
        Self { block: Arc::new(block), evidence }
    }

    fn key(&self, image_index: usize) -> Option<ImageEvidenceKey> {
        self.evidence.get(image_index).copied()
    }
}

/// The blocks the host has ready for upcoming rounds. Pre-roll (T04) and the
/// video wiring (T06) fill it; a model round only reads it.
#[derive(Debug, Default)]
pub struct PreparedInputs {
    // Shared immutable snapshots plus their immutable precomputed evidence
    // keys: a round may capture one cheaply so its committed suffix can be
    // materialized later without deep-cloning image URLs on the assembly/request
    // hot path, and without rehashing the same real URLs every round.
    blocks: Vec<PreparedEntry>,
}

impl PreparedInputs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the block of one feed. Keys are computed here, once, from the
    /// block's final real image URLs.
    pub fn install(&mut self, block: PreparedBlock) {
        let entry = PreparedEntry::new(block);
        self.install_prepared(&entry);
    }

    /// Install clones of one already-keyed entry (used by stage_for_live so
    /// multiple live handles share the same Arc sidecar without rehashing).
    pub(crate) fn install_prepared(&mut self, entry: &PreparedEntry) {
        self.remove(entry.block.feed);
        self.blocks.push(entry.clone());
    }

    /// Withdraw one feed and its evidence keys from this store. Returns true
    /// if it was present. Other stores, pre-roll deliveries and already
    /// assembled requests keep their own inputs.
    pub fn remove(&mut self, feed: u32) -> bool {
        let before = self.blocks.len();
        self.blocks.retain(|entry| entry.block.feed != feed);
        self.blocks.len() != before
    }

    fn get_entry(&self, feed: u32) -> Option<&PreparedEntry> {
        self.blocks.iter().find(|entry| entry.block.feed == feed)
    }

    pub fn get(&self, feed: u32) -> Option<&PreparedBlock> {
        self.get_entry(feed).map(|entry| entry.block.as_ref())
    }

    /// Every block of this store, in insertion order.
    pub fn blocks(&self) -> impl ExactSizeIterator<Item = &PreparedBlock> {
        self.blocks.iter().map(|entry| entry.block.as_ref())
    }

    pub fn clear(&mut self) {
        self.blocks.clear();
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Drop every block prepared under an older scene generation.
    pub fn drop_before(&mut self, generation: u64) -> usize {
        let before = self.blocks.len();
        self.blocks.retain(|entry| entry.block.generation >= generation);
        before - self.blocks.len()
    }

    #[cfg(test)]
    pub(crate) fn evidence_keys_for_test(&self, feed: u32) -> Option<Arc<[ImageEvidenceKey]>> {
        self.get_entry(feed).map(|entry| Arc::clone(&entry.evidence))
    }
}

/// The blocks one round may read: what pre-roll delivered to this round
/// first, then what a caller staged on the host (`Host::prepared_mut`).
/// A block of another Trigger, another configuration version or another
/// deadline never reaches this view.
pub struct RoundInputs<'a> {
    delivered: &'a PreparedInputs,
    staged: &'a PreparedInputs,
    /// Scene generation of this round: trusted staged blocks prepared for
    /// another scene are not part of this view.
    scene_generation: u64,
}

impl<'a> RoundInputs<'a> {
    pub fn new(delivered: &'a PreparedInputs, staged: &'a PreparedInputs, scene_generation: u64) -> Self {
        Self { delivered, staged, scene_generation }
    }

    /// The block of one recipe feed.
    pub fn get(&self, feed: u32) -> Option<&'a PreparedBlock> {
        self.delivered
            .get(feed)
            .or_else(|| self.staged.get(feed).filter(|block| block.generation == self.scene_generation))
    }

    /// Borrowed snapshot of one feed's entry under the usual precedence and
    /// freshness rules. The entry keeps the block's immutable evidence keys.
    fn get_shared(&self, feed: u32) -> Option<&'a PreparedEntry> {
        let delivered: &'a PreparedInputs = self.delivered;
        if let Some(entry) = delivered.blocks.iter().find(|entry| entry.block.feed == feed) {
            return Some(entry);
        }
        let staged: &'a PreparedInputs = self.staged;
        let generation = self.scene_generation;
        staged.blocks.iter().find(|entry| entry.block.feed == feed && entry.block.generation == generation)
    }

    /// Every block this round may read.
    pub fn blocks(&self) -> impl Iterator<Item = &'a PreparedBlock> {
        let generation = self.scene_generation;
        self.delivered
            .blocks()
            .chain(self.staged.blocks().filter(move |block| block.generation == generation))
    }

    /// Cheap immutable snapshots of the entries (block + evidence sidecar)
    /// this round may read.
    fn shared_blocks(&self) -> impl Iterator<Item = &'a PreparedEntry> + 'a {
        let delivered: &'a PreparedInputs = self.delivered;
        let staged: &'a PreparedInputs = self.staged;
        let generation = self.scene_generation;
        delivered.blocks.iter().chain(
            staged.blocks.iter().filter(move |entry| entry.block.generation == generation),
        )
    }

    /// Whether this recipe feed resolves to a trusted staged block (no
    /// delivered block of this round), under the current scene generation.
    pub fn staged_only(&self, feed: u32) -> bool {
        self.delivered.get(feed).is_none()
            && self
                .staged
                .get(feed)
                .is_some_and(|block| block.generation == self.scene_generation)
    }
}


/// Whether a trusted staged capture block fits the feed policy this host can
/// verify without the capture pipeline: default geometry and raw encoding,
/// scene DPR 1.0, and fresh `latest` timestamps. Frame budgets stay with the
/// capture-budget/compaction path and are not bounded here.
pub(crate) fn staged_capture_valid(
    feed: &crate::contract::config::FeedSpec,
    images: &[PreparedImage],
    now: u64,
    scene_dpr: f64,
) -> bool {
    let default_scale = crate::contract::config::Scale::default();
    let default_detail = crate::contract::config::Detail::default();
    let Some(latest) = feed.window.latest.as_ref() else {
        return false;
    };
    let max_age_us = latest.max_age_ms.saturating_mul(1000);
    feed.roi.is_none()
        && feed.scale == default_scale
        && feed.formats.len() == 1
        && feed.formats[0] == "raw"
        && feed.quality == 90
        && feed.detail == default_detail
        && scene_dpr == 1.0
        && !images.is_empty()
        && images.iter().all(|image| {
            image.captured_us <= now
                && now.saturating_sub(image.captured_us) <= max_age_us
        })
}

/// The configuration id of a recipe feed. The kernel numbers a capture feed
/// with `prompt::CAPTURE_FEED_ID_OFFSET` so that it cannot collide with the
/// position of an input block; the operator knows the id the configuration
/// carries, so reports and notes name that one.
pub fn config_feed_id(recipe_id: u32) -> u32 {
    if recipe_id & crate::prompt::CAPTURE_FEED_ID_OFFSET != 0 {
        recipe_id & !crate::prompt::CAPTURE_FEED_ID_OFFSET
    } else {
        recipe_id
    }
}

/// The recipe id of a capture feed of a configuration.
pub fn capture_feed_key(config_id: u32) -> u32 {
    config_id | crate::prompt::CAPTURE_FEED_ID_OFFSET
}

/// The capture feed an image/video block names as `feed:<id>`, parsed with the
/// same numeric spelling as configuration validation.
fn capture_source_id(spec: &crate::contract::config::BlockSpec) -> Option<u32> {
    let id = spec.source.as_deref()?.strip_prefix("feed:")?.parse::<u64>().ok()?;
    u32::try_from(id).ok()
}

/// Whether an enabled image/video block explicitly references this capture feed.
fn refers_to_capture(spec: &crate::contract::config::BlockSpec, capture_id: u32) -> bool {
    spec.enabled
        && matches!(spec.kind, BlockKind::Image | BlockKind::Video)
        && capture_source_id(spec) == Some(capture_id)
}

/// The strictest rejection policy of the enabled blocks that name a capture feed:
/// any `on_unsupported=reject` refuses the round before it is sent.
fn capture_rejects_unsupported(config: &TriggerConfig, capture_id: u32) -> bool {
    config.input.blocks.iter().any(|spec| {
        refers_to_capture(spec, capture_id)
            && spec.params.get("on_unsupported").and_then(Value::as_str) == Some("reject")
    })
}

/// Whether one recipe frame feed is a video block. A capture key takes the
/// kind of the enabled blocks that explicitly reference it (validation refuses
/// a mix of image and video for one feed); a positional feed keeps its own
/// block kind. An unreferenced capture feed has no video block and stays image.
fn recipe_feed_is_video(config: Option<&TriggerConfig>, feed: Feed) -> bool {
    if feed.id & crate::prompt::CAPTURE_FEED_ID_OFFSET != 0 {
        let capture_id = config_feed_id(feed.id);
        return config.is_some_and(|config| {
            config
                .input
                .blocks
                .iter()
                .any(|spec| refers_to_capture(spec, capture_id) && spec.kind == BlockKind::Video)
        });
    }
    config.is_some_and(|config| {
        config
            .input
            .blocks
            .get(feed.id as usize)
            .is_some_and(|spec| spec.kind == BlockKind::Video)
    })
}

/// The recipe id of an input block feed of a configuration: the position of
/// the block, with the signal offset when the block reads a signal.
pub fn block_feed_key(position: usize, spec: &crate::contract::config::BlockSpec) -> u32 {
    use crate::contract::config::BlockKind;
    let id = position as u32;
    match spec.kind {
        BlockKind::Program | BlockKind::Receipts | BlockKind::Sql
            if spec.source.as_deref() == Some("signal") =>
        {
            id | crate::prompt::SIGNAL_FEED_ID_OFFSET
        }
        _ => id,
    }
}

/// Whether a recipe feed reads the payload of the signal that woke the round.
pub fn is_signal_feed(recipe_id: u32) -> bool {
    recipe_id & crate::prompt::SIGNAL_FEED_ID_OFFSET != 0
        && recipe_id & crate::prompt::CAPTURE_FEED_ID_OFFSET == 0
}

/// The largest age (host monotonic microseconds) an image/video frame feed may
/// have at assembly. A capture feed is referred to by enabled image/video input
/// blocks as `feed:<capture id>`; when several enabled blocks name the same
/// capture feed, the strictest declared age wins (a disabled block declares
/// nothing). A positional block feed keeps the bound of its own block spec.
/// Other sourced block kinds use their own source-time checks below (or are
/// explicitly documented as fresh-at-assembly/without a stored timestamp).
fn block_frame_max_age_us(config: &crate::contract::TriggerConfig, recipe_feed_id: u32) -> Option<u64> {
    use crate::contract::config::BlockKind;
    let capture = recipe_feed_id & crate::prompt::CAPTURE_FEED_ID_OFFSET != 0;
    let capture_id = config_feed_id(recipe_feed_id);
    let mut bound: Option<u64> = None;
    for (position, spec) in config.input.blocks.iter().enumerate() {
        if !spec.enabled || !matches!(spec.kind, BlockKind::Image | BlockKind::Video) {
            continue;
        }
        let refers = if capture {
            capture_source_id(spec) == Some(capture_id)
        } else {
            position as u32 == recipe_feed_id
        };
        if refers && let Some(ms) = spec.max_age_ms {
            let us = ms.saturating_mul(1000);
            bound = Some(bound.map_or(us, |current| current.min(us)));
        }
    }
    bound
}

/// `max_age_ms` of one enabled positional input block (audio/program/receipts/
/// SQL/static). Signal feeds carry the signal bit; positional identity masks it.
/// Disabled blocks declare nothing, like frame feeds.
pub(super) fn block_positional_max_age_us(
    config: &crate::contract::TriggerConfig,
    recipe_feed_id: u32,
) -> Option<u64> {
    let id = config_feed_id(recipe_feed_id) as usize;
    config.input.blocks.get(id)
        .filter(|spec| spec.enabled)
        .and_then(|spec| spec.max_age_ms)
        .map(|ms| ms.saturating_mul(1000))
}

/// One observable degradation of the suffix.
#[derive(Debug, Clone, PartialEq)]
pub enum Degradation {
    /// The capture budget dropped images of one feed.
    ImageBudget {
        feed: u32,
        dropped: usize,
        reason: String,
    },
    /// History edits that would fit the window need an authorization; they were
    /// planned and not executed.
    CompactionDeferred { steps: usize, reason: String },
    /// The suffix was cut by cumulative cost.
    SuffixTruncated {
        dropped_parts: usize,
        tokens: u64,
        reason: String,
    },
    /// A block's modality is not supported by the selected route; the block
    /// was omitted and explained in the suffix.
    UnsupportedModality {
        block: u32,
        modality: &'static str,
        reason: String,
    },
}

impl Degradation {
    pub fn reason(&self) -> &str {
        match self {
            Self::ImageBudget { reason, .. }
            | Self::CompactionDeferred { reason, .. }
            | Self::SuffixTruncated { reason, .. }
            | Self::UnsupportedModality { reason, .. } => reason,
        }
    }
}

/// Why a round could not be assembled. Every variant is a reason a round is
/// failed with; none of them sends a request.
#[derive(Debug, Clone, PartialEq)]
pub enum AssemblyError {
    /// The kernel refused to build the request for this turn.
    Denied,
    /// The turn carries no recipe: no prefix is bound to the instance.
    NoRecipe,
    /// A feed has no prepared block.
    MissingInput { feed: Option<u32> },
    /// The final suffix falls short of a required feed's minimum.
    MediaShortfall { block: usize, feed: u32, required: u32, available: u32 },
    /// The round's only observation source has no frame at all.
    NoObservation { feed: Option<u32> },
    /// An audio block; no encoder is wired.
    UnsupportedAudio,
    /// A feed resolved to the wrong kind of sample.
    WrongKind,
    /// Even after the allowed degradation the request does not fit.
    OverBudget {
        over_by: u64,
        fixed_tokens: u64,
        blockers: Vec<String>,
    },
    /// The request does not fit, but a compaction plan over committed history
    /// would bring it inside the window. Executing the plan needs the
    /// history-edit authorization of the Trigger: the host records the plan
    /// and, only when `Host::authorize_compaction` was called for it, applies
    /// the steps as new immutable archive nodes and assembles the same round
    /// again. No over-budget request is sent and no extra model call is made.
    CompactionRequired {
        plan: crate::budget::CompactionPlan,
    },
    /// No model transport is configured.
    NoModel,
    /// The route cannot accept a block's modality, or its configuration chose
    /// to reject unsupported content. Nothing was sent.
    UnsupportedModality {
        block: u32,
        modality: &'static str,
        route: String,
        reason: String,
    },
    /// The transport or its provider rules refused the resolved provider,
    /// model, effort or output cap before a stream was opened. Nothing was
    /// sent and no other route was tried.
    RouteRejected(String),
    /// An accepted ephemeral view could not be delivered exactly as requested
    /// (missing frames, a short window, or a budget that would alter it). The
    /// round fails without a request and never falls back to the old recipe.
    ViewUnavailable { reason: String },
}

/// What one round sends.
#[derive(Debug)]
pub struct Assembled<R = ModelRequest> {
    pub request: R,
    /// Number of content blocks in the trailing user message the request
    /// carries. Only this count is needed by round.assembled; keeping a second
    /// owned copy of a multi-megabyte image suffix here forced a deep clone of
    /// every image URL on each round.
    pub suffix_blocks: usize,
    /// What the branch commits: the trailing user message for an ordinary
    /// round; for a round that carried an ephemeral view, the same suffix
    /// without the view images (and their notes) plus a short omission note.
    pub commit_suffix: Option<CommitSuffix>,
    /// Raw image load of the suffix, for the latency bucket.
    pub image_load: ImageLoad,
    pub report: BudgetReport,
    pub degradations: Vec<Degradation>,
    /// Feeds that had no frame; the request says so in a text block.
    pub missing: Vec<u32>,
    /// Oldest observation timestamp actually used by this request.
    pub evidence_us: Option<u64>,
    /// Earliest hard evidence-age deadline from the used observations.
    pub evidence_deadline_us: Option<u64>,
    /// Used image URLs the host must remember for later history evidence.
    pub(crate) used_images: Vec<UsedImageEvidence>,
    pub model: String,
    pub provider: String,
}

/// What a completed round commits as its trailing user message. Built from
/// the final suffix parts, but image data URLs are not deep-cloned during
/// assembly: each entry keeps a cheap Arc snapshot of the immutable prepared
/// block it came from and materializes an independent owned `Value` only at
/// history commit time. Ephemeral view images are never in the plan, matching
/// the previous shorter-commit behavior. Materialization always clones URL
/// strings into fresh Values, so outgoing requests, history/CachePoints and
/// prepared stores never alias mutable data.
#[derive(Debug, Clone)]
pub struct CommitSuffix {
    entries: Vec<CommitEntry>,
}

#[derive(Debug, Clone)]
enum CommitEntry {
    Text { text: String },
    Audio { url: String, time: Option<AudioTime> },
    PreparedImage { source: Arc<PreparedBlock>, image_index: usize, detail: Option<Detail>, note: Option<String>, pinned: bool },
    LiteralImage { url: String, note: Option<String> },
}

impl CommitSuffix {
    fn from_parts<'a>(parts: impl IntoIterator<Item = &'a SuffixPart>, omission_note: Option<&str>) -> Option<Self> {
        let mut entries = Vec::new();
        for part in parts {
            match part {
                SuffixPart::Text { text, .. } => entries.push(CommitEntry::Text { text: text.clone() }),
                SuffixPart::Notice { .. } => {}
                SuffixPart::Audio { url, time } => entries.push(CommitEntry::Audio { url: url.clone(), time: *time }),
                SuffixPart::Image { url, annotations, origin, pinned, .. } => {
                    let note = annotation_text(annotations);
                    match origin {
                        Some(origin) => entries.push(CommitEntry::PreparedImage {
                            source: Arc::clone(&origin.source), image_index: origin.image_index,
                            detail: origin.detail, note, pinned: *pinned,
                        }),
                        None => entries.push(CommitEntry::LiteralImage { url: url.clone(), note }),
                    }
                }
            }
        }
        if let Some(note) = omission_note {
            entries.push(CommitEntry::Text { text: note.to_owned() });
        }
        if entries.is_empty() { None } else { Some(Self { entries }) }
    }

    /// Produce the independent owned history message at commit time.
    pub fn materialize(&self) -> Option<Value> {
        let mut content = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            match entry {
                CommitEntry::Text { text } => content.push(json!({"type":"input_text","text":text})),
                CommitEntry::Audio { url, .. } => content.push(prompt::audio_part(url.clone())),
                CommitEntry::PreparedImage { source, image_index, detail, note, pinned } => {
                    let PreparedSample::Images(images) = &source.sample else {
                        return None;
                    };
                    let image = images.get(*image_index)?;
                    // Archive/history materialization persists the explicit keyframe identity.
                    // Only the host-owned history part carries it; the outgoing suffix/wire
                    // is built by suffix_item and the provider-copy sanitizer strips it.
                    let mut part = prompt::history_image_part(image.url.clone(), *pinned);
                    if let Some(detail) = detail { part["detail"] = json!(detail); }
                    content.push(part);
                    if let Some(text) = note {
                        content.push(json!({"type":"input_text","text":text}));
                    }
                }
                CommitEntry::LiteralImage { url, note } => {
                    content.push(prompt::image_part(url.clone()));
                    if let Some(text) = note {
                        content.push(json!({"type":"input_text","text":text}));
                    }
                }
            }
        }
        Some(prompt::user_message(content))
    }

    /// Materialize for an immutable CachePoint delta. For suffixes made of
    /// prepared images and small text (the common prepared-screenshot round),
    /// a small host-local cache reuses the exact owned JSON `Value` while all
    /// its source PreparedBlocks remain live. Sharing an immutable Arc avoids
    /// copying multi-megabyte data URLs; no mutable history/outgoing/prepared
    /// access is ever handed out. Audio/literal URL suffixes are not cached and
    /// keep the original fresh materialize path unchanged. Cache capacity is deliberately tiny and entries are validated
    /// through Weak source identities, so a reusable block is never misidentified
    /// after drop/address reuse.
    pub(crate) fn materialize_shared(&self, cache: &mut CommitSuffixCache) -> Option<Arc<Value>> {
        let cacheable = !self.entries.is_empty()
            && self.entries.iter().all(|entry| {
                matches!(entry, CommitEntry::PreparedImage { .. } | CommitEntry::Text { .. })
            });
        if !cacheable {
            let value = Arc::new(self.materialize()?);
            // Audio messages are never shared by content. Bind the time of the
            // surviving clips to this immutable message, without altering JSON.
            let clips: Vec<_> = self.entries.iter().filter_map(|entry| match entry {
                CommitEntry::Audio { time, .. } => Some(*time),
                _ => None,
            }).collect();
            if !clips.is_empty() {
                cache.remember_audio(&value, clips);
            }
            return Some(value);
        }
        if let Some(hit) = cache.entries.iter().find(|entry| entry.matches_entries(&self.entries)) {
            return Some(Arc::clone(&hit.value));
        }
        let value = Arc::new(self.materialize()?);
        let key: Vec<MatchedEntry> = self
            .entries
            .iter()
            .filter_map(|entry| match entry {
                CommitEntry::Text { text } => Some(MatchedEntry::Text { text: text.clone() }),
                CommitEntry::PreparedImage { source, image_index, detail, note, pinned } => Some(MatchedEntry::Image {
                    source: Arc::downgrade(source),
                    image_index: *image_index,
                    detail: *detail,
                    note: note.clone(),
                    pinned: *pinned,
                }),
                _ => None,
            })
            .collect();
        if cache.entries.len() >= CommitSuffixCache::MAX_ENTRIES {
            cache.entries.remove(0);
        }
        cache.entries.push(CachedSuffix { key, value: Arc::clone(&value) });
        Some(value)
    }
}

/// Bounded host-local cache of immutable history-segment and tool-catalog
/// budget scores. Every segment entry is validated by `Weak<CachePoint>` +
/// `Arc::ptr_eq` and `ModelLimits` equality; tool entries are verified by exact
/// `&[Value]` structural equality + `TextRule` equality.
#[derive(Debug, Default)]
pub(crate) struct BudgetEstimateCache {
    inner: Mutex<BudgetCacheState>,
}

#[derive(Debug, Default)]
struct BudgetCacheState {
    segments: HashMap<usize, Vec<CachedSegmentEntry>>,
    tools: Vec<CachedToolCatalog>,
    segment_entries: usize,
}

#[derive(Debug)]
struct CachedSegmentEntry {
    point: Weak<CachePoint>,
    limits: ModelLimits,
    cost: Arc<budget::CachedSegmentCost>,
}

#[derive(Debug)]
struct CachedToolCatalog {
    rule: budget::TextRule,
    tools: Vec<Value>,
    costs: Arc<Vec<budget::ToolCost>>,
    tool_tokens: u64,
}

impl BudgetEstimateCache {
    const MAX_SEGMENTS: usize = 512;
    const MAX_TOOL_CATALOGS: usize = 8;

    fn get_or_build_segments(
        &self,
        chain: &[&Arc<CachePoint>],
        sanitized: &ModelLimits,
    ) -> Vec<Arc<budget::CachedSegmentCost>> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut resolved = Vec::with_capacity(chain.len());
        let mut dirty = false;
        for point in chain.iter().copied() {
            let key = Arc::as_ptr(point) as usize;
            let hit = guard.segments.get(&key).and_then(|bucket| {
                bucket.iter().find(|entry| {
                    entry.limits == *sanitized
                        && entry
                            .point
                            .upgrade()
                            .is_some_and(|live| Arc::ptr_eq(&live, point))
                })
            });
            if let Some(entry) = hit {
                resolved.push(Arc::clone(&entry.cost));
                continue;
            }
            let items: Vec<Item> = point.delta.iter().map(|v| item_of(v.as_ref())).collect();
            let cost = Arc::new(budget::score_segment_items(&items, sanitized));
            let BudgetCacheState {
                segments,
                segment_entries,
                ..
            } = &mut *guard;
            let bucket = segments.entry(key).or_default();
            let before = bucket.len();
            bucket.retain(|entry| entry.point.strong_count() > 0);
            *segment_entries = segment_entries.saturating_sub(before - bucket.len());
            bucket.push(CachedSegmentEntry {
                point: Arc::downgrade(point),
                limits: sanitized.clone(),
                cost: Arc::clone(&cost),
            });
            *segment_entries += 1;
            dirty = true;
            resolved.push(cost);
        }
        if dirty && guard.segment_entries > Self::MAX_SEGMENTS {
            guard.segments.retain(|_, bucket| {
                bucket.retain(|entry| entry.point.strong_count() > 0);
                !bucket.is_empty()
            });
            guard.segment_entries = guard.segments.values().map(Vec::len).sum();
            if guard.segment_entries > Self::MAX_SEGMENTS {
                guard.segments.clear();
                guard.segment_entries = 0;
            }
        }
        resolved
    }

    fn get_or_build_tools(
        &self,
        tool_defs: &[Value],
        rule: &budget::TextRule,
    ) -> (Arc<Vec<budget::ToolCost>>, u64) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pos) = guard
            .tools
            .iter()
            .position(|entry| entry.rule == *rule && entry.tools.as_slice() == tool_defs)
        {
            let costs = Arc::clone(&guard.tools[pos].costs);
            let tokens = guard.tools[pos].tool_tokens;
            if pos + 1 < guard.tools.len() {
                let entry = guard.tools.remove(pos);
                guard.tools.push(entry);
            }
            return (costs, tokens);
        }
        let (costs_vec, tool_tokens) = budget::score_tool_values(tool_defs, rule);
        let costs = Arc::new(costs_vec);
        if guard.tools.len() >= Self::MAX_TOOL_CATALOGS {
            guard.tools.remove(0);
        }
        guard.tools.push(CachedToolCatalog {
            rule: *rule,
            tools: tool_defs.to_vec(),
            costs: Arc::clone(&costs),
            tool_tokens,
        });
        (costs, tool_tokens)
    }
}

/// Bounded host-local reuse cache for immutable materialized prepared-image/text
/// suffixes. It stores only the already-owned Value (no second copy) plus Weak
/// source keys.
/// If a PreparedBlock is replaced/dropped, its Weak fails validation and the
/// cached Value is never reused for a different block; bounded eviction makes
/// the extra retained media at most MAX_ENTRIES messages per Host. The
/// separate audio index holds only weak references and small timing records.
#[derive(Debug, Default)]
pub(crate) struct CommitSuffixCache {
    entries: Vec<CachedSuffix>,
    // A weak identity keeps the allocation address unique without retaining
    // any media. Two identical WAVs can belong to unrelated clocks or turns.
    audio: HashMap<usize, CommittedAudio>,
    sweep_audio_at: usize,
}

#[derive(Debug)]
struct CommittedAudio {
    message: Weak<Value>,
    clips: Box<[Option<AudioTime>]>,
}

impl CommitSuffixCache {
    const MAX_ENTRIES: usize = 2;

    fn remember_audio(&mut self, item: &Arc<Value>, clips: Vec<Option<AudioTime>>) {
        // Amortize cleanup across inserts, including long live conversations.
        if self.audio.len() >= self.sweep_audio_at.max(32) {
            self.audio.retain(|_, entry| entry.message.strong_count() > 0);
            self.sweep_audio_at = self.audio.len().saturating_mul(2);
        }
        self.audio.insert(Arc::as_ptr(item) as usize, CommittedAudio {
            message: Arc::downgrade(item),
            clips: clips.into_boxed_slice(),
        });
    }

    fn audio_time(&self, item: &Value, clip: usize) -> Option<AudioTime> {
        let entry = self.audio.get(&(std::ptr::from_ref(item) as usize))?;
        // An address hit alone is not identity: prove the indexed Weak still
        // upgrades to this exact message before trusting its timing record.
        let message = entry.message.upgrade()?;
        if !std::ptr::eq(message.as_ref(), item) {
            return None;
        }
        *entry.clips.get(clip)?
    }
}
#[derive(Debug)]
struct CachedSuffix {
    key: Vec<MatchedEntry>,
    value: Arc<Value>,
}
#[derive(Debug)]
enum MatchedEntry {
    Text { text: String },
    Image {
        source: Weak<PreparedBlock>,
        image_index: usize,
        detail: Option<Detail>,
        note: Option<String>,
        pinned: bool,
    },
}
impl MatchedEntry {
    fn matches_entry(&self, entry: &CommitEntry) -> bool {
        match (self, entry) {
            (Self::Text { text: a }, CommitEntry::Text { text: b }) => a == b,
            (
                Self::Image { source: a, image_index: ai, detail: ad, note: an, pinned: ap },
                CommitEntry::PreparedImage { source: b, image_index: bi, detail: bd, note: bn, pinned: bp },
            ) => {
                ai == bi
                    && ad == bd
                    && an == bn
                    && ap == bp
                    && a.upgrade().is_some_and(|x| Arc::ptr_eq(&x, b))
            }
            _ => false,
        }
    }
}
impl CachedSuffix {
    fn matches_entries(&self, current: &[CommitEntry]) -> bool {
        self.key.len() == current.len()
            && self.key.iter().zip(current).all(|(a, b)| a.matches_entry(b))
    }
}

/// Smallest legacy `define` call (one low-risk click step). Kept next to the
/// tool schema so the model can form a valid call from the request alone.
pub const DEFINE_LEGACY_EXAMPLE: &str =
    r#"{"target":"T2","code":"A","steps":[{"click":{"x":10,"y":20}}]}"#;
/// Smallest rich `define` call: a valid MacroDef, a character binding for T2
/// and the grant that follows it. The schema description carries this compact
/// sample; tests deserialize it into `MacroDef` to keep it valid.
pub const DEFINE_RICH_EXAMPLE: &str = r#"{"macro":{"id":"click_t2","version":1,"name":"click T2","description":"one click","owner":"T1","ring":"supervisor","params":[],"returns":"bool","steps":[{"id":"c","after":[],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":10,"y":20},"resources":["hid"],"high_risk":false}},{"id":"done","after":["c"],"rights":[],"body":{"kind":"return","value":true}}],"effects":{"actions":["click"],"resources":["hid"],"max_effects":1,"allow_high_risk":false},"data_scope":{"services":[],"origins":["https://example.com"],"denied_origins":[],"read_only":false},"budget":{"max_model_rounds":0,"max_program_calls":0,"max_effects":1,"max_wall_ms":2000,"max_steps":8},"lifetime":{"ttl_ms":600000,"max_invocations":100},"required_rights":["hid"]},"bind":{"target":"T2","code":"A"},"grant":["T2"]}"#;

/// The core tool catalog of a Functions prefix: the management language and
/// the unified command mode of `docs/PROTOCOLS.md` section 3.1.
pub fn core_tools() -> Vec<Value> {
    let object = |properties: Value, required: &[&str]| {
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    };
    let point_or_id = json!({
        "x": {"type": "integer"},
        "y": {"type": "integer"},
        "id": {"type": "integer", "minimum": 1},
    });
    let text_only = object(json!({"text": {"type": "string"}}), &["text"]);
    let define_description = format!(
        "Publish a macro for a Trigger. Legacy shape: {} (steps is a list of single-operation objects such as {{\"click\":{{\"x\":10,\"y\":20}}}} or {{\"signal\":{{\"to\":\"T3\",\"payload\":{{}}}}}}; omit steps to withdraw the character). A legacy step may add \"after\":[0,...] listing zero-based indexes (or ids like \"s0\") of steps that must succeed first; without `after` steps are independent and may run in parallel, and a dependent step is skipped if its prerequisite fails or is uncertain. A signal step succeeding only means the signal was delivered, not that its receiver finished; use a program step when you need its reply. Rich shape: {{\"macro\":<MacroDef>,\"bind\":{{\"target\":\"T2\",\"code\":\"A\"}},\"grant\":[\"T2\"]}}. Use the rich shape for ids, outputs, branches, parameters or any other field the legacy shape cannot express. Only the publisher\'s Ring decides whether this tool is offered; a publish still needs the publisher to hold every right the steps require.",
        DEFINE_LEGACY_EXAMPLE
    );
    let rich_macro_description = format!(
        "Rich MacroDef object. Minimal valid example: {}",
        DEFINE_RICH_EXAMPLE
    );
    let mut tools = vec![
        crate::harness::schema(),
        tool("click", "Click a point or a numbered object.", object(point_or_id.clone(), &[])),
        tool("dblclick", "Double-click a point or a numbered object.", object(point_or_id.clone(), &[])),
        tool("move", "Move the pointer.", object(json!({
            "x": {"type": "integer"}, "y": {"type": "integer"},
            "id": {"type": "integer", "minimum": 1},
            "restore": {"type": "boolean"},
        }), &[])),
        tool("drag", "Drag from one source (from_x and from_y, or a numbered object id) to the point (to_x, to_y).", object(json!({
            "from_x": {"type": "integer"}, "from_y": {"type": "integer"},
            "id": {"type": "integer", "minimum": 1},
            "to_x": {"type": "integer"}, "to_y": {"type": "integer"},
        }), &["to_x", "to_y"])),
        tool("scroll", "Scroll by text \"dx,dy\". Supply either x and y or a numbered object id.", object(json!({
            "x": {"type": "integer"}, "y": {"type": "integer"},
            "id": {"type": "integer", "minimum": 1},
            "text": {"type": "string"},
        }), &["text"])),
        tool("hover", "Hover a point or a numbered object.", object(point_or_id.clone(), &[])),
        tool("fill", "Fill with text. Supply either x and y or a numbered object id.", object(json!({
            "x": {"type": "integer"}, "y": {"type": "integer"},
            "id": {"type": "integer", "minimum": 1},
            "text": {"type": "string"},
        }), &["text"])),
        tool("press", "Press and release a key by name.", text_only.clone()),
        tool("key_down", "Hold a key down by name.", text_only.clone()),
        tool("key_up", "Release a key by name.", text_only.clone()),
        tool("hold_key", "Hold a key by name.", text_only.clone()),
        tool("hold_button", "Hold a mouse button: left, right, middle, x1, x2.", text_only.clone()),
        tool("focus", "Focus a window.", object(json!({
            "window": {"type": "integer"},
            "restore": {"type": "boolean"},
        }), &["window"])),
        tool("virtual_click", "Click inside a virtual window.", object(json!({
            "window": {"type": "integer"},
            "x": {"type": "integer"},
            "y": {"type": "integer"},
        }), &["window", "x", "y"])),
        tool("speak", "Speak text.", text_only.clone()),
        tool("display", "Show text on the HUD.", text_only.clone()),
        tool("announce", "Speak and show text.", text_only.clone()),
        tool("capture", "Capture the current view.", object(json!({}), &[])),
        tool("view", "Choose the observation for this Trigger's NEXT model round(s). Presets fix the encoding: wide=raw full view; roi=raw physical-pixel crop (roi required); flow=flow; burst_rgb=rgb time-multiplex; burst_grid=2x2 trail grid. flow/burst_rgb/burst_grid need a sampled window (kind=range or preroll with fps) yielding at least 2/3/4 frames. window: {kind:'latest',count,max_age_ms} | {kind:'at',at_ms<=0} | {kind:'range',range_ms:[a,b<=0],fps} | {kind:'preroll',preroll_ms,fps}. Optional ttl_ms (default view.max_ttl_ms) and ttl_turns (default 1). Only this Trigger is affected; observations are ephemeral, never enter committed history, and fall back to the configured recipe after TTL/turns. Requires view.enabled and the view right; invalid or unavailable requests are refused, never replaced by old images.", object(json!({
            "mode": {"type": "string", "enum": ["wide", "roi", "flow", "burst_rgb", "burst_grid"]},
            "roi": {
                "type": "object",
                "description": "Physical-pixel rectangle; required for mode=roi, forbidden otherwise.",
                "properties": {
                    "x": {"type": "integer", "minimum": 0},
                    "y": {"type": "integer", "minimum": 0},
                    "w": {"type": "integer", "minimum": 1},
                    "h": {"type": "integer", "minimum": 1},
                },
                "required": ["x", "y", "w", "h"],
                "additionalProperties": false,
            },
            "window": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["latest", "at", "range", "preroll"]},
                    "count": {"type": "integer", "minimum": 1, "maximum": 8},
                    "max_age_ms": {"type": "integer", "minimum": 1},
                    "at_ms": {"type": "integer"},
                    "range_ms": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                    "preroll_ms": {"type": "integer", "minimum": 1},
                    "fps": {"type": "number"},
                },
                "required": ["kind"],
                "additionalProperties": false,
            },
            "ttl_ms": {"type": "integer", "minimum": 1, "description": "Lifetime of the reservation; defaults to view.max_ttl_ms."},
            "ttl_turns": {"type": "integer", "minimum": 1, "description": "How many actual next rounds may consume it; default 1."},
        }), &["mode", "window"])),
        tool("any", "Click exactly one visible candidate from the given object ids. `count` must be 1; multi-select is not supported.", object(json!({
            "ids": {
                "type": "array",
                "items": {"type": "integer", "minimum": 1},
                "minItems": 1,
                "maxItems": 128,
                "uniqueItems": true,
                "description": "Object ids offered in this round (at most 128, matching the parser); only currently visible candidates in this list are eligible.",
            },
            "count": {
                "type": "integer",
                "minimum": 1,
                "maximum": 1,
                "description": "Always 1: one call clicks one member. Multi-select is not supported.",
            },
        }), &["ids", "count"])),
        tool("track", "Click a tracked object: either a numbered object id with an optional legacy method, or the name of a host-bound track (the configured tools.vision.tracks[].name, e.g. \"go\"). Provide exactly one of id or name. Optionally choose a host-published tracking algorithm with algorithm (name from the dynamic enum; current enabled version unless version pins it) or the legacy method last_position/constant_velocity with id. Explicit algorithm selects the tracker for a new binding only; existing references keep their chosen algorithm.", json!({
            "type": "object",
            "properties": {
                "id": {"type": "integer", "minimum": 1},
                "method": {"type": "string", "enum": ["last_position", "constant_velocity"], "description": "Legacy closed method values for numeric id references. Kept for compatibility."},
                "name": {"type": "string", "minLength": 1, "maxLength": 8192, "pattern": "\\S", "description": "Configured track binding name from tools.vision.tracks[].name: non-blank, no control characters, at most 8192 bytes."},
                "algorithm": {"type": "string", "enum": ["last_position", "constant_velocity"], "description": "Host-published tracking/prediction algorithm name. The enum is refreshed per round to currently enabled algorithms visible to this caller (builtin or trusted_rust)."},
                "version": {"type": "integer", "minimum": 1, "description": "Optional exact algorithm version pin. Omit to use the current enabled version. Forged/disabled versions are refused before any candidate query or device effect."},
            },
            "required": [],
            "additionalProperties": false,
            "anyOf": [{"required": ["id"]}, {"required": ["name"]}],
        })),
        tool("macro", "Run a published macro by id (only while this Trigger holds a live use grant). Args are passed to the macro parameters in order.", object(json!({
            "id": {"type": "string", "description": "Macro id, e.g. click_t2; optional @version suffix."},
            "args": {"type": "array", "description": "Macro argument values in parameter order."},
        }), &["id"])),
        tool("define", &define_description, object(json!({
            "target": {"type": "string", "description": "Target Trigger name to grant, e.g. T2 (legacy shape)."},
            "code": {"type": "string", "pattern": "^[A-Z]$", "description": "Single character the target may emit for this macro, e.g. A."},
            "steps": {
                "type": "array",
                "description": "Legacy shape steps: one command object each, e.g. {\"click\":{\"x\":10,\"y\":20}}, {\"speak\":{\"text\":\"hi\"}}, {\"signal\":{\"to\":\"T3\",\"payload\":{}}}. Empty steps withdraw the character.",
                "items": {"type": "object"},
                "examples": [[{"click": {"x": 10, "y": 20}}]],
            },
            "macro": {"type": "object", "description": rich_macro_description},
            "bind": {"type": "object", "description": "Rich shape binding for a Symbols Trigger: {\"target\":\"T2\",\"code\":\"A\"}."},
            "grant": {"type": "array", "items": {"type": "string"}, "description": "Trigger names granted use of the published version, e.g. [\"T2\"]."},
            "label": {"type": "string", "description": "Optional menu label."},
        }), &[])),
        tool("signal", "Emit a signal to a named target.", object(json!({
            "to": {"type": "string"},
            "payload": {},
        }), &["to"])),
        tool("call", "Call a named entry and wait for one reply.", object(json!({
            "to": {"type": "string"},
            "args": {},
        }), &["to"])),
        tool("reply", "Answer the call this round was invoked by.", json!({
            "type": "object",
            "description": "Any JSON value.",
        })),
        // Function-tool `parameters` must describe an argument object. The
        // canonical Edit value is still an array; the Functions tool exposes
        // it under the required single `ops` property, and parser.rs unwraps
        // that property before running the same canonical validation. The
        // legacy raw-array function arguments and explicit `{"edit":...}`
        // wrapper remain accepted by the parser.
        tool(
            "edit",
            r#"Edit the committed context branch. Pass a non-empty `ops` array; each item is exactly one canonical operation object with exactly one key: {"Keep":N} keeps N context units; {"Delete":N} deletes N context units; {"Edit":[N,"text"]} replaces N context units with replacement text. N must be a positive integer (>= 1); keys are exact and case-sensitive. Each item is a single-key map, not a wrapper such as {"op":"Keep"}. Example: {"ops":[{"Keep":2},{"Delete":1},{"Edit":[2,"replacement text"]}]}."#,
            object(json!({
                "ops": {
                    "type": "array",
                    "description": r#"Ordered non-empty list of edit operations. Each item is exactly one of {"Keep":N}, {"Delete":N}, or {"Edit":[N,"text"]} with exact capitalized key names. N is a positive integer (>= 1)."#,
                    "items": {
                        "type": "object",
                        "description": r#"Exactly one canonical edit operation with exactly one key: {"Keep":N} keeps N units, {"Delete":N} deletes N units, or {"Edit":[N,"text"]} replaces N units with the given text. N is a positive integer (>= 1). Use one of these single-key shapes per object, never a wrapper like {"op":"Keep"}. The examples show all three valid shapes."#,
                        "examples": [
                            {"Keep": 2},
                            {"Delete": 1},
                            {"Edit": [2, "replacement text"]},
                        ],
                    },
                },
            }), &["ops"]),
        ),
        tool("sql", "Run a read-only query over the archive.", object(json!({
            "query": {"type": "string"},
            "args": {"type": "array"},
        }), &["query"])),
        tool("trace", "Read redacted provenance metadata. Bounded read-only ops: node/edits/who_can (archive ACL; metadata only, replacement text omitted); round/failures/config_changes (redacted audit index). Missing and unreadable archive nodes both return NotAuthorized. who_can defaults to your own grants; scope=all needs explicit manage-read. No raw prompt/page/tool/SQL values.", object(json!({
            "op": {"type": "string", "enum": ["node", "edits", "who_can", "round", "failures", "config_changes"]},
            "node": {"type": "integer", "minimum": 1},
            "round": {"type": "integer", "minimum": 1},
            "verb": {"type": "string", "enum": ["read", "edit", "write"]},
            "scope": {"type": "string", "enum": ["self", "all"]},
            "trigger": {"type": "string", "minLength": 1, "maxLength": 64},
            "since": {"type": "integer", "minimum": 0},
            "limit": {"type": "integer", "minimum": 1, "maximum": 50},
        }), &["op"])),
        tool("program", "Call one host-registered program by numeric id. Specify the exact function when several entries are bound. Ambiguous calls are refused.", object(json!({
            "program": {"type": "string"},
            "function": {"type": "string"},
            "args": {"type": "array"},
        }), &["program"])),
        tool("text", "Visible text that is never executed.", text_only),
        tool("wait", "Barrier: wait for every earlier effect to settle.", object(json!({
            "ms": {"type": "integer", "minimum": 1, "maximum": 3000},
        }), &["ms"])),
        tool("end", "End this round.", object(json!({}), &[])),
        tool("renew", "Renew the source Trigger.", object(json!({}), &[])),
    ];
    tools.dedup_by(|a, b| a["name"] == b["name"]);
    tools
}

/// Core tools every host has a handler for without wiring an optional
/// subsystem: the management language, the device actions with working
/// command shapes, and the kernel intents. Optional capabilities (`macro`,
/// `define`, `edit`, `sql`, `trace`) and dynamic ones (`any`, `track`,
/// and `program`) are added only when their handler is registered. `trace`
/// is installed only on explicit audit.query_enabled opt-in.
pub const BASE_CORE_TOOLS: &[&str] = &[
    "tg",
    "click",
    "dblclick",
    "move",
    "drag",
    "scroll",
    "hover",
    "fill",
    "press",
    "key_down",
    "key_up",
    "hold_key",
    "hold_button",
    "focus",
    "virtual_click",
    "speak",
    "display",
    "announce",
    "capture",
    "view",
    "signal",
    "call",
    "reply",
    "text",
    "wait",
    "end",
    "renew",
];

/// The core tool catalog one Trigger may see in its own protocol.
///
/// Installed handlers are the starting point. Only the Functions protocol
/// carries function tools: Compact and Symbols are text protocols and the
/// request layer would send their catalog with `tool_choice: "none"` (pure
/// description overhead), so those Triggers get no core function catalog.
/// `define` is a publisher tool: Ring 0 and Ring 1 Triggers can publish a
/// macro, Ring 2 cannot. The publish-time check still refuses a Ring 1
/// publisher that lacks a right the proposed steps need; the menu cannot know
/// the proposal yet and Ring 1 must be able to reach that refusal.
/// (`macro` starts excluded until `allowed_core_names` sees a live grant.)
pub fn core_tool_names_for(
    host: &Host,
    ring: crate::Ring,
    protocol: Protocol,
) -> BTreeSet<String> {
    let mut names = core_tool_names(host);
    if protocol != Protocol::Functions {
        names.clear();
        return names;
    }
    if ring == crate::Ring::Reactor {
        names.remove("define");
        // Provenance is never offered to Ring 2, even when the host opted in.
        names.remove("trace");
    }
    names
}

/// The core tools this Trigger may be offered now: the protocol/Ring filter
/// plus `macro` only while a live `use` grant exists on a still-published,
/// non-revoked macro accepted by the Trigger's own allowlist.
pub fn allowed_core_names(
    host: &Host,
    handle: crate::Handle,
    ring: crate::Ring,
    protocol: Protocol,
) -> BTreeSet<String> {
    let mut names = core_tool_names_for(host, ring, protocol);
    if names.contains("macro") && !trigger_has_usable_macro(host, handle) {
        names.remove("macro");
    }
    if names.contains("view") {
        let enabled = host.kernel().permits(handle, crate::Rights::VIEW)
            && host.kernel().config(handle).is_some_and(|config| config.view.enabled);
        if !enabled {
            names.remove("view");
        }
    }
    names
}

fn trigger_has_usable_macro(host: &Host, handle: crate::Handle) -> bool {
    let holder = crate::macros::Principal::Trigger(handle);
    let allowlist = host.kernel().config(handle).map(|config| config.output.macros.clone());
    host.macro_runner()
        .grants()
        .list_all(holder)
        .into_iter()
        .filter(|grant| grant.level == crate::contract::perm::Level::Use)
        .any(|grant| {
            let allowed = allowlist.as_ref().is_some_and(|list| {
                list.is_empty() || list.iter().any(|name| name == &grant.macro_id)
            });
            allowed
                && host
                    .macro_runner()
                    .get(&grant.macro_id, grant.version)
                    .is_some_and(|entry| !entry.is_retired() && !entry.is_approval_revoked())
        })
}

/// The core tools whose handler this host actually has right now.
pub fn core_tool_names(host: &Host) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = BASE_CORE_TOOLS.iter().map(|n| (*n).to_owned()).collect();
    names.extend(host.enabled_core_tools().iter().cloned());
    if host.tool_handle("any").is_some() {
        names.insert("any".to_owned());
    }
    if host.tool_handle("track").is_some() {
        names.insert("track".to_owned());
    }
    if !host.programs().is_empty() {
        names.insert("program".to_owned());
    }
    names
}

/// The core tool schemas of the names a host has handlers for.
pub fn core_tools_for_names(names: &BTreeSet<String>) -> Vec<Value> {
    core_tools()
        .into_iter()
        .filter(|tool| {
            tool["name"]
                .as_str()
                .is_some_and(|name| names.contains(name))
        })
        .collect()
}

/// The core tools whose handler this host actually has right now. The track
/// schema's algorithm enum is replaced with this host's enabled algorithms
/// (metadata view; the per-round request refreshes it for the caller's rights).
pub fn core_tools_for(host: &Host) -> Vec<Value> {
    let names = host.tracking_algorithm_names();
    core_tools_for_names(&core_tool_names(host))
        .into_iter()
        .map(|tool| with_track_algorithms(tool, &names))
        .collect()
}

/// Replace the track tool's algorithm enum with the names currently visible
/// to a caller. Only the schema is changed; the parser/still validates shape
/// and Host::track_body resolves the live registry before any binding lookup.
pub fn with_track_algorithms(mut tool: Value, names: &[String]) -> Value {
    if tool["name"] == "track" && tool["type"] == "function" {
        if let Some(properties) = tool.get_mut("parameters").and_then(|p| p.get_mut("properties")).and_then(Value::as_object_mut) {
            properties.insert("algorithm".to_owned(), json!({
                "type": "string",
                "enum": names,
                "description": "Host-published tracking/prediction algorithm name; current enabled algorithms visible to this caller only."
            }));
        }
    }
    tool
}

/// Project a shared fill/scroll schema onto its offered target forms without
/// adding fields absent from the committed prefix (e.g. a pre-coordinate fill).
pub(crate) fn with_action_targets(tool: &Value, object: bool, point: bool) -> Option<Value> {
    let properties = tool["parameters"]["properties"].as_object()?;
    let object = object && properties.contains_key("id");
    let point = point && properties.contains_key("x") && properties.contains_key("y");
    if !(object || point) || !properties.contains_key("text") {
        return None;
    }
    let mut result = tool.clone();
    if object && point {
        return Some(result);
    }
    let fields: &[&str] = if object { &["id", "text"] } else { &["x", "y", "text"] };
    let params = &mut result["parameters"];
    params["properties"].as_object_mut()?.retain(|name, _| fields.contains(&name.as_str()));
    params["required"] = json!(fields);
    result["description"] = match (tool["name"].as_str()?, object) {
        ("fill", true) => "Fill the numbered object with text.",
        ("fill", false) => "Fill at the given point with text.",
        ("scroll", true) => "Scroll by text \"dx,dy\" at the numbered object.",
        ("scroll", false) => "Scroll by text \"dx,dy\" at the given point.",
        _ => return None,
    }.into();
    Some(result)
}

fn tool(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "name": name,
        "description": description,
        "parameters": parameters,
    })
}

/// Install the host's built-in action catalog: one entry per kernel action,
/// named by its entry. A Trigger offers the entries it allows through
/// `input.tools.tail`; the kernel accepts no action the recipe does not offer.
pub fn install_action_tools(kernel: &mut crate::Kernel) {
    for builtin in crate::entries::Builtin::ALL {
    kernel.define_tool(builtin.name(), crate::prompt::Offer::Direct(*builtin));
    }
}

/// The kernel protocol of a configuration.
pub fn protocol_of(config: &TriggerConfig) -> Protocol {
    crate::triggers::plan::profile(&config.inference).protocol
}

/// The immutable prefix of a model instance that has no history yet.
pub fn prefix(config: &TriggerConfig) -> Option<Arc<CachePoint>> {
    CachePoint::committed(Vec::new(), core_tools(), protocol_of(config))
}

/// The immutable prefix of a model instance under the core tools this host
/// currently has handlers for.
pub fn prefix_for_host(config: &TriggerConfig, host: &Host) -> Option<Arc<CachePoint>> {
    CachePoint::committed(Vec::new(), core_tools_for(host), protocol_of(config))
}

/// A fresh model prefix carrying only the core tools the host can execute.
pub fn prefix_for_names(config: &TriggerConfig, names: &BTreeSet<String>) -> Option<Arc<CachePoint>> {
    CachePoint::committed(Vec::new(), core_tools_for_names(names), protocol_of(config))
}

/// Token and image limits of the model a round sends to.
pub fn model_limits(model: &str) -> ModelLimits {
    ModelLimits::preset(model).unwrap_or_default()
}

/// The host-level model name, provider and output cap of the configured
/// transport. The section is an enum since T07: an HTTP model names its
/// provider and its model and may cap the output; a scripted model names both
/// and caps nothing. A host without a model section has no defaults.
pub(crate) fn host_model_defaults(config: &super::config::HostConfig) -> (Option<String>, Option<String>, Option<u32>) {
    use super::config::ModelConfig;
    match config.model.as_ref() {
        Some(ModelConfig::Http(http)) => (
            Some(http.model.clone()),
            Some(http.provider.clone()),
            http.max_output,
        ),
        Some(ModelConfig::Script(script)) => (
            Some(script.model_name().to_owned()),
            Some(script.provider_name().to_owned()),
            None,
        ),
        None => (None, None, None),
    }
}

/// Build the request of one model round. The turn is still owned by the round
/// table; the caller opens the kernel stream right after.
pub fn assemble(host: &Host, round: &RoundState, now: u64) -> Result<Assembled, AssemblyError> {
    assemble_with(host, round, now, false, DispatchRequest::into_owned)
}

/// The public assembly API still returns complete, independently owned JSON.
/// The host can instead hand immutable image slots to an HTTP worker.
pub(super) fn assemble_dispatch(
    host: &Host, round: &RoundState, now: u64,
) -> Result<Assembled<DispatchRequest>, AssemblyError> {
    assemble_with(host, round, now, true, std::convert::identity)
}

fn assemble_with<R>(
    host: &Host, round: &RoundState, now: u64, allow_shared: bool, finish: impl FnOnce(DispatchRequest) -> R,
) -> Result<Assembled<R>, AssemblyError> {
    let turn = round.turn.as_ref().ok_or(AssemblyError::NoRecipe)?;
    let transport = host.model.as_ref().ok_or(AssemblyError::NoModel)?;
    let recipe = turn.recipe.as_ref().ok_or(AssemblyError::NoRecipe)?;
    let config = turn.config().cloned();
    let (host_model, host_provider, host_max_output) = host_model_defaults(&host.config);
    let model = config
        .as_ref()
        .and_then(|c| c.inference.model.clone())
        .or(host_model)
        .unwrap_or_else(|| "deepseek-flash".to_owned());
    let provider = config
        .as_ref()
        .and_then(|c| c.inference.provider.clone())
        .or(host_provider)
        .unwrap_or_default();
    let host_max_output = host.config.model_routes.iter()
        .find_map(|entry| match &entry.model {
            super::config::ModelConfig::Http(http) if http.provider == provider && http.model == model => Some(http.max_output),
            super::config::ModelConfig::Script(script) if script.provider_name() == provider && script.model_name() == model => Some(None),
            _ => None,
        }).unwrap_or(host_max_output);
    let max_output = config
        .as_ref()
        .and_then(|c| c.inference.max_output)
        .or(host_max_output);
    let effort = turn.profile().effort;
    let protocol = turn.profile().protocol;
    // Decide before touching image inputs. Only built-in HTTP (or a router
    // whose selected route opted in) receives placeholder slots; custom/other
    // transports assemble complete owned URLs directly, as they did before
    // shared HTTP serialization existed. No slots are built then restored.
    let shared_images = allow_shared && transport.supports_shared_dispatch(&provider, &model);
    let route = format!("{provider}/{model}");
    // Resolve the route before any input is prepared or any stream is opened.
    // A mismatch is refused here and never silently falls back to a default
    // provider or another endpoint.
    if let Err(reason) = transport.route_ok(&provider, &model) {
        return Err(AssemblyError::RouteRejected(reason));
    }
    let capabilities = transport
        .capabilities(&provider, &model)
        .unwrap_or_else(ModelCapabilities::legacy);
    if !capabilities.text {
        return Err(AssemblyError::UnsupportedModality {
            block: 0,
            modality: "text",
            route,
            reason: "the route declares no text input".to_owned(),
        });
    }

    let source = turn.source();
    let view_feed_id = crate::prompt::VIEW_FEED_ID | crate::prompt::CAPTURE_FEED_ID_OFFSET;
    let view_active = round.view.is_some();
    let view_omission_note = round.view.as_ref().map(|view| {
        format!(
            "[host] ephemeral view observation omitted from committed history: mode={}; format={}; window={}; source={}; round={}",
            view.spec.mode.name(),
            view.spec.format(),
            view.spec.window_label(),
            host.trigger_label(source),
            round.id.get(),
        )
    });
    let prepared = RoundInputs::new(
        &round.prepared,
        host.staged_for_round(source, round.version.get()),
        host.scene().generation,
    );
    let view_urls: std::collections::HashSet<&str> = if view_active {
        prepared
            .get(view_feed_id)
            .and_then(|block| match &block.sample {
                PreparedSample::Images(images) => Some(images.iter().map(|image| image.url.as_str()).collect()),
                _ => None,
            })
            .unwrap_or_default()
    } else {
        std::collections::HashSet::new()
    };
    let expected_view_images = view_urls.len();

    // Capability negotiation for every media feed of the recipe. Unsupported
    // blocks are either omitted with a note and a degradation report, or
    // refused when the block's configuration asks for rejection.
    let mut unsupported_notes: HashMap<u32, String> = HashMap::new();
    let mut unsupported_blocks: Vec<(u32, InputModality, String)> = Vec::new();
    let mut degradations: Vec<Degradation> = Vec::new();
    for block in &recipe.blocks {
        let Block::Feed(feed) = block else {
            continue;
        };
        if is_signal_feed(feed.id) {
            continue;
        }
        let (modality, block_id, reject) = feed_modality(config.as_deref(), *feed);
        if capabilities.supports(modality) {
            continue;
        }
        let reason = format!(
            "block {block_id}: {} is not supported by route {route}",
            modality.as_str()
        );
        if reject {
            return Err(AssemblyError::UnsupportedModality {
                block: block_id,
                modality: modality.as_str(),
                route,
                reason,
            });
        }
        let note = format!(
            "[host] block {block_id}: {} is not supported by route {route}; omitted",
            modality.as_str()
        );
        unsupported_notes.insert(feed.id, note);
        unsupported_blocks.push((block_id, modality, reason.clone()));
        degradations.push(Degradation::UnsupportedModality {
            block: block_id,
            modality: modality.as_str(),
            reason,
        });
    }

    // Round118 signal-source age: signal payloads carry no timestamp of their
    // own, but the kernel Turn already records `fired_us`, the host monotonic
    // emission/delivery instant of the round that carries this payload. With
    // an enabled signal-sourced Program/Receipts/Sql block declaring max_age,
    // use that existing time; future/stale payloads are omitted and replaced
    // by an explicit note, and never count as an observation. A static signal
    // definition with no payload, or without max_age, is unchanged.
    let mut stale_signal_feeds: HashSet<u32> = HashSet::new();
    let mut stale_signal_count = 0usize;
    let signal_feed_count = recipe.blocks.iter().filter(|block| matches!(block, Block::Feed(feed) if is_signal_feed(feed.id))).count();
    if turn.signal_payload().is_some() && let Some(config) = config.as_ref() {
        for (position, spec) in config.input.blocks.iter().enumerate() {
            let signal_source = spec.enabled
                && spec.source.as_deref() == Some("signal")
                && matches!(spec.kind, crate::contract::config::BlockKind::Program | crate::contract::config::BlockKind::Receipts | crate::contract::config::BlockKind::Sql);
            let Some(max_age_ms) = spec.max_age_ms.filter(|_| signal_source) else { continue };
            let max_age_us = max_age_ms.saturating_mul(1000);
            let fired_us = turn.fired_us();
            if fired_us > now || now.saturating_sub(fired_us) > max_age_us {
                stale_signal_feeds.insert((position as u32) | crate::prompt::SIGNAL_FEED_ID_OFFSET);
                stale_signal_count += 1;
            }
        }
    }

    let mut missing: Vec<u32> = Vec::new();
    let mut static_observation = false;
    for block in &recipe.blocks {
        if let Block::Text(text) = block
            && !text.is_empty()
        {
            static_observation = true;
        }
    }
    if let Some(payload) = turn.signal_payload() {
        let text = match payload {
            Value::String(text) => text.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        // If every present signal feed was rejected as stale, the omission
        // note must not masquerade as an observation. With no signal feed in
        // the recipe, or at least one fresh payload consumer, legacy behavior
        // (a payload-bearing call round is observable) stays unchanged.
        let all_signal_feeds_stale = signal_feed_count > 0 && stale_signal_count >= signal_feed_count;
        if !text.is_empty() && !all_signal_feeds_stale {
            static_observation = true;
        }
    }
    let base_degradations = degradations.clone();
    // `budget.model` overrides the preset of the model the round sends to.
    let limits = host
        .config
        .budget
        .model
        .clone()
        .unwrap_or_else(|| model_limits(&model));

    // Timing statistics come from the bucket of the route and the image load
    // the emitted request actually carries after the capture budget and suffix
    // trimming. Start from the prepared image load; if the budgets move the
    // final load to another tier, rebuild the Timing block from that tier's
    // bucket (and re-estimate the suffix) until the scope matches the emitted
    // images. The latency recorder at commit uses the same final image load.
    let mut load = expected_image_load(recipe, &prepared, &unsupported_notes);
    let mut attempts = 0u8;
    let mut shadow_candidate: Option<super::assembly_cache::PreparedShadow> = None;
    let (body, input, tools, suffix_blocks, commit_suffix, image_load, report, degradations, slots, evidence_us, evidence_deadline_us, used_images) = loop {
        attempts += 1;
        let key = host
            .latency
            .key(&model, &provider, effort, protocol, load);
        let tier = key.image_tier.index();
        let scope = format!(
            "{provider}/{model}/effort={}/{}/image_tier={tier}",
            effort_name(effort),
            protocol_name(protocol)
        );
        let stage = host.latency.snapshot(&key);
        let scope = match stage.net_rtt {
            Some(s) => format!("{scope} net_rtt_est={}/{}us", s.p50_us, s.p95_us),
            None => scope,
        };
        let timing = Timing {
            ttft: stage.ttft,
            ttfa: stage.ttfa,
            response: stage.response,
        };
        missing.clear();
        let mut observation = static_observation;
        let mut view_missing: Option<String> = None;

        // Every feed is resolved through one shared builder in the kernel. A
        // missing frame or an unsupported block yields a note at its position;
        // all other blocks (Timing, tools, signal payload, receipts, SQL,
        // program output) go through exactly the same path as a complete
        // request.
        let mut resolved_origins: HashMap<usize, ImageOrigin> = HashMap::new();
        let mut audio_times = VecDeque::new();
        let built = {
            let kernel = host.kernel();
            let config_ref = config.as_deref();
            let scene_dpr = host.scene().dpr();
            let mut resolve = |feed: Feed| -> Option<Sample> {
                if let Some(note) = unsupported_notes.get(&feed.id) {
                    return Some(Sample::Missing(note.clone()));
                }
                match feed.kind {
                    Kind::Frames => {
                        let is_view_feed = feed.id == view_feed_id;
                        let shared_entry = prepared.get_shared(feed.id);
                        match shared_entry.map(|entry| &entry.block.sample) {
                            Some(PreparedSample::Images(images)) if !images.is_empty() => {
                                // `input.blocks[*].max_age_ms` applies to every
                                // image/video frame feed, not only to trusted staged
                                // blocks: an observation older than its declared bound
                                // (or from the future) is not a current observation and
                                // is treated as missing, never sent.
                                let block_max_age_us = config_ref
                                    .and_then(|config| block_frame_max_age_us(config, feed.id));
                                // Staged capture blocks can bypass the capture
                                // pipeline, so accept them only for the policy this
                                // host can verify: a fresh latest frame with default
                                // geometry/encoding and scene DPR 1.0. at_ms,
                                // range_ms, preroll_ms/FPS, ROI crops, scaled or
                                // non-raw encodings, DPR != 1.0 and extra frames fail
                                // closed instead of being sent unverified.
                                let capture = feed.id & crate::prompt::CAPTURE_FEED_ID_OFFSET != 0;
                                let spec = config_ref.filter(|_| capture).and_then(|config| {
                                    config.capture.feeds.iter().find(|spec| spec.id == config_feed_id(feed.id))
                                });
                                let capture_staged_valid = !capture || spec.is_some_and(|spec| {
                                    staged_capture_valid(spec, images, now, scene_dpr)
                                });
                                let detail = spec.map(|spec| match spec.detail {
                                    crate::contract::config::Detail::Low => Detail::Low,
                                    crate::contract::config::Detail::High => Detail::High,
                                });
                                let too_old = |max_age_us: u64| {
                                    images.iter().any(|image| {
                                        image.captured_us > now
                                            || now.saturating_sub(image.captured_us) > max_age_us
                                    })
                                };
                                let stale_age = block_max_age_us.is_some_and(too_old);
                                let stale_staged = prepared.staged_only(feed.id) && !capture_staged_valid;
                                if stale_age || stale_staged {
                                    if is_view_feed {
                                        view_missing = Some("the accepted view has no freshly prepared block".to_owned());
                                    }
                                    missing.push(config_feed_id(feed.id));
                                    Some(Sample::Missing(format!(
                                        "[host] feed {}: no frame in the requested window",
                                        config_feed_id(feed.id)
                                    )))
                                } else {
                                observation = true;
                                let urls =
                                    (0..images.len()).map(|index| {
                                        let entry = shared_entry.expect("matched image block");
                                        let source = &entry.block;
                                        // Precomputed from the real PreparedImage URL at install;
                                        // never from the shared-dispatch placeholder token below.
                                        let evidence_key = entry.key(index).expect("prepared image block has one evidence key per image");
                                        if shared_images {
                                            // The prompt builder moves each String unchanged.
                                            // Reserve a distinct live allocation, without copying
                                            // any image bytes. Never match a placeholder by value.
                                            let token = String::with_capacity(1);
                                            resolved_origins.insert(token.as_ptr() as usize, ImageOrigin {
                                                source: Arc::clone(source), image_index: index, detail, evidence_key,
                                            });
                                            token
                                        } else {
                                            // Compatibility path: own the URL now, exactly like
                                            // the pre-slots assembly. Prompt moves it back to
                                            // suffix_parts; no later restoration is needed.
                                            let url = images[index].url.clone();
                                            if !url.is_empty() {
                                                resolved_origins.insert(url.as_ptr() as usize, ImageOrigin {
                                                    source: Arc::clone(source), image_index: index, detail, evidence_key,
                                                });
                                            }
                                            url
                                        }
                                    }).collect::<Vec<_>>();
                                let video = recipe_feed_is_video(config_ref, feed);
                                Some(if video {
                                    Sample::Video(urls)
                                } else {
                                    Sample::Images(urls)
                                })
                                }
                            }
                            _ => {
                                if is_view_feed {
                                    view_missing = Some(format!(
                                        "no prepared block (feed {}) for the accepted view; the round is not sent with a substitute image",
                                        crate::prompt::VIEW_FEED_ID
                                    ));
                                }
                                missing.push(config_feed_id(feed.id));
                                Some(Sample::Missing(format!(
                                    "[host] feed {}: no frame in the requested window",
                                    config_feed_id(feed.id)
                                )))
                            }
                        }
                    }
                    Kind::Audio => {
                        let block = prepared.get(feed.id);
                        let clips = block.and_then(|block| match &block.sample {
                            PreparedSample::Audio(clips) if !clips.is_empty() => Some(clips),
                            _ => None,
                        });
                        match (clips, block) {
                            (Some(clips), Some(block)) => {
                                // Audio has no per-clip frame timestamp. The existing
                                // PreparedBlock.prepared_us is the trusted embedder's
                                // capture/staging time (stage_captured_audio writes
                                // captured_us there). Enforce the declared block age
                                // against that value, never invent a fresh timestamp:
                                // absent manifest time is 0 and is stale under a bound.
                                let max_age = config_ref.and_then(|config| {
                                    block_positional_max_age_us(config, feed.id)
                                });
                                let prepared_us = block.prepared_us;
                                let stale = max_age.is_some_and(|max_age_us| {
                                    prepared_us > now || now.saturating_sub(prepared_us) > max_age_us
                                });
                                if stale {
                                    missing.push(config_feed_id(feed.id));
                                    Some(Sample::Missing(format!(
                                        "[host] feed {}: no audio in the requested window (prepared_us is from the future or older than max_age_ms)",
                                        config_feed_id(feed.id)
                                    )))
                                } else {
                                    observation = true;
                                    // The prompt builder emits one part per clip in feed order.
                                    // Pair before trimming, even when two clips have identical bytes.
                                    let time = AudioTime {
                                        position: config_feed_id(feed.id) as usize,
                                        captured_us: prepared_us,
                                        deadline_us: max_age.map(|age| prepared_us.saturating_add(age)),
                                    };
                                    audio_times.extend(std::iter::repeat_n(time, clips.len()));
                                    Some(Sample::Audio(clips.clone()))
                                }
                            }
                            _ => {
                                missing.push(config_feed_id(feed.id));
                                Some(Sample::Missing(format!(
                                    "[host] feed {}: no audio in the requested window",
                                    config_feed_id(feed.id)
                                )))
                            }
                        }
                    }
                    Kind::Text => match text_block(host, round, config_ref, source, turn, feed, now) {
                        Ok(sample) => {
                            if !sample.is_empty() {
                                observation = true;
                            }
                            Some(Sample::Text(sample))
                        }
                        Err(note) => {
                            // Time-bearing non-frame result was stale/future (or
                            // lacked manifest time under a declared bound): it is a
                            // missing observation, never sent and never counted.
                            missing.push(config_feed_id(feed.id));
                            Some(Sample::Missing(note))
                        }
                    },
                }
            };
            kernel.responses_request_with_signal_guard(
                turn,
                now,
                timing,
                &scope,
                // Audio capability was negotiated above: a supported clip
                // resolves to `Sample::Audio`; an unsupported or missing one
                // resolves to `Sample::Missing(note)` and is rendered as a note.
                true,
                &stale_signal_feeds,
                &mut resolve,
            )
        };
        if let Some(reason) = view_missing.take() {
            return Err(AssemblyError::ViewUnavailable { reason });
        }
        let mut body = match built {
            Ok(body) => body,
            Err(crate::prompt::BuildError::MissingInput) => {
                if !observation {
                    if let Some((block, modality, reason)) = unsupported_blocks.first() {
                        return Err(AssemblyError::UnsupportedModality {
                            block: *block,
                            modality: modality.as_str(),
                            route,
                            reason: reason.clone(),
                        });
                    }
                    return Err(AssemblyError::NoObservation {
                        feed: missing.first().copied(),
                    });
                }
                return Err(AssemblyError::MissingInput {
                    feed: missing.first().copied(),
                });
            }
            Err(crate::prompt::BuildError::Denied) => return Err(AssemblyError::Denied),
            Err(crate::prompt::BuildError::WrongKind) => return Err(AssemblyError::WrongKind),
            Err(crate::prompt::BuildError::UnsupportedAudio) => {
                return Err(AssemblyError::UnsupportedAudio);
            }
        };
        if !observation {
            if let Some((block, modality, reason)) = unsupported_blocks.first() {
                return Err(AssemblyError::UnsupportedModality {
                    block: *block,
                    modality: modality.as_str(),
                    route,
                    reason: reason.clone(),
                });
            }
            return Err(AssemblyError::NoObservation {
                feed: missing.first().copied(),
            });
        }
        // Move the two arrays out of the kernel's body instead of cloning them
        // back into a throw-away `Value`: a round can carry megabytes of prepared
        // image URLs, and every extra deep clone of `input` or the tool catalog
        // sits on the hot path. The values themselves are unchanged.
        let tools = match body["tools"].take() {
            Value::Array(items) => Some(items),
            _ => None,
        };
        let mut input = match body["input"].take() {
            Value::Array(items) => items,
            _ => Vec::new(),
        };
        let tool_defs: &[Value] = tools.as_deref().unwrap_or(&[]);
        let suffix_index = input
            .iter()
            .rposition(|item| item["role"] == "user" && item["content"].is_array());
        let mut parts = suffix_index
            .map(|index| suffix_parts(&mut input[index], &prepared, &mut resolved_origins, &mut audio_times))
            .unwrap_or_default();
        // Fail closed if a future prompt builder drops or clones a token.
        if !resolved_origins.is_empty() || !audio_times.is_empty() {
            return Err(AssemblyError::WrongKind);
        }
        if view_active {
            for part in parts.iter_mut() {
                if let SuffixPart::Image { url, origin, ephemeral, .. } = part {
                    *ephemeral = view_urls.contains(origin.as_ref().map_or(url.as_str(), AsRef::as_ref));
                }
            }
        }
        let mut degradations = base_degradations.clone();

        // Capture budget: the host's own knobs and the Trigger's, over the
        // images this round injects. The oldest unpinned image goes first.
        if let Some(config) = config.as_deref() {
            let budget_before = degradations.len();
            apply_image_budget(
                &mut parts,
                config,
                &host.config.budget,
                &limits,
                &mut degradations,
            );
            if view_active && degradations.len() > budget_before {
                let reasons = degradations[budget_before..]
                    .iter()
                    .map(|degradation| degradation.reason())
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(AssemblyError::ViewUnavailable {
                    reason: format!("the capture budget would alter the accepted view: {reasons}"),
                });
            }
        }

        // Context window. Compaction that edits committed history needs an
        // authorization this round does not hold: it is planned and reported.
        // Reserve the Host-generated volatile tail's tokens for this round's
        // estimate; `host/llm.rs` appends the same text to the final request
        // after assembly, and the placeholder never enters committed history.
        let suffix_message_present = !parts.is_empty();
        parts.push(SuffixPart::Notice { text: super::notices::round_notice(host, round, now) });
        let instructions = body["instructions"].as_str().map(str::to_owned);
        let voice_text = round.voice_payload.as_ref().map(|voice| voice.input_text());
        let extras = budget::RequestExtras {
            instructions: instructions.as_deref(),
            appended_user_text: voice_text.as_deref(),
            suffix_message_present,
        };
        let mut report = estimate_cached_with(host, recipe, &parts, tool_defs, max_output, &limits, extras);
        let mut lazy_path: Option<HistoryShape> = None;
        if !report.fits {
            let path = lazy_path.get_or_insert_with(|| history_shape(recipe));
            let plan = budget::plan_compaction(&report, path, &CompactionPolicy::default());
            let deferred = plan
                .steps
                .iter()
                .filter(|step| step.authorization.required || step.authorization.host_only)
                .count();
            if deferred > 0 {
                degradations.push(Degradation::CompactionDeferred {
                    steps: deferred,
                    reason: format!(
                        "history compaction needs an authorization this round does not hold; {deferred} step(s) planned, none executed"
                    ),
                });
            }
            let dropped =
                degrade_suffix(host, recipe, &mut parts, tool_defs, max_output, &limits, extras, &mut report);
            if view_active && dropped > 0 {
                return Err(AssemblyError::ViewUnavailable {
                    reason: format!(
                        "the context window would truncate the accepted view (it lost {dropped} block(s)); the round is not sent"
                    ),
                });
            }
            if dropped > 0 {
                degradations.push(Degradation::SuffixTruncated {
                    dropped_parts: dropped,
                    tokens: report.total_tokens,
                    reason: format!(
                        "the suffix lost {dropped} oldest block(s) to fit the context window"
                    ),
                });
            }
        }
        if !report.fits {
            let path = lazy_path.get_or_insert_with(|| history_shape(recipe));
            let plan = budget::plan_compaction(&report, path, &CompactionPolicy::default());
            // A plan that fits is handed to the host: the round needs the
            // history-edit authorization to execute its steps against the
            // archive. The host reports the plan when unauthorized and, once
            // authorized, applies it and assembles this same round again.
            if plan.fits() && !plan.steps.is_empty() {
                return Err(AssemblyError::CompactionRequired { plan });
            }
            return Err(AssemblyError::OverBudget {
                over_by: report.over_tokens,
                fixed_tokens: report.fixed_tokens(),
                blockers: plan
                    .failure()
                    .map(|failure| format!("{failure:?}"))
                    .into_iter()
                    .collect(),
            });
        }
        if view_active {
            let present = parts
                .iter()
                .filter(|part| matches!(part, SuffixPart::Image { ephemeral: true, .. }))
                .count();
            if present != expected_view_images || expected_view_images == 0 {
                return Err(AssemblyError::ViewUnavailable {
                    reason: format!(
                        "the accepted view expected {expected_view_images} image(s) but the suffix would carry {present}; the round is not sent"
                    ),
                });
            }
        }

        // The volatile tail was only a token reservation; it must not reach
        // `Assembled.suffix`/`commit_suffix` (CachePoint/history) at all.
        parts.retain(|part| !matches!(part, SuffixPart::Notice { .. }));

        let image_load = ImageLoad::from_sizes(
            parts
                .iter()
                .filter_map(|part| match part {
                    SuffixPart::Image { width, height, .. } => {
                        Some((u64::from(*width), u64::from(*height)))
                    }
                    SuffixPart::Text { .. } | SuffixPart::Notice { .. } | SuffixPart::Audio { .. } => None,
                })
                .collect::<Vec<_>>(),
        );
        let final_key = host
            .latency
            .key(&model, &provider, effort, protocol, image_load);
        if final_key.image_tier == key.image_tier || attempts >= 8 {
            if let Some(config) = config.as_deref() {
                require_media(config, &parts)?;
            }
            // A retry rebuilds this suffix. Materialize only the final one.
            // Lazy history snapshot: capture only small text/metadata and cheap
            // Arc prepared-block origins. Materialization at commit clones own
            // strings into a fresh Value; no multi-megabyte deep copy sits here.
            let commit_suffix = if view_active {
                // G-20: the view images and their notes stay ephemeral; the
                // branch commits the rest of the suffix plus one omission note.
                CommitSuffix::from_parts(
                    parts.iter().filter(|part| !part.ephemeral()),
                    view_omission_note.as_deref(),
                )
            } else {
                CommitSuffix::from_parts(parts.iter(), None)
            };
            // Record final positions after trimming and annotation insertion, and
            // capture the evidence actually used before the suffix parts move.
            let (evidence_us, evidence_deadline_us, used_images) = evidence_bounds(
                host,
                config.as_deref(),
                round,
                turn,
                source,
                now,
                &parts,
                &stale_signal_feeds,
                capabilities.supports(InputModality::Audio),
                &route,
            )?;
            // Opt-in shadow validation: build the same final request through
            // request_cache and compare it with the authoritative request the
            // host still sends. This never replaces the request; see
            // host::assembly_cache and docs/REQUEST-ASSEMBLY.md section 10.
            // The volatile round notice is not in `parts` (it was removed above)
            // and is appended by host::llm after assembly, so it is in neither side.
            if host.request_cache_shadow_enabled() {
                let shadow_path = lazy_path.get_or_insert_with(|| history_shape(recipe));
                let plain_report = estimate(shadow_path, &parts, tool_defs, max_output, &limits);
                let (suffix_for_shadow, suffix_ineligible) = match shadow_suffix_blocks(&parts) {
                    Ok(blocks) => (Some(blocks), None),
                    Err(reason) => (None, Some(reason)),
                };
                // Ask the real transport for its tool policy (never guessed from
                // HostConfig); an undeclared policy is ineligible inside prepare.
                let tool_policy = transport.sends_tools(&provider, &model);
                let send_tools = tool_policy.unwrap_or(false);
                shadow_candidate = super::assembly_cache::prepare_shadow(host, super::assembly_cache::ShadowAttempt {
                    model: &model,
                    effort: Some(effort_name(effort)),
                    max_output,
                    tool_choice: body["tool_choice"].as_str(),
                    send_tools,
                    tool_policy_known: tool_policy.is_some(),
                    instructions: body["instructions"].as_str(),
                    tools: tool_defs,
                    tools_present: tools.is_some(),
                    reader: source.slot() as u32,
                    shared_images,
                    recipe: recipe.as_ref(),
                    suffix: suffix_for_shadow,
                    suffix_ineligible,
                    plain_report: &plain_report,
                    limits: &limits,
                });
            }
            let mut slots = ImageSlots::new(suffix_index.unwrap_or_default());
            let suffix_value = suffix_item(parts, &mut slots, shared_images);
            let suffix_blocks = suffix_value
                .as_ref()
                .and_then(|item| item["content"].as_array())
                .map_or(0, Vec::len);
            // Request/history independence: a CachePoint/history commit must
            // never alias or be mutated through the outgoing request value.
            let mut outgoing = suffix_value;
            if let Some(index) = suffix_index {
                match outgoing.take() {
                    Some(item) => input[index] = item, // independent history copy
                    None => {
                        input.remove(index);
                    }
                }
            }
            break (body, input, tools, suffix_blocks, commit_suffix, image_load, report, degradations, slots, evidence_us, evidence_deadline_us, used_images);
        }
        load = image_load;
    };

    let request = ModelRequest {
        model: model.clone(),
        provider: provider.clone(),
        input,
        tools,
        tool_choice: body["tool_choice"].as_str().map(str::to_owned),
        instructions: body["instructions"].as_str().map(str::to_owned),
        effort: body["reasoning"]["effort"].as_str().map(str::to_owned),
        max_output,
        stream: true,
    };
    // Provider rules (model/effort whitelists and the output cap) are checked
    // before the stream opens; nothing is sent to a mismatched endpoint.
    let mut request = DispatchRequest::new(request, slots);
    if let Err(reason) = transport.check_dispatch(&mut request) {
        return Err(AssemblyError::RouteRejected(reason));
    }
    if let Some(candidate) = shadow_candidate {
        super::assembly_cache::finish_shadow(host, candidate, &request.request);
    }
    Ok(Assembled {
        request: finish(request),
        suffix_blocks,
        commit_suffix,
        image_load,
        report,
        degradations,
        missing,
        evidence_us,
        evidence_deadline_us,
        used_images,
        model,
        provider,
    })
}

/// Earliest hard age deadline of the observations this assembled request uses.
/// Media are read from the final suffix parts, so negotiation and trimming
/// cannot leave an omitted clip's age on the request. Positional evidence is checked
/// with the same bounds assembly applied above; stale evidence is never included.
#[allow(clippy::too_many_arguments)]
fn evidence_bounds(
    host: &Host,
    config: Option<&TriggerConfig>,
    round: &RoundState,
    turn: &crate::Turn,
    source: crate::Handle,
    now: u64,
    parts: &[SuffixPart],
    stale_signal_feeds: &HashSet<u32>,
    accepts_audio: bool,
    route: &str,
) -> Result<(Option<u64>, Option<u64>, Vec<UsedImageEvidence>), AssemblyError> {
    let mut oldest: Option<u64> = None;
    let mut deadline: Option<u64> = None;
    let mut used_images = Vec::new();
    let mut observe_at = |at: u64, at_deadline: Option<u64>| {
        oldest = Some(oldest.map_or(at, |current| current.min(at)));
        if let Some(d) = at_deadline {
            deadline = Some(deadline.map_or(d, |current| current.min(d)));
        }
    };
    // Fresh suffix frames are evidence too, and their provenance is remembered
    // for every later round whose history prefix carries the committed URL.
    for part in parts {
        if let SuffixPart::Audio { time: Some(time), .. } = part {
            observe_at(time.captured_us, time.deadline_us);
        }
        if let SuffixPart::Image { captured_us, origin: Some(origin), .. } = part {
            let bound = config.and_then(|config| frame_evidence_max_age_us(config, round, origin.source.feed));
            let deadline_us = bound.map(|age| captured_us.saturating_add(age));
            observe_at(*captured_us, deadline_us);
            // The key was precomputed once at PreparedInputs install from the
            // source PreparedImage's real data/provider URL (which is also what
            // commit_suffix writes into history) and copied into this origin.
            // In the shared-dispatch path `url` is only a temporary placeholder
            // token; that placeholder is never hashed for evidence.
            used_images.push(UsedImageEvidence {
                key: origin.evidence_key,
                captured_us: *captured_us,
                deadline_us,
            });
        }
    }
    // Committed-history images are *used observations*: prompt::responses_
    // request_with... copies recipe.point.items() verbatim into the outgoing
    // input. Their URL alone survives in history, so the Host's provenance
    // index restores the original capture/deadline. A legacy/unknown history
    // frame under a declared validity or frame-age policy cannot prove its age
    // and fails closed immediately.
    let history_bound = config.and_then(|config| history_frame_max_age_us(config, round));
    let validity = config.is_some_and(|config| config.validity.max_age_ms.is_some());
    let history_policy = history_bound.is_some() || validity;
    let mut unknown_audio_policy = None;
    if let Some(recipe) = turn.recipe.as_ref() {
        for item in recipe.point.items() {
            let Some(content) = item.get("content").and_then(Value::as_array) else { continue };
            let mut clip = 0;
            for part in content {
                let kind = part.get("type").and_then(Value::as_str);
                if kind == Some("input_audio") {
                    // History is copied intact. Replacing a committed clip with a
                    // notice would silently change the selected conversation.
                    if !accepts_audio {
                        return Err(AssemblyError::UnsupportedModality {
                            block: 0,
                            modality: "audio",
                            route: route.to_owned(),
                            reason: "the selected history contains audio".to_owned(),
                        });
                    }
                    if let Some(time) = host.suffix_cache.audio_time(item, clip) {
                        // An edit may tighten a surviving clip's original slot.
                        // A different (possibly trimmed) block has no say in its age.
                        let current = config.and_then(|c| c.input.blocks.get(time.position))
                            .filter(|spec| spec.enabled && spec.kind == BlockKind::Audio)
                            .and_then(|spec| spec.max_age_ms)
                            .map(|ms| time.captured_us.saturating_add(ms.saturating_mul(1_000)));
                        let deadline = time.deadline_us.into_iter().chain(current).min();
                        // The original turn may have allowed an unbounded clip.
                        // Adding an age limit cannot make a future time valid.
                        if time.captured_us > now && (deadline.is_some() || validity) {
                            observe_at(0, Some(0));
                        } else {
                            observe_at(time.captured_us, deadline);
                        }
                    } else if *unknown_audio_policy.get_or_insert_with(|| validity || config.is_some_and(|c| {
                        c.input.blocks.iter().any(|spec| {
                            spec.enabled && spec.kind == BlockKind::Audio && spec.max_age_ms.is_some()
                        })
                    })) {
                        // Imported or rebuilt messages have no trusted host clock.
                        observe_at(0, Some(0));
                    }
                    clip += 1;
                    continue;
                }
                if kind != Some("input_image") {
                    continue;
                }
                let Some(url) = part.get("image_url").and_then(|value| {
                    value.as_str().or_else(|| value.get("url").and_then(Value::as_str))
                }) else { continue };
                if let Some(stamp) = host.image_evidence(url) {
                    let current = history_bound.map(|bound| stamp.captured_us.saturating_add(bound));
                    let effective = match (stamp.deadline_us, current) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    observe_at(stamp.captured_us, effective);
                } else if history_policy {
                    observe_at(0, Some(0));
                }
            }
        }
    }
    let Some(config) = config else {
        return Ok((oldest, deadline, used_images));
    };
    for (position, spec) in config.input.blocks.iter().enumerate() {
        if !spec.enabled {
            continue;
        }
        let feed_id = block_feed_key(position, spec);
        let max_age = block_positional_max_age_us(config, feed_id);
        match spec.kind {
            BlockKind::Receipts if spec.source.as_deref() != Some("signal") => {
                for receipt in host.kernel().receipts(source, 0, now) {
                    let stale = max_age.is_some_and(|bound| {
                        receipt.at_us > now || now.saturating_sub(receipt.at_us) > bound
                    });
                    if !stale {
                        observe_at(receipt.at_us, max_age.map(|age| receipt.at_us.saturating_add(age)));
                    }
                }
            }
            BlockKind::Program if spec.source.as_deref() != Some("signal") => {
                if let Some(source_name) = spec.source.as_deref()
                    && let Some(updated) = host.program_block_updated_us(source, source_name)
                    && !max_age.is_some_and(|bound| {
                        updated > now || now.saturating_sub(updated) > bound
                    })
                {
                    observe_at(updated, max_age.map(|age| updated.saturating_add(age)));
                }
            }
            BlockKind::Sql if spec.source.as_deref() != Some("signal") => {
                // A SQL result is evaluated at this assembly instant.
                observe_at(now, max_age.map(|age| now.saturating_add(age)));
            }
            BlockKind::Program | BlockKind::Receipts | BlockKind::Sql
                if spec.source.as_deref() == Some("signal") && turn.signal_payload().is_some() =>
            {
                let signal_feed = (position as u32) | crate::prompt::SIGNAL_FEED_ID_OFFSET;
                if !stale_signal_feeds.contains(&signal_feed) {
                    let at = turn.fired_us();
                    observe_at(at, max_age.map(|age| at.saturating_add(age)));
                }
            }
            _ => {}
        }
    }
    Ok((oldest, deadline, used_images))
}

/// Conservation bound for a history image whose feeding block is not known
/// from the URL alone: the strictest frame-age policy currently declared.
fn history_frame_max_age_us(config: &TriggerConfig, round: &RoundState) -> Option<u64> {
    let mut bound: Option<u64> = None;
    let mut tighten = |age: u64| {
        bound = Some(bound.map_or(age, |current| current.min(age)));
    };
    for spec in &config.input.blocks {
        if spec.enabled
            && matches!(spec.kind, BlockKind::Image | BlockKind::Video)
            && let Some(ms) = spec.max_age_ms
        {
            tighten(ms.saturating_mul(1_000));
        }
    }
    for feed in &config.capture.feeds {
        if let Some(latest) = &feed.window.latest {
            tighten(latest.max_age_ms.saturating_mul(1_000));
        }
    }
    if let Some(view) = &round.view
        && let Some(latest) = &view.spec.feed.window.latest
    {
        tighten(latest.max_age_ms.saturating_mul(1_000));
    }
    bound
}

/// Strictest frame age for one recipe feed: its enabled image/video input
/// blocks and a capture feed's latest-window bound. The earliest deadline is
/// enforced again at final dispatch by the kernel.
fn frame_evidence_max_age_us(config: &TriggerConfig, round: &RoundState, feed_id: u32) -> Option<u64> {
    let mut bound = block_frame_max_age_us(config, feed_id);
    let mut tighten = |age_us: u64| {
        bound = Some(bound.map_or(age_us, |current| current.min(age_us)));
    };
    if feed_id & crate::prompt::CAPTURE_FEED_ID_OFFSET != 0 {
        let capture_id = config_feed_id(feed_id);
        if let Some(feed) = config.capture.feeds.iter().find(|feed| feed.id == capture_id)
            && let Some(latest) = &feed.window.latest
        {
            tighten(latest.max_age_ms.saturating_mul(1_000));
        }
    }
    if feed_id == (crate::prompt::VIEW_FEED_ID | crate::prompt::CAPTURE_FEED_ID_OFFSET)
        && let Some(view) = &round.view
        && let Some(latest) = &view.spec.feed.window.latest
    {
        tighten(latest.max_age_ms.saturating_mul(1_000));
    }
    bound
}

fn effort_name(effort: crate::inference::Effort) -> &'static str {
    match effort {
        crate::inference::Effort::None => "none",
        crate::inference::Effort::Low => "low",
        crate::inference::Effort::Medium => "medium",
        crate::inference::Effort::High => "high",
        crate::inference::Effort::Xhigh => "xhigh",
        crate::inference::Effort::Max => "max",
    }
}

fn protocol_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Functions => "functions",
        Protocol::Compact => "compact",
        Protocol::Symbols => "symbols",
    }
}

/// The modality, reportable block id and reject policy of a feed.
fn feed_modality(config: Option<&TriggerConfig>, feed: Feed) -> (InputModality, u32, bool) {
    let reject = |spec: Option<&crate::contract::config::BlockSpec>| {
        spec.and_then(|spec| spec.params.get("on_unsupported"))
            .and_then(Value::as_str)
            == Some("reject")
    };
    if feed.id == crate::prompt::VIEW_FEED_ID | crate::prompt::CAPTURE_FEED_ID_OFFSET {
        // An accepted view is never omitted with a note: an unsupported route
        // must fail the round explicitly rather than send less than asked.
        return (InputModality::Image, crate::prompt::VIEW_FEED_ID, true);
    }
    if feed.kind == Kind::Audio {
        let block_id = config_feed_id(feed.id);
        let spec = config.and_then(|c| c.input.blocks.get(block_id as usize));
        return (InputModality::Audio, block_id, reject(spec));
    }
    // Text-shaped feeds (receipts, SQL, program output, filtered text) carry
    // text, not images. The route's text capability was checked once at the
    // top of `assemble`; media gaps and `on_unsupported` never apply to them.
    if feed.kind == Kind::Text {
        return (InputModality::Text, config_feed_id(feed.id), false);
    }
    if feed.id & crate::prompt::CAPTURE_FEED_ID_OFFSET != 0 {
        // A real capture is delivered under its capture key. Its modality and
        // rejection policy come from the enabled image/video blocks that name
        // that feed, never from the fact that it was installed as a capture.
        let capture_id = config_feed_id(feed.id);
        let modality = if recipe_feed_is_video(config, feed) {
            InputModality::Video
        } else {
            InputModality::Image
        };
        let reject_policy = config.is_some_and(|config| capture_rejects_unsupported(config, capture_id));
        return (modality, capture_id, reject_policy);
    }
    let spec = config.and_then(|c| c.input.blocks.get(feed.id as usize));
    let modality = match spec.map(|s| s.kind) {
        Some(BlockKind::Video) => InputModality::Video,
        _ => InputModality::Image,
    };
    (modality, config_feed_id(feed.id), reject(spec))
}

/// Pixel load of the frames this round is expected to send, for the Timing
/// bucket lookup. Unsupported feeds and missing frames are not counted.
fn expected_image_load(
    recipe: &Recipe,
    prepared: &RoundInputs<'_>,
    unsupported: &HashMap<u32, String>,
) -> ImageLoad {
    let mut sizes = Vec::new();
    for block in &recipe.blocks {
        let Block::Feed(feed) = block else {
            continue;
        };
        if feed.kind != Kind::Frames || unsupported.contains_key(&feed.id) {
            continue;
        }
        if let Some(block) = prepared.get(feed.id)
            && let PreparedSample::Images(images) = &block.sample
        {
            for image in images {
                sizes.push((u64::from(image.width), u64::from(image.height)));
            }
        }
    }
    ImageLoad::from_sizes(sizes)
}

/// One block of the suffix as the budget and the request both need it.
#[derive(Debug, Clone, PartialEq)]
enum SuffixPart {
    Text {
        text: String,
        pinned: bool,
    },
    /// Budget reservation for the Host-generated volatile tail (clock, Grace
    /// or aging notice). It is never serialized here: `host/llm.rs` appends
    /// the same text to the final request after assembly; this placeholder is
    /// removed before the committed suffix is materialized.
    Notice {
        text: String,
    },
    Image {
        url: String,
        /// Immutable prepared snapshot this URL came from (for lazy commit).
        origin: Option<ImageOrigin>,
        width: u32,
        height: u32,
        pinned: bool,
        captured_us: u64,
        annotations: Vec<Annotation>,
        /// A view observation image: never committed to persistent history.
        ephemeral: bool,
    },
    Audio {
        url: String,
        time: Option<AudioTime>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct AudioTime {
    position: usize,
    captured_us: u64,
    deadline_us: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
struct ImageOrigin {
    source: Arc<PreparedBlock>,
    image_index: usize,
    detail: Option<Detail>,
    /// Precomputed from `source`'s real image URL at PreparedInputs install,
    /// copied by value into this origin (never from a shared placeholder).
    evidence_key: ImageEvidenceKey,
}

fn feed_image_part(url: String, detail: Option<Detail>) -> Value {
    let mut part = prompt::image_part(url);
    if let Some(detail) = detail {
        part["detail"] = json!(detail);
    }
    part
}

fn image_shape(width: u32, height: u32, origin: &Option<ImageOrigin>) -> ImageShape {
    ImageShape::new(width, height, origin.as_ref().and_then(|o| o.detail).unwrap_or_default())
}

impl AsRef<str> for ImageOrigin {
    fn as_ref(&self) -> &str {
        let PreparedSample::Images(images) = &self.source.sample else {
            unreachable!("image origins are created only for prepared images")
        };
        &images[self.image_index].url
    }
}

impl crate::transport::PreparedImageUrl for ImageOrigin {
    fn prepared_origin(&self) -> crate::transport::OriginToken {
        // Weak identity only: the cache must never keep a prepared image
        // block alive. `self.source` itself is held by the live dispatch.
        let source: Arc<dyn std::any::Any + Send + Sync> = self.source.clone();
        crate::transport::OriginToken::new(Arc::downgrade(&source), self.image_index)
    }
}

impl SuffixPart {
    fn budget(&self) -> Part {
        match self {
            Self::Text { text, .. } | Self::Notice { text } => Part::Text(text.clone()),
            Self::Image { width, height, origin, .. } => Part::Image(image_shape(*width, *height, origin)),
            Self::Audio { url, .. } => Part::Text(url.clone()),
        }
    }

    /// The budget parts of this suffix part: an annotated image counts as the
    /// image plus a normal text part, exactly as it is serialized.
    fn budget_parts(&self) -> Vec<Part> {
        let mut out = vec![self.budget()];
        if let Self::Image { annotations, .. } = self
            && let Some(text) = annotation_text(annotations)
        {
            out.push(Part::Text(text));
        }
        out
    }

    fn pinned(&self) -> bool {
        match self {
            Self::Text { pinned, .. } | Self::Image { pinned, .. } => *pinned,
            Self::Notice { .. } => true,
            Self::Audio { .. } => false,
        }
    }

    fn is_image(&self) -> bool {
        matches!(self, Self::Image { .. })
    }

    fn ephemeral(&self) -> bool {
        matches!(self, Self::Image { ephemeral: true, .. })
    }
}

/// Check the actual suffix after the final budget pass. Neither committed
/// history nor an ephemeral view can replace input from a required source.
fn require_media(config: &TriggerConfig, parts: &[SuffixPart]) -> Result<(), AssemblyError> {
    for (block, spec) in config.input.blocks.iter().enumerate() {
        if !spec.enabled {
            continue;
        }
        let Some(required) = spec.min_media_items().map_err(|_| AssemblyError::WrongKind)? else {
            continue;
        };
        let (feed, available) = if spec.kind == BlockKind::Audio {
            let count = parts.iter().filter(|part| matches!(part,
                SuffixPart::Audio { time: Some(time), url }
                    if time.position == block && !url.trim().is_empty()
            )).take(required as usize).count();
            (block as u32, count)
        } else {
            let feed = capture_source_id(spec).ok_or(AssemblyError::WrongKind)?;
            let key = capture_feed_key(feed);
            // A repeated reference can render the same frame several times.
            // Distinct slots count even when a stationary scene has identical pixels.
            let mut seen = HashSet::new();
            let count = parts.iter().filter(|part| matches!(part,
                SuffixPart::Image { origin: Some(origin), ephemeral: false, .. }
                    if origin.source.feed == key && !origin.as_ref().trim().is_empty()
                        && (required == 1 || seen.insert(origin.image_index))
            )).take(required as usize).count();
            (feed, count)
        };
        if available < required as usize {
            return Err(AssemblyError::MediaShortfall {
                block, feed, required, available: available as u32,
            });
        }
    }
    Ok(())
}

/// Take the trailing message's content for budgeting. Only the local request
/// is modified, never the committed prefix or the prepared frame store.
fn suffix_parts(
    item: &mut Value,
    prepared: &RoundInputs<'_>,
    resolved_origins: &mut HashMap<usize, ImageOrigin>,
    audio_times: &mut VecDeque<AudioTime>,
) -> Vec<SuffixPart> {
    // Only materialize the fallback literal-image lookup list if an
    // `"input_image"` fails `resolved_origins` lookup. Normal prepared-image
    // rounds take zero Arc clones here.
    let mut known: Option<Vec<(&PreparedImage, Arc<PreparedBlock>, usize, ImageEvidenceKey)>> =
        None;
    let Value::Array(content) = item["content"].take() else {
        return Vec::new();
    };
    fn take_string(part: &mut Value, field: &str) -> Option<String> {
        match part.get_mut(field)?.take() {
            Value::String(value) => Some(value),
            _ => None,
        }
    }
    content
        .into_iter()
        .filter_map(|mut part| match part["type"].as_str()? {
            "input_text" | "text" => Some(SuffixPart::Text {
                text: take_string(&mut part, "text")?,
                pinned: false,
            }),
            "input_audio" => Some(SuffixPart::Audio {
                url: take_string(&mut part, "audio_url")?,
                time: audio_times.pop_front(),
            }),
            "input_image" => {
                let url = take_string(&mut part, "image_url")?;
                // Recover the exact moved token. Literal images still follow
                // the old nth-occurrence matching rule.
                let ptr_origin = resolved_origins.remove(&(url.as_ptr() as usize)).and_then(|origin| {
                    let PreparedSample::Images(images) = &origin.source.sample else { return None; };
                    let image = images.get(origin.image_index)?;
                    Some((image.width, image.height, image.pinned, image.captured_us, image.annotations.clone(), origin))
                });
                let found = if let Some(values) = ptr_origin {
                    Some(values)
                } else {
                    let known_list = known.get_or_insert_with(|| {
                        let mut items = Vec::new();
                        for entry in prepared.shared_blocks() {
                            if let PreparedSample::Images(images) = &entry.block.sample {
                                for (index, image) in images.iter().enumerate() {
                                    let evidence_key = entry
                                        .key(index)
                                        .expect("installed prepared image has an evidence key");
                                    items.push((
                                        image,
                                        Arc::clone(&entry.block),
                                        index,
                                        evidence_key,
                                    ));
                                }
                            }
                        }
                        items.reverse();
                        items
                    });
                    let index = if known_list.last().is_some_and(|(image, _, _, _)| image.url == url) {
                        Some(known_list.len() - 1)
                    } else {
                        known_list.iter().rposition(|(image, _, _, _)| image.url == url)
                    };
                    index.map(|i| { let (image, source, image_index, evidence_key) = known_list.remove(i); (image.width, image.height, image.pinned, image.captured_us, image.annotations.clone(), ImageOrigin { source, image_index, detail: None, evidence_key }) })
                };
                let (width, height, pinned, captured_us, annotations, origin) = match found {
                    Some((w, h, p, c, a, o)) => (w, h, p, c, a, Some(o)),
                    None => (u32::MAX, u32::MAX, false, 0, Vec::new(), None),
                };
                Some(SuffixPart::Image {
                    origin, width, height, pinned, captured_us, annotations,
                    ephemeral: false, url,
                })
            }
            _ => None,
        })
        .collect()
}

/// Borrow the final host suffix parts as `request_cache` suffix blocks for the
/// shadow validation. `Err` names a shape the cache module's wire layout cannot
/// represent exactly; such rounds keep the authoritative path unchanged.
fn shadow_suffix_blocks(parts: &[SuffixPart]) -> Result<Vec<crate::request_cache::SuffixBlock<'_>>, &'static str> {
    use crate::request_cache::SuffixBlock;
    let mut blocks = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            SuffixPart::Text { text, pinned } => blocks.push(SuffixBlock::Text {
                text: text.as_str(),
                pinned: *pinned,
            }),
            SuffixPart::Image { url, width, height, pinned, origin, annotations, .. } => {
                if !annotations.is_empty() {
                    return Err("annotated images are not cache-representable");
                }
                let detail = origin.as_ref().and_then(|origin| origin.detail);
                if detail.is_some() {
                    return Err("an image detail hint is not cache-representable");
                }
                let real_url: &str = origin.as_ref().map_or(url.as_str(), AsRef::as_ref);
                blocks.push(SuffixBlock::Image {
                    url: real_url,
                    width: *width,
                    height: *height,
                    pinned: *pinned,
                });
            }
            SuffixPart::Notice { .. } => return Err("a volatile notice is not cacheable"),
            SuffixPart::Audio { .. } => return Err("audio suffix parts are not cache-representable"),
        }
    }
    Ok(blocks)
}
fn suffix_item(parts: Vec<SuffixPart>, slots: &mut ImageSlots, shared_images: bool) -> Option<Value> {
    if parts.is_empty() {
        return None;
    }
    let mut content = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            SuffixPart::Text { text, .. } | SuffixPart::Notice { text } => content.push(json!({"type":"input_text","text":text})),
            SuffixPart::Audio { url, .. } => content.push(prompt::audio_part(url)),
            SuffixPart::Image { url, annotations, origin, .. } => {
                let detail = origin.as_ref().and_then(|o| o.detail);
                if shared_images && url.is_empty() && let Some(origin) = origin {
                    slots.push_prepared(content.len(), origin.as_ref().len(), origin);
                }
                content.push(feed_image_part(url, detail));
                if let Some(text) = annotation_text(&annotations) {
                    content.push(json!({"type":"input_text","text":text}));
                }
            }
        }
    }
    Some(prompt::user_message(content))
}

/// The text that accompanies one image: every annotation with its kind, click
/// state and label, and an explicit statement that overlays are not real
/// interactive regions or interface text. `None` when the image has no
/// annotations: no empty note is invented.
fn annotation_text(annotations: &[Annotation]) -> Option<String> {
    if annotations.is_empty() {
        return None;
    }
    let mut text = String::from(
        "Image annotations for the preceding image (metadata, not interface text; annotations with clickable=false are overlays, not interactive regions; only clickable=true regions are real regions of the image):",
    );
    for (index, note) in annotations.iter().enumerate() {
        let bbox = match note.bbox {
            Some(roi) => {
                let (x, y) = roi.desktop(0, 0).unwrap_or((0, 0));
                let (w, h) = roi.dimensions();
                format!("x={x} y={y} w={w} h={h}")
            }
            None => "none".to_owned(),
        };
        text.push_str(&format!(
            "\n  {}. kind={} clickable={} bbox={} label={}",
            index + 1,
            note.kind,
            note.clickable,
            bbox,
            note.label
        ));
    }
    Some(text)
}

/// The expanded checkpoint path as the estimator and the planner see it.
fn history_shape(recipe: &Recipe) -> HistoryShape {
    let mut chain: Vec<&CachePoint> = Vec::new();
    let mut current = Some(&*recipe.point);
    while let Some(point) = current {
        chain.push(point);
        current = point.parent().map(|parent| &**parent);
    }
    chain.reverse();
    let segments = chain
        .iter()
        .enumerate()
        .map(|(index, point)| Segment::new(index as u64, point.delta.iter().map(|v| item_of(v.as_ref())).collect()))
        .collect();
    HistoryShape { segments }
}

/// One Responses item of the path, with the roles the planner needs.
fn item_of(value: &Value) -> Item {
    let kind = value["type"].as_str().unwrap_or("message");
    let role = match kind {
        "function_call" | "custom_tool_call" | "tool_search_call" => Role::ToolCall,
        "function_call_output" | "custom_tool_call_output" | "tool_search_output" => Role::ToolResult,
        _ => match value["role"].as_str() {
            Some("system") => Role::System,
            Some("developer") => Role::Developer,
            Some("assistant") => Role::Assistant,
            Some("user") => Role::User,
            _ => Role::Other,
        },
    };
    let mut parts: Vec<Part> = Vec::new();
    if let Some(content) = value["content"].as_array() {
        for part in content {
            match part["type"].as_str() {
                Some("input_image") => parts.push(Part::Image(ImageShape::new(
                    u32::MAX,
                    u32::MAX,
                    Detail::from_image_part(part),
                ).pinned(prompt::image_pinned(part)))),
                _ => {
                    if let Some(text) = part["text"].as_str() {
                        parts.push(Part::Text(text.to_owned()));
                    }
                }
            }
        }
    } else if let Some(text) = value["content"].as_str() {
        // Whole-item `history::edit_as` replacements are plain user strings;
        // they must count toward the history budget like array content.
        parts.push(Part::Text(text.to_owned()));
    }
    if let Some(arguments) = value["arguments"].as_str() {
        parts.push(Part::Text(arguments.to_owned()));
    }
    if let Some(output) = value["output"].as_str() {
        parts.push(Part::Text(output.to_owned()));
    }
    let mut item = Item::new(role, parts);
    if let Some(call_id) = value["call_id"].as_str() {
        item = item.call(call_id);
    }
    item
}

fn cache_point_chain(recipe: &Recipe) -> Vec<&Arc<CachePoint>> {
    let mut chain: Vec<&Arc<CachePoint>> = Vec::new();
    let mut current = Some(&recipe.point);
    while let Some(point) = current {
        chain.push(point);
        current = point.parent.as_ref();
    }
    chain.reverse();
    chain
}

#[cfg(test)]
fn estimate_cached(
    host: &Host,
    recipe: &Recipe,
    parts: &[SuffixPart],
    tools: &[Value],
    max_output: Option<u32>,
    limits: &ModelLimits,
) -> BudgetReport {
    estimate_cached_with(host, recipe, parts, tools, max_output, limits, budget::RequestExtras::default())
}

fn estimate_cached_with(
    host: &Host,
    recipe: &Recipe,
    parts: &[SuffixPart],
    tools: &[Value],
    max_output: Option<u32>,
    limits: &ModelLimits,
    extras: budget::RequestExtras<'_>,
) -> BudgetReport {
    let (sanitized, notes) = limits.sanitized();
    let chain = cache_point_chain(recipe);
    let segments = host.budget_cache.get_or_build_segments(&chain, &sanitized);
    let segment_refs: Vec<(u64, &budget::CachedSegmentCost)> = segments
        .iter()
        .enumerate()
        .map(|(index, seg)| (index as u64, seg.as_ref()))
        .collect();
    let (tool_costs, tool_tokens) = host
        .budget_cache
        .get_or_build_tools(tools, &sanitized.text);
    let suffix: Vec<Part> = parts.iter().flat_map(SuffixPart::budget_parts).collect();
    budget::assemble_report(
        sanitized,
        notes,
        &segment_refs,
        segments.len().checked_sub(1),
        &suffix,
        tool_costs.as_ref().clone(),
        tool_tokens,
        max_output.map(u64::from),
        extras,
    )
}

fn estimate(
    path: &HistoryShape,
    parts: &[SuffixPart],
    tools: &[Value],
    max_output: Option<u32>,
    limits: &ModelLimits,
) -> BudgetReport {
    let shape = RequestShape {
        path: path.segments.clone(),
        anchor: path.segments.len().checked_sub(1),
        suffix: parts.iter().flat_map(SuffixPart::budget_parts).collect(),
        tools: tools.iter().map(|tool| ToolShape::raw(tool.clone())).collect(),
        max_output: max_output.map(u64::from),
    };
    budget::estimate(&shape, limits)
}

/// Drop the oldest unpinned images until the capture budget holds.
fn apply_image_budget(
    parts: &mut Vec<SuffixPart>,
    config: &TriggerConfig,
    host_budget: &super::config::BudgetConfig,
    limits: &ModelLimits,
    degradations: &mut Vec<Degradation>,
) {
    let max_images = [config.capture.budget.max_images, host_budget.max_images]
        .into_iter()
        .flatten()
        .min()
        .map(u64::from);
    let max_bytes = [config.capture.budget.max_bytes, host_budget.max_bytes]
        .into_iter()
        .flatten()
        .min();
    let max_tokens = [config.capture.budget.max_tokens, host_budget.max_tokens]
        .into_iter()
        .flatten()
        .min()
        .map(u64::from);
    let image_tokens = |part: &SuffixPart| match part {
        SuffixPart::Image { width, height, origin, .. } => {
            limits.image_tokens(&image_shape(*width, *height, origin))
        }
        SuffixPart::Text { .. } | SuffixPart::Notice { .. } | SuffixPart::Audio { .. } => 0,
    };
    let image_bytes = |part: &SuffixPart| match part {
        SuffixPart::Image { url, origin, .. } => origin.as_ref().map_or(url.as_str(), AsRef::as_ref).len() as u64,
        SuffixPart::Text { .. } | SuffixPart::Notice { .. } | SuffixPart::Audio { .. } => 0,
    };
    let before = parts.len();
    let mut unmet = |label: &str, limit: u64| {
        degradations.push(Degradation::ImageBudget {
            feed: 0,
            dropped: 0,
            reason: format!(
                "the capture budget of {limit} {label} cannot be met: every remaining image is pinned"
            ),
        });
    };
    if let Some(limit) = max_images
        && !trim_images(parts, limit, |_| 1)
    {
        unmet("images", limit);
    }
    if let Some(limit) = max_bytes
        && !trim_images(parts, limit, image_bytes)
    {
        unmet("bytes", limit);
    }
    if let Some(limit) = max_tokens
        && !trim_images(parts, limit, image_tokens)
    {
        unmet("visual tokens", limit);
    }
    let dropped = before - parts.len();
    if dropped > 0 {
        degradations.push(Degradation::ImageBudget {
            feed: 0,
            dropped,
            reason: format!("the capture budget dropped {dropped} oldest unpinned image(s)"),
        });
    }
}

/// Drop the oldest unpinned images until the capture budget holds. Pinned
/// images are never dropped, so their cost is charged first; then one
/// right-to-left pass keeps the newest unpinned images that still fit and
/// marks every older unpinned image for a single filtering pass. Returns
/// whether the budget holds afterwards.
fn trim_images(
    parts: &mut Vec<SuffixPart>,
    limit: u64,
    measure: impl Fn(&SuffixPart) -> u64,
) -> bool {
    let mut total = 0u64;
    let mut pinned_overflow = false;
    for part in parts.iter().filter(|part| part.is_image() && part.pinned()) {
        match total.checked_add(measure(part)) {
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
        for (index, part) in parts.iter().enumerate().rev() {
            if !part.is_image() || part.pinned() {
                continue;
            }
            match total.checked_add(measure(part)) {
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
        parts.retain(|part| {
            let keep = !(part.is_image() && !part.pinned() && index <= cutoff);
            index += 1;
            keep
        });
    }
    !pinned_overflow && total <= limit
}

/// Cut the suffix until the request fits: unpinned images first, then the
/// oldest unpinned blocks by cumulative cost. Pinned blocks are never dropped
/// by the budget: when no unpinned real block is left, degradation stops and
/// the caller rejects the round. Returns how many blocks were dropped.
#[allow(clippy::too_many_arguments)]
fn degrade_suffix(
    host: &Host,
    recipe: &Recipe,
    parts: &mut Vec<SuffixPart>,
    tools: &[Value],
    max_output: Option<u32>,
    limits: &ModelLimits,
    extras: budget::RequestExtras<'_>,
    report: &mut BudgetReport,
) -> usize {
    let before = parts.len();
    // The last real block is never dropped: a request with no suffix and no
    // prefix carries no input at all. The volatile Notice placeholder is not
    // a real suffix block and can never make that last block droppable.
    while !report.fits
        && parts
            .iter()
            .filter(|part| !matches!(part, SuffixPart::Notice { .. }))
            .count()
            > 1
    {
        let candidate = parts
            .iter()
            .position(|part| !matches!(part, SuffixPart::Notice { .. }) && part.is_image() && !part.pinned())
            .or_else(|| {
                parts.iter().position(|part| {
                    !matches!(part, SuffixPart::Notice { .. }) && !part.pinned()
                })
            });
        // Pinned blocks are never dropped by the budget. With no unpinned real
        // candidate left, stop degrading and leave `report` over budget so the
        // caller fails closed (CompactionRequired/OverBudget) instead of
        // silently removing a pinned block.
        let Some(index) = candidate else { break };
        parts.remove(index);
        *report = estimate_cached_with(host, recipe, parts, tools, max_output, limits, extras);
    }
    before - parts.len()
}

fn text_block(
    host: &Host,
    _round: &RoundState,
    config: Option<&TriggerConfig>,
    source: crate::Handle,
    turn: &crate::Turn,
    feed: Feed,
    now: u64,
) -> Result<String, String> {
    let Some(config) = config else { return Ok(String::new()); };
    let Some(spec) = config.input.blocks.iter().enumerate()
        .find(|(position, _)| *position as u32 == config_feed_id(feed.id))
        .map(|(_, spec)| spec)
    else { return Ok(String::new()); };
    let max_age = block_positional_max_age_us(config, feed.id);
    match spec.kind {
        BlockKind::Receipts => {
            let receipts: Vec<_> = host.kernel().receipts(source, 0, now).collect();
            if receipts.is_empty() { return Ok(String::new()); }
            let mut lines = Vec::new();
            let mut omitted = 0usize;
            for receipt in receipts {
                // Receipt.at_us is the kernel's existing monotonic action-result
                // time. An invalid/out-of-bound entry is never rendered. With no
                // fresh receipt left the block is a missing observation; a static
                // empty receipt history remains empty and is not aged.
                let out_of_bound = max_age.is_some_and(|max_age_us| {
                    receipt.at_us > now || now.saturating_sub(receipt.at_us) > max_age_us
                });
                if out_of_bound { omitted += 1; continue; }
                lines.push(format!(
                    "{} {} {:?} reported={}",
                    receipt.at_us, receipt.method.name(), receipt.status, receipt.reported_success
                ));
            }
            if lines.is_empty() {
                return Err(format!(
                    "[host] feed {}: no action receipt within max_age_ms (stale or from the future); no receipt is sent",
                    config_feed_id(feed.id)
                ));
            }
            let mut text = lines.join("\n");
            if omitted > 0 {
                text.push_str(&format!(
                    "\n[host] feed {}: omitted {omitted} receipt(s) outside max_age_ms",
                    config_feed_id(feed.id)
                ));
            }
            Ok(text)
        }
        BlockKind::Sql => {
            // SQL is not a cached/historical sample with a hidden timestamp:
            // both archive.query and deferred_query execute text_for at this
            // assembly instant against the watermark-visible archive. Result
            // time is therefore now (age 0); max_age has nothing older to reject.
            // Historical row contents are query data, not a stale input snapshot.
            #[cfg(feature = "sqlite")]
            {
                if host.archive().is_wired() {
                    let block = crate::sql_source::SqlBlock::of(feed);
                    Ok(match _round.context_read.as_deref() {
                        Some(read) => host.archive().deferred_query(turn, block, read),
                        None => host.archive().query(turn, block, std::time::Duration::ZERO),
                    }.text().to_owned())
                } else {
                    Ok("[sql] not-wired: this host has no context archive".to_owned())
                }
            }
            #[cfg(not(feature = "sqlite"))]
            {
                let _ = turn;
                Ok("[sql] not-wired: this build has no SQL archive support".to_owned())
            }
        }
        BlockKind::Program => match spec.source.as_deref() {
            Some(program_source) => {
                // updated_us exists only for an actual cached invocation result;
                // installed definitions / not-wired / empty definitions have None
                // and are static diagnostic/configuration text, never aged.
                let updated = host.program_block_updated_us(source, program_source);
                let stale = updated.is_some_and(|updated_us| {
                    max_age.is_some_and(|max_age_us| {
                        updated_us > now || now.saturating_sub(updated_us) > max_age_us
                    })
                });
                if stale {
                    return Err(format!(
                        "[host] feed {}: no program result within max_age_ms (result update time is stale or from the future); cached text is not sent",
                        config_feed_id(feed.id)
                    ));
                }
                Ok(host.program_block_text(source, program_source))
            }
            None => Ok("[program] not-wired: the block names no program source".to_owned()),
        },
        _ => Ok(String::new()),
    }
}
/// Whether a configuration asks for a model round.
pub fn is_model(config: &TriggerConfig) -> bool {
    config.target.kind == TargetKind::Llm
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inference::Profile;

    #[test]
    fn shared_target_selection_cannot_add_coordinates_to_an_older_fill_prefix() {
        let mut fill = core_tools().into_iter().find(|t| t["name"] == "fill").unwrap();
        assert_eq!(with_action_targets(&fill, true, true), Some(fill.clone()));
        assert!(with_action_targets(&fill, false, false).is_none());
        let fields = fill["parameters"]["properties"].as_object_mut().unwrap();
        fields.remove("x");
        fields.remove("y");
        let original = fill.clone();
        assert!(with_action_targets(&fill, false, true).is_none());
        let offered = with_action_targets(&fill, true, true).unwrap();
        assert_eq!(offered["parameters"]["required"], json!(["id", "text"]));
        assert_eq!(offered["parameters"]["properties"], fill["parameters"]["properties"]);
        assert_eq!(fill, original);
    }

    #[test]
    fn suffix_moves_media_and_consumes_equal_urls_in_prepared_order() {
        let image = |url: &str, width| PreparedImage {
            url: url.into(),
            width,
            height: 1,
            captured_us: u64::from(width),
            pinned: false,
            annotations: vec![Annotation {
                kind: "overlay".into(),
                label: format!("frame-{width}"),
                bbox: None,
                clickable: false,
            }],
        };
        let mut ready = PreparedInputs::new();
        ready.install(PreparedBlock {
            feed: 1,
            sample: PreparedSample::Images(vec![image("a", 1), image("b", 2), image("a", 3)]),
            prepared_us: 5,
            generation: 1,
        });
        let empty = PreparedInputs::new();
        let view = RoundInputs::new(&ready, &empty, 1);
        let first = String::from("b");
        let allocation = first.as_ptr();
        let message = prompt::user_message(vec![
            prompt::image_part(first),
            prompt::image_part("a".into()),
            prompt::audio_part("sound".into()),
            prompt::image_part("a".into()),
            prompt::image_part("a".into()),
        ]);
        let mut body = Profile::default().request(Value::Array(vec![message]), vec![]);
        let mut parts = suffix_parts(&mut body["input"][0], &view, &mut HashMap::new(), &mut VecDeque::new());
        // Same URL, distinct hints. Only the second image gets a low budget.
        if let SuffixPart::Image { origin: Some(origin), .. } = &mut parts[1] {
            origin.detail = Some(Detail::Low);
        }
        assert_eq!(parts[1].budget(), Part::image(1, 1, Detail::Low));
        let limits = ModelLimits::deepseek();
        let mut config = TriggerConfig::default();
        let low = limits.image_tokens(&ImageShape::new(1, 1, Detail::Low));
        let high = limits.image_tokens(&ImageShape::new(1, 1, Detail::High));
        assert!(high > low);
        config.capture.budget.max_tokens = Some(low.try_into().unwrap());
        for (index, keep) in [(1, true), (3, false)] {
            let mut one = vec![parts[index].clone()];
            apply_image_budget(&mut one, &config, &Default::default(), &limits, &mut Vec::new());
            assert_eq!(!one.is_empty(), keep);
        }
        let history = CommitSuffix::from_parts(parts.iter(), None).unwrap().materialize().unwrap();
        assert_eq!(history["content"][2]["detail"], "low");
        assert!(matches!(&item_of(&history).parts[2], Part::Image(shape) if shape.detail == Detail::Low));
        let content = &suffix_item(parts, &mut ImageSlots::default(), false).unwrap()["content"];
        assert_eq!(content[0]["image_url"].as_str().unwrap().as_ptr(), allocation);
        for (i, label) in [(1, "frame-2"), (3, "frame-1"), (6, "frame-3")] {
            assert!(content[i]["text"].as_str().unwrap().contains(label));
        }
        assert_eq!(content[2]["detail"], "low");
        assert!(content[5].get("detail").is_none());
        assert_eq!(content[4], json!({"type":"input_audio","audio_url":"sound"}));
        assert_eq!(content[7], json!({"type":"input_image","image_url":"a"}));
        assert_eq!(content.as_array().unwrap().len(), 8);
    }

    #[test]
    fn staged_capture_valid_accepts_only_default_geometry_fresh_latest() {
        use crate::contract::config::{Detail, FeedSpec, FeedWindow, LatestWindow, Roi, Scale};
        let now = 10_000_000u64;
        let image = |captured_us| PreparedImage {
            url: "data:image/jpeg;base64,AA==".to_owned(),
            width: 8,
            height: 8,
            pinned: false,
            captured_us,
            annotations: Vec::new(),
        };
        let spec = FeedSpec {
            id: 1,
            window: FeedWindow {
                latest: Some(LatestWindow { count: 1, max_age_ms: 1_000 }),
                ..Default::default()
            },
            ..Default::default()
        };
        let fresh = [image(now)];
        assert!(staged_capture_valid(&spec, &fresh, now, 1.0));
        assert!(!staged_capture_valid(&spec, &fresh, now, 1.5), "DPR other than 1.0");
        let mut roi = spec.clone();
        roi.roi = Some(Roi { x: 0, y: 0, w: 4, h: 4 });
        assert!(!staged_capture_valid(&roi, &fresh, now, 1.0), "ROI crop");
        let mut scale = spec.clone();
        scale.scale = if scale.scale == Scale::Css { Scale::Device } else { Scale::Css };
        assert!(!staged_capture_valid(&scale, &fresh, now, 1.0), "non-default scale");
        let mut formats = spec.clone();
        formats.formats = vec!["flow".to_owned()];
        assert!(!staged_capture_valid(&formats, &fresh, now, 1.0), "non-raw format");
        let mut quality = spec.clone();
        quality.quality = 80;
        assert!(!staged_capture_valid(&quality, &fresh, now, 1.0), "non-default quality");
        let mut detail = spec.clone();
        detail.detail = if detail.detail == Detail::High { Detail::Low } else { Detail::High };
        assert!(!staged_capture_valid(&detail, &fresh, now, 1.0), "non-default detail");
        let mut at = spec.clone();
        at.window = FeedWindow { at_ms: Some(-100), ..Default::default() };
        assert!(!staged_capture_valid(&at, &fresh, now, 1.0), "non-latest window");
        let stale = [image(now - 1_000_001)];
        assert!(!staged_capture_valid(&spec, &stale, now, 1.0), "stale latest frame");
        let future = [image(now + 1)];
        assert!(!staged_capture_valid(&spec, &future, now, 1.0), "future frame");
        let boundary = [image(now - 1_000_000)];
        assert!(staged_capture_valid(&spec, &boundary, now, 1.0), "age boundary is inclusive");
        assert!(!staged_capture_valid(&spec, &[], now, 1.0), "empty images");
    }

    fn phase12_suffix(source: &Arc<PreparedBlock>, detail: Option<Detail>, text: Option<&str>, indexes: &[usize]) -> CommitSuffix {
        let mut parts = Vec::new();
        if let Some(text) = text { parts.push(SuffixPart::Text { text: text.to_owned(), pinned: false }); }
        for &index in indexes {
            let PreparedSample::Images(images) = &source.sample else { unreachable!("phase12 test suffix uses images") };
            let evidence_key = image_evidence_key(&images[index].url);
            parts.push(SuffixPart::Image {
                url: format!("token-{index}"),
                origin: Some(ImageOrigin { source: Arc::clone(source), image_index: index, detail, evidence_key }),
                width: 1, height: 1, pinned: false, captured_us: 1, annotations: Vec::new(), ephemeral: false,
            });
        }
        CommitSuffix::from_parts(parts.iter(), None).unwrap()
    }
    #[test]
    fn phase12_shared_materialize_immutable_exact_and_invalidates_dead_source() {
        let image = |url: &str| PreparedImage { url: url.into(), width: 1, height: 1, pinned: false, captured_us: 1, annotations: Vec::new() };
        let block = Arc::new(PreparedBlock { feed: 1, sample: PreparedSample::Images(vec![image("data-a"), image("data-b")]), prepared_us: 1, generation: 1 });
        let suffix = phase12_suffix(&block, Some(Detail::High), Some("instruction"), &[0, 1]);
        let fresh = suffix.materialize().unwrap();
        let mut cache = CommitSuffixCache::default();
        let first = suffix.materialize_shared(&mut cache).unwrap();
        let second = suffix.materialize_shared(&mut cache).unwrap();
        assert!(Arc::ptr_eq(&first, &second), "same live prepared suffix must reuse the frozen owned message");
        assert_eq!(first.as_ref(), &fresh);
        assert_eq!(serde_json::to_string(first.as_ref()).unwrap(), fresh.to_string());
        let mut probe = Arc::clone(&first);
        assert!(Arc::get_mut(&mut probe).is_none(), "shared history message must stay immutable while cached");
        // Outgoing/fresh owned message is independent; mutating it cannot touch history.
        let mut outgoing = fresh.clone();
        outgoing["content"][2]["image_url"] = Value::String("changed".into());
        assert_eq!(first["content"][2]["image_url"], "data-b");
        // Distinct detail is distinct serialized history; never reuse by URL alone.
        let low = phase12_suffix(&block, Some(Detail::Low), Some("instruction"), &[0, 1]).materialize_shared(&mut cache).unwrap();
        assert!(!Arc::ptr_eq(&first, &low));
        assert_ne!(serde_json::to_string(low.as_ref()).unwrap(), serde_json::to_string(first.as_ref()).unwrap());
        // If the prepared block is replaced, a new Arc allocation at the same address must not hit old cache entry.
        drop(suffix); drop(block);
        let replacement = Arc::new(PreparedBlock { feed: 1, sample: PreparedSample::Images(vec![image("data-a"), image("data-b")]), prepared_us: 1, generation: 1 });
        let fresh_suffix = phase12_suffix(&replacement, Some(Detail::High), Some("instruction"), &[0, 1]);
        let third = fresh_suffix.materialize_shared(&mut cache).unwrap();
        assert!(!Arc::ptr_eq(&first, &third), "dead Weak source must invalidate cached suffix even if new source content is equal");
        assert_eq!(third.as_ref(), &fresh);
    }
    #[test]
    fn audio_history_keeps_positions_and_drops_dead_messages() {
        let mut cache = CommitSuffixCache::default();
        let record = |cache: &mut CommitSuffixCache, at| {
            let clip = |position| SuffixPart::Audio {
                url: "same".into(),
                time: Some(AudioTime { position, captured_us: at, deadline_us: None }),
            };
            let parts = [clip(1), clip(3)];
            CommitSuffix::from_parts(parts.iter(), None).unwrap().materialize_shared(cache).unwrap()
        };
        let first = record(&mut cache, 42);
        let other = record(&mut cache, 52);
        assert_eq!(first, other);
        assert_eq!(cache.audio_time(&first, 0).unwrap().captured_us, 42);
        assert_eq!(cache.audio_time(&other, 1).unwrap().captured_us, 52);
        assert_eq!(cache.audio_time(&other, 1).unwrap().position, 3);
        assert!(cache.audio_time(&other, 2).is_none());
        assert!(cache.audio_time(&first.as_ref().clone(), 0).is_none());
        let expired = Arc::downgrade(&other);
        drop(other);
        assert!(expired.upgrade().is_none());
        for at in 0..100 {
            drop(record(&mut cache, at));
        }
        assert!(cache.audio.len() <= 32);
        assert_eq!(cache.audio_time(&first, 1).unwrap().captured_us, 42);
    }

    #[test]
    fn audio_time_requires_live_same_arc_identity_not_only_matching_address() {
        let time = AudioTime { position: 2, captured_us: 77, deadline_us: Some(500) };
        let item = Arc::new(json!({"role": "user", "content": []}));
        let other = Arc::new(json!({"role": "user", "content": []}));
        let key = Arc::as_ptr(&item) as usize;
        assert_ne!(key, Arc::as_ptr(&other) as usize);
        let mut cache = CommitSuffixCache::default();
        // Same address key, different live Arc: an address-only lookup would
        // lend `other`'s timing record to `item`.
        cache.audio.insert(key, CommittedAudio {
            message: Arc::downgrade(&other),
            clips: vec![Some(time)].into_boxed_slice(),
        });
        assert!(cache.audio_time(&item, 0).is_none());
        assert!(cache.audio_time(&other, 0).is_none());
        // An expired Weak behind the same live key must also fail closed.
        let dead = {
            let temporary = Arc::new(Value::Null);
            let weak = Arc::downgrade(&temporary);
            assert!(weak.upgrade().is_some());
            drop(temporary);
            assert!(weak.upgrade().is_none());
            weak
        };
        cache.audio.insert(key, CommittedAudio {
            message: dead,
            clips: vec![Some(time)].into_boxed_slice(),
        });
        assert!(cache.audio_time(&item, 0).is_none());
        // The legitimate same-Arc record (and only it) still resolves; a missing clip is None.
        let clips = vec![
            Some(time),
            None,
            Some(AudioTime { position: 4, captured_us: 88, deadline_us: None }),
        ];
        cache.remember_audio(&item, clips);
        assert_eq!(cache.audio_time(&item, 0), Some(time));
        assert!(cache.audio_time(&item, 1).is_none());
        assert_eq!(cache.audio_time(&item, 2).unwrap().captured_us, 88);
        assert!(cache.audio_time(&item, 3).is_none());
        // `other` is live at a different address, so it still cannot see `item`'s record.
        assert!(cache.audio_time(&other, 0).is_none());
    }

    #[test]
    fn phase12_unshared_audio_fallback_is_fresh_but_equal() {
        let parts = [SuffixPart::Audio { url: "sound".into(), time: None }];
        let suffix = CommitSuffix::from_parts(parts.iter(), None).unwrap();
        let mut cache = CommitSuffixCache::default();
        let a = suffix.materialize_shared(&mut cache).unwrap();
        let b = suffix.materialize_shared(&mut cache).unwrap();
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(serde_json::to_string(a.as_ref()).unwrap(), serde_json::to_string(b.as_ref()).unwrap());
    }
    #[test]
    fn phase17_prepared_origin_token_is_weak_identity_of_same_arc_not_plain_url() {
        use crate::transport::{OriginToken, PreparedImageUrl};
        let image = || PreparedImage { url: "data:same-url".to_owned(), width: 1280, height: 720, pinned: true, captured_us: 1, annotations: Vec::new() };
        let block = Arc::new(PreparedBlock {
            feed: 1,
            sample: PreparedSample::Images(vec![image()]),
            prepared_us: 1,
            generation: 1,
        });
        let origin = ImageOrigin { source: Arc::clone(&block), image_index: 0, detail: None, evidence_key: image_evidence_key("data:same-url") };
        let token: OriginToken = origin.prepared_origin();
        let same_origin_token = origin.prepared_origin();
        assert!(token.same(&same_origin_token), "same immutable prepared block + index certifies identity");

        let other = Arc::new(PreparedBlock {
            feed: 1,
            sample: PreparedSample::Images(vec![image()]),
            prepared_us: 1,
            generation: 1,
        });
        let other_origin = ImageOrigin { source: Arc::clone(&other), image_index: 0, detail: None, evidence_key: image_evidence_key("data:same-url") };
        let other_token = other_origin.prepared_origin();
        assert!(!token.same(&other_token), "equal URL from a distinct prepared block is never the same origin");

        let weak = Arc::downgrade(&block);
        drop(origin);
        drop(same_origin_token);
        drop(block);
        assert!(weak.upgrade().is_none(), "origin tokens never keep the prepared image block alive");
        assert!(!token.same(&token), "dead weak origin cannot match even itself");
        drop(other_origin);
        drop(other);
        drop(other_token);
    }

    #[test]
    #[ignore = "Phase12 profiling microbench: run explicitly with --ignored --nocapture"]
    fn phase12_microbench_materialize_owned_vs_shared() {
        let url = "data:image/jpeg;base64,".to_owned() + &"A".repeat(598_000);
        let images: Vec<PreparedImage> = (0..8).map(|_| PreparedImage { url: url.clone(), width: 1280, height: 720, pinned: true, captured_us: 1, annotations: Vec::new() }).collect();
        let block = Arc::new(PreparedBlock { feed: 1, sample: PreparedSample::Images(images), prepared_us: 1, generation: 1 });
        let suffix = phase12_suffix(&block, None, Some("look at the screen"), &[0,1,2,3,4,5,6,7]);
        let _owned = suffix.materialize().unwrap();
        let mut cache = CommitSuffixCache::default();
        let _warm = suffix.materialize_shared(&mut cache).unwrap();
        let iters = 100usize;
        let mut owned = Vec::with_capacity(iters); let mut shared = Vec::with_capacity(iters);
        for _ in 0..iters { let t = std::time::Instant::now(); let v = suffix.materialize().unwrap(); owned.push(t.elapsed().as_micros() as u64); std::hint::black_box(v); }
        for _ in 0..iters { let t = std::time::Instant::now(); let v = suffix.materialize_shared(&mut cache).unwrap(); shared.push(t.elapsed().as_micros() as u64); std::hint::black_box(v); }
        for (name, v) in [("owned", &mut owned), ("shared_hit", &mut shared)] {
            v.sort_unstable(); let sum: u128 = v.iter().map(|x| *x as u128).sum();
            println!("PHASE12_MICRO {name} n={} p50={} p95={} p99={} max={} mean={:.2}", v.len(), v[v.len()/2], v[(v.len() as f64 * 0.95).ceil() as usize - 1], v[(v.len() as f64 * 0.99).ceil() as usize - 1], v.last().unwrap(), sum as f64 / v.len() as f64);
        }
    }

    #[test]
    fn phase50_item_of_reads_persisted_pinned_identity_and_old_history_stays_unpinned() {
        let history=json!({"role":"user","content":[
            {"type":"input_image","image_url":"data:true","pinned":true},
            {"type":"input_image","image_url":"data:false","pinned":false},
            {"type":"input_image","image_url":"data:old"}
        ]});
        let item=item_of(&history);
        let flags:Vec<bool>=item.images().map(|image|image.pinned).collect();
        assert_eq!(flags,vec![true,false,false],"only explicit true pins; false/absent old history stay unpinned");
        assert!(!item.pinned,"image pin is carried on ImageShape, not fabricated as whole-item pin");
        // The live request suffix stays provider-clean even though its budget part is pinned.
        let parts=vec![SuffixPart::Image{url:"data:live".to_owned(),origin:None,width:1,height:1,pinned:true,captured_us:1,annotations:Vec::new(),ephemeral:false}];
        let wire=suffix_item(parts,&mut ImageSlots::default(),false).unwrap();
        assert!(wire["content"][0].get("pinned").is_none(),"live suffix/wire image part has no host-only marker");
        // Provider-copy sanitizer removes archive marker without mutating its source.
        let stored=Value::Array(vec![history.clone()]);
        let body=crate::inference::Profile::default().request(stored.clone(),Vec::new());
        assert!(body["input"][0]["content"][0].get("pinned").is_none(),"provider copy strips host-only pinned metadata");
        assert_eq!(stored[0]["content"][0]["pinned"],json!(true),"source/history value still carries pinned identity");
    }

    #[test]
    fn evidence_precompute_keys_match_direct_real_url_hash_for_unicode_control_quoted_and_long_urls() {
        let long = format!("data:image/jpeg;base64,{}", "AbCdEfGh0123456789+/".repeat(30_000));
        let urls: Vec<String> = vec![
            "data:image/jpeg;base64,AA==".to_owned(),
            "data:image/png;base64,é控制\n\t\"\\".to_owned(),
            "provider://图像/\"quoted\"?x=1&y=\u{0}\u{1f}".to_owned(),
            "a".repeat(600),
            "data:image/jpeg;base64,AAAA".to_owned(),
            "data:image/jpeg;base64,AAAB".to_owned(),
            long,
        ];
        let images = urls.iter().map(|url| PreparedImage {
            url: url.clone(), width: 8, height: 8, pinned: false, captured_us: 11, annotations: Vec::new(),
        }).collect();
        let mut ready = PreparedInputs::new();
        ready.install(PreparedBlock { feed: 7, sample: PreparedSample::Images(images), prepared_us: 5, generation: 1 });
        let empty = PreparedInputs::new();
        let view = RoundInputs::new(&ready, &empty, 1);
        let entry = view.get_shared(7).expect("installed prepared entry");
        assert_eq!(entry.evidence.len(), urls.len());
        for (index, url) in urls.iter().enumerate() {
            let expected = image_evidence_key(url);
            let actual = entry.key(index).expect("one precomputed key per real image");
            assert_eq!((actual.hash, actual.len), (expected.hash, expected.len), "precomputed key differs bitwise at index {index}");
            assert_eq!(actual, expected);
            assert_eq!(actual.len, url.len());
        }
        // The shared-dispatch placeholder is an empty token; it is never the key source.
        let placeholder = String::with_capacity(1);
        assert_eq!(placeholder, "");
        assert_ne!(entry.key(0).expect("key"), image_evidence_key(&placeholder));
        assert_ne!(entry.key(0).expect("key"), image_evidence_key("token"));
        let PreparedSample::Images(source_images) = &entry.block.sample else { unreachable!() };
        assert_eq!(source_images[1].url, urls[1], "the sidecar must keep the real URL bytes");
    }

    #[test]
    fn evidence_precompute_sidecar_is_shared_across_handle_stores_and_equal_for_new_same_bytes_blocks() {
        let make_entry = |url: &str| PreparedEntry::new(PreparedBlock {
            feed: 3,
            sample: PreparedSample::Images(vec![PreparedImage {
                url: url.to_owned(), width: 8, height: 8, pinned: false, captured_us: 1, annotations: Vec::new(),
            }]),
            prepared_us: 1,
            generation: 1,
        });
        let first = make_entry("data:same-bytes");
        let second = make_entry("data:same-bytes");
        assert!(!Arc::ptr_eq(&first.block, &second.block), "new blocks are distinct immutable origins");
        assert!(!Arc::ptr_eq(&first.evidence, &second.evidence));
        assert_eq!(first.evidence.as_ref(), second.evidence.as_ref(), "same bytes + same hash function give equal keys");
        assert_eq!(first.key(0), Some(image_evidence_key("data:same-bytes")));
        let mut handle_a = PreparedInputs::new();
        let mut handle_b = PreparedInputs::new();
        handle_a.install_prepared(&first);
        handle_b.install_prepared(&first);
        let empty = PreparedInputs::new();
        let from_a = RoundInputs::new(&handle_a, &empty, 1).get_shared(3).expect("handle a entry");
        let from_b = RoundInputs::new(&handle_b, &empty, 1).get_shared(3).expect("handle b entry");
        assert!(Arc::ptr_eq(&from_a.block, &from_b.block), "both handles share the immutable block Arc");
        assert!(Arc::ptr_eq(&from_a.evidence, &from_b.evidence), "both handles share one precomputed sidecar Arc");
        assert_eq!(from_a.key(0), from_b.key(0));
        let mut public_install = PreparedInputs::new();
        public_install.install(PreparedBlock {
            feed: 3,
            sample: PreparedSample::Images(vec![PreparedImage {
                url: "data:same-bytes".to_owned(), width: 8, height: 8, pinned: false, captured_us: 1, annotations: Vec::new(),
            }]),
            prepared_us: 1,
            generation: 1,
        });
        let from_public = RoundInputs::new(&public_install, &empty, 1).get_shared(3).expect("public install entry");
        assert_eq!(from_public.key(0), from_a.key(0));
        assert!(!Arc::ptr_eq(&from_public.evidence, &from_a.evidence), "a separately installed block has its own sidecar");
        assert!(handle_a.remove(3));
        assert!(!handle_a.remove(3));
        assert!(handle_a.evidence_keys_for_test(3).is_none());
        assert_eq!(handle_b.get(3), Some(first.block.as_ref()));
        assert!(Arc::ptr_eq(&handle_b.evidence_keys_for_test(3).unwrap(), &first.evidence));
    }

    #[test]
    fn evidence_precompute_inputs_replace_drop_before_clear_and_inflight_origins_keep_their_keys() {
        let make_block = |feed: u32, generation: u64, url: &str| PreparedBlock {
            feed,
            sample: PreparedSample::Images(vec![PreparedImage {
                url: url.to_owned(), width: 1, height: 1, pinned: false, captured_us: 1, annotations: Vec::new(),
            }]),
            prepared_us: 1,
            generation,
        };
        let mut inputs = PreparedInputs::new();
        inputs.install(make_block(1, 1, "data:old-a"));
        inputs.install(make_block(2, 2, "data:live-b"));
        let empty = PreparedInputs::new();
        let old_origin = {
            let entry = RoundInputs::new(&inputs, &empty, 1).get_shared(1).expect("old entry");
            ImageOrigin {
                source: Arc::clone(&entry.block), image_index: 0, detail: None,
                evidence_key: entry.key(0).expect("old evidence key"),
            }
        };
        let old_weak = Arc::downgrade(&old_origin.source);
        assert_eq!(old_origin.evidence_key, image_evidence_key("data:old-a"));
        inputs.install(make_block(1, 3, "data:new-a"));
        let new_origin = {
            let entry = RoundInputs::new(&inputs, &empty, 1).get_shared(1).expect("new entry");
            assert_eq!(entry.key(0), Some(image_evidence_key("data:new-a")));
            ImageOrigin {
                source: Arc::clone(&entry.block), image_index: 0, detail: None,
                evidence_key: entry.key(0).expect("new evidence key"),
            }
        };
        assert!(old_weak.upgrade().is_some(), "an in-flight origin keeps its immutable block alive after replacement");
        assert_eq!(old_origin.as_ref(), "data:old-a");
        assert_eq!(old_origin.evidence_key, image_evidence_key("data:old-a"));
        assert_eq!(inputs.drop_before(3), 1);
        assert!(inputs.get(2).is_none(), "drop_before releases the older generation entry");
        assert!(inputs.get(1).is_some());
        inputs.clear();
        assert!(inputs.is_empty());
        assert_eq!(new_origin.as_ref(), "data:new-a");
        assert_eq!(new_origin.evidence_key, image_evidence_key("data:new-a"));
        assert_eq!(Arc::strong_count(&new_origin.source), 1, "clear drops the store's Arc, the in-flight origin keeps one");
        drop(new_origin);
        drop(old_origin);
        assert!(old_weak.upgrade().is_none(), "the replaced block is released once no in-flight origin holds it");
    }

    #[test]
    fn evidence_precompute_budget_keeps_keys_aligned_with_final_image_indices() {
        let urls = ["data:A", "data:B", "data:C"];
        let images = urls.iter().map(|url| PreparedImage {
            url: (*url).to_owned(), width: 1, height: 1, pinned: false, captured_us: 1, annotations: Vec::new(),
        }).collect();
        let mut ready = PreparedInputs::new();
        ready.install(PreparedBlock { feed: 1, sample: PreparedSample::Images(images), prepared_us: 1, generation: 1 });
        let empty = PreparedInputs::new();
        let view = RoundInputs::new(&ready, &empty, 1);
        let message = prompt::user_message(vec![
            prompt::image_part(urls[0].to_owned()),
            prompt::image_part(urls[1].to_owned()),
            prompt::image_part(urls[2].to_owned()),
        ]);
        let mut body = Profile::default().request(Value::Array(vec![message]), vec![]);
        let mut parts = suffix_parts(&mut body["input"][0], &view, &mut HashMap::new(), &mut VecDeque::new());
        assert_eq!(parts.len(), 3);
        for (index, part) in parts.iter().enumerate() {
            let SuffixPart::Image { origin: Some(origin), .. } = part else { panic!("image origin missing") };
            assert_eq!(origin.image_index, index);
            assert_eq!(origin.evidence_key, image_evidence_key(urls[index]));
            assert_eq!(origin.as_ref(), urls[index]);
        }
        let mut config = TriggerConfig::default();
        config.capture.budget.max_bytes = Some(12); // exactly two 6-byte image URLs
        let mut degradations = Vec::new();
        apply_image_budget(&mut parts, &config, &Default::default(), &ModelLimits::deepseek(), &mut degradations);
        assert_eq!(parts.len(), 2, "the oldest unpinned image is budget-dropped");
        let remaining: Vec<_> = parts.iter().filter_map(|part| match part {
            SuffixPart::Image { origin: Some(origin), .. } => Some((origin.image_index, origin.as_ref().to_owned(), origin.evidence_key)),
            _ => None,
        }).collect();
        assert_eq!(remaining.iter().map(|(index, _, _)| *index).collect::<Vec<_>>(), vec![1, 2]);
        for (_, url, key) in &remaining {
            assert_eq!(*key, image_evidence_key(url), "surviving suffix origin key must match its final sample URL");
        }
        assert!(!remaining.iter().any(|(_, _, key)| *key == image_evidence_key(urls[0])), "the dropped image's key is no longer present");
    }

    #[test]
    fn cached_budget_estimate_matches_full_recompute_across_history_tools_and_models() {
        let host = Host::new(
            super::super::config::HostConfig::default(),
            super::super::HostDeps::new(Arc::new(super::super::testing::RecordingDevice::new(
                super::super::testing::scene("https://example.com", 1, 1),
            ))),
        );
        let root = CachePoint::committed(
            vec![json!({"role": "system", "content": [{"type": "input_text", "text": "sys prompt"}]})],
            Vec::new(),
            Protocol::Functions,
        )
        .unwrap();
        let child = CachePoint::for_test_branch(
            &root,
            vec![
                Arc::new(json!({
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "look"},
                        {"type": "input_image", "image_url": "data:img", "detail": "low", "pinned": true}
                    ]
                })),
                Arc::new(json!({"role": "user", "content": "plain edit_as string"})),
                Arc::new(json!({"type": "function_call", "call_id": "c1", "arguments": "{\"x\":1}"})),
                Arc::new(json!({"type": "function_call_output", "call_id": "c1", "output": "ok"})),
            ],
        );
        let recipe = Recipe::for_test(child);
        let parts = vec![
            SuffixPart::Text { text: "hello 中文".into(), pinned: false },
            SuffixPart::Notice { text: "[HR_CLOCK] now_ms=10".into() },
            SuffixPart::Image {
                url: "data:img2".into(),
                origin: None,
                width: 640,
                height: 480,
                pinned: true,
                captured_us: 10,
                annotations: Vec::new(),
                ephemeral: false,
            },
        ];
        let tools_a = vec![
            json!({"type": "function", "name": "click", "description": "Click", "parameters": {"type": "object"}}),
            json!({"type": "function", "name": "move", "description": "Move pointer", "parameters": {"type": "object"}}),
        ];
        let tools_b = vec![
            json!({"type": "function", "name": "click", "description": "Click edited", "parameters": {"type": "object"}}),
        ];
        let path = history_shape(&recipe);
        for (tools, limits, max_out) in [
            (&tools_a, ModelLimits::deepseek(), Some(256)),
            (&tools_a, ModelLimits::deepseek(), Some(256)),
            (&tools_a, ModelLimits { context: 128, ..ModelLimits::deepseek() }, Some(64)),
            (&tools_b, ModelLimits::deepseek(), None),
            (&Vec::new(), ModelLimits::deepseek(), None),
        ] {
            let cached = estimate_cached(&host, &recipe, &parts, tools, max_out, &limits);
            let plain = estimate(&path, &parts, tools, max_out, &limits);
            assert_eq!(cached, plain);
        }

        // Replaced CachePoint branches never alias old cache entries, and
        // degrade_suffix produces identical reports through estimate_cached.
        drop(recipe);
        let alt = CachePoint::for_test_branch(
            &root,
            vec![Arc::new(json!({"role": "user", "content": "much longer replacement content that adds extra tokens"}))],
        );
        let alt_recipe = Recipe::for_test(alt);
        let alt_path = history_shape(&alt_recipe);
        let tight = ModelLimits { context: 200, ..ModelLimits::deepseek() };
        let mut degradable = parts.clone();
        let mut report = estimate_cached(&host, &alt_recipe, &degradable, &tools_a, None, &tight);
        let dropped = degrade_suffix(&host, &alt_recipe, &mut degradable, &tools_a, None, &tight, budget::RequestExtras::default(), &mut report);
        assert_eq!(dropped, 1, "unpinned text part is dropped to try to fit tight context");
        assert_eq!(report, estimate(&alt_path, &degradable, &tools_a, None, &tight));
    }

    #[test]
    fn capture_image_budget_trims_past_4096_unpinned_images_without_blaming_pinned() {
        let limits = ModelLimits::deepseek();
        let mut config = TriggerConfig::default();
        config.capture.budget.max_images = Some(1);
        let image = |index: usize, pinned: bool| SuffixPart::Image {
            url: format!("data:image/png;base64,{index}"),
            origin: None,
            width: 1,
            height: 1,
            pinned,
            captured_us: index as u64,
            annotations: Vec::new(),
            ephemeral: false,
        };
        let mut parts: Vec<SuffixPart> = (0..5000).map(|index| image(index, false)).collect();
        let mut degradations = Vec::new();
        apply_image_budget(&mut parts, &config, &Default::default(), &limits, &mut degradations);
        assert_eq!(parts.len(), 1, "a one-image budget must trim all 4999 oldest unpinned images");
        assert!(matches!(&parts[0], SuffixPart::Image { url, .. } if url == "data:image/png;base64,4999"), "the newest image survives");
        assert!(degradations.iter().any(|degradation| matches!(degradation, Degradation::ImageBudget { dropped: 4999, reason, .. } if !reason.contains("every remaining image is pinned"))), "degradation reports the actual drop count, not pinned: {degradations:?}");
        assert!(!degradations.iter().any(|degradation| degradation.reason().contains("cannot be met")), "the budget is met: {degradations:?}");

        // Genuinely pinned images cannot be dropped; that report stays accurate.
        let mut pinned = vec![image(1, true), image(2, true)];
        let mut degradations = Vec::new();
        apply_image_budget(&mut pinned, &config, &Default::default(), &limits, &mut degradations);
        assert_eq!(pinned.len(), 2, "pinned images are never removed");
        assert!(degradations.iter().any(|degradation| match degradation {
            Degradation::ImageBudget { dropped: 0, reason, .. } => reason.contains("every remaining image is pinned"),
            _ => false,
        }), "only a truly all-pinned set carries the pinned reason: {degradations:?}");
    }

    #[test]
    fn trim_images_uses_bounded_measure_passes() {
        let image = |index: usize, pinned: bool| SuffixPart::Image {
            url: format!("data:image/png;base64,{index}"),
            origin: None,
            width: 1,
            height: 1,
            pinned,
            captured_us: index as u64,
            annotations: Vec::new(),
            ephemeral: false,
        };
        let mut parts: Vec<SuffixPart> = (0..5000).map(|index| image(index, false)).collect();
        let calls = std::cell::Cell::new(0usize);
        let measure = |part: &SuffixPart| {
            calls.set(calls.get() + 1);
            u64::from(part.is_image())
        };
        assert!(trim_images(&mut parts, 1, measure));
        assert_eq!(parts.len(), 1);
        assert!(
            matches!(&parts[0], SuffixPart::Image { url, .. } if url == "data:image/png;base64,4999")
        );
        assert!(
            calls.get() <= 2,
            "measure passes must be bounded, not one per removed image: {} calls for 5000 images",
            calls.get()
        );

        // The oldest pinned image stays while the newest unpinned image fills
        // the remaining budget; no pinned image is blamed for the trim.
        let mut mixed = vec![image(0, true)];
        mixed.extend((1..=5000).map(|index| image(index, false)));
        let mixed_calls = std::cell::Cell::new(0usize);
        let measure_mixed = |part: &SuffixPart| {
            mixed_calls.set(mixed_calls.get() + 1);
            u64::from(part.is_image())
        };
        assert!(trim_images(&mut mixed, 2, measure_mixed));
        assert_eq!(mixed.len(), 2);
        assert!(
            matches!(&mixed[0], SuffixPart::Image { url, pinned: true, .. } if url == "data:image/png;base64,0"),
            "the oldest pinned image survives"
        );
        assert!(
            matches!(&mixed[1], SuffixPart::Image { url, pinned: false, .. } if url == "data:image/png;base64,5000"),
            "the newest unpinned image survives"
        );
        assert!(
            mixed_calls.get() <= 3,
            "one pinned measure plus newest unpinned images until the budget fills: {} calls",
            mixed_calls.get()
        );

        // All pinned images stay, and the budget is reported unmet.
        let mut pinned = vec![image(1, true), image(2, true)];
        let pinned_calls = std::cell::Cell::new(0usize);
        let measure_pinned = |part: &SuffixPart| {
            pinned_calls.set(pinned_calls.get() + 1);
            u64::from(part.is_image())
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
        let image = |index: usize, pinned: bool| SuffixPart::Image {
            url: format!("data:image/png;base64,{index}"),
            origin: None,
            width: 1,
            height: 1,
            pinned,
            captured_us: index as u64,
            annotations: Vec::new(),
            ephemeral: false,
        };
        let mut no_images = vec![
            SuffixPart::Text {
                text: "keep".into(),
                pinned: false,
            },
            SuffixPart::Notice {
                text: "[HR_CLOCK] now_ms=10".into(),
            },
            SuffixPart::Audio {
                url: "sound".into(),
                time: None,
            },
        ];
        let before = no_images.clone();
        let no_image_calls = std::cell::Cell::new(0usize);
        let measure_no_images = |part: &SuffixPart| {
            no_image_calls.set(no_image_calls.get() + 1);
            u64::from(part.is_image())
        };
        assert!(trim_images(&mut no_images, 0, measure_no_images));
        assert_eq!(no_images, before);
        assert_eq!(
            no_image_calls.get(),
            0,
            "non-image suffix parts need no image measure"
        );
        let mut empty: Vec<SuffixPart> = Vec::new();
        let empty_calls = std::cell::Cell::new(0usize);
        let measure_empty = |part: &SuffixPart| {
            empty_calls.set(empty_calls.get() + 1);
            u64::from(part.is_image())
        };
        assert!(trim_images(&mut empty, 0, measure_empty));
        assert!(empty.is_empty());
        assert_eq!(empty_calls.get(), 0);

        // All pinned images stay when they exactly meet or stay under the limit.
        let mut at_limit = vec![image(1, true), image(2, true)];
        let at_limit_calls = std::cell::Cell::new(0usize);
        let measure_at_limit = |part: &SuffixPart| {
            at_limit_calls.set(at_limit_calls.get() + 1);
            u64::from(part.is_image())
        };
        assert!(trim_images(&mut at_limit, 2, measure_at_limit));
        assert_eq!(at_limit.len(), 2, "pinned images exactly at the limit stay");
        assert_eq!(at_limit_calls.get(), 2);
        let mut under = vec![image(1, true)];
        assert!(trim_images(&mut under, 2, |_| 1));
        assert_eq!(under.len(), 1, "pinned images under the limit stay");

        // Pinned in the middle: keep the pinned image and the newest unpinned image.
        let mut middle = vec![image(1, false), image(2, true), image(3, false)];
        let middle_calls = std::cell::Cell::new(0usize);
        let measure_middle = |part: &SuffixPart| {
            middle_calls.set(middle_calls.get() + 1);
            u64::from(part.is_image())
        };
        assert!(trim_images(&mut middle, 2, measure_middle));
        assert_eq!(middle.len(), 2);
        assert!(
            matches!(&middle[0], SuffixPart::Image { url, pinned: true, .. } if url == "data:image/png;base64,2")
        );
        assert!(
            matches!(&middle[1], SuffixPart::Image { url, pinned: false, .. } if url == "data:image/png;base64,3")
        );
        assert_eq!(
            middle_calls.get(),
            3,
            "one pinned plus both unpinned images scanned"
        );

        // A pinned middle image alone over budget keeps every pinned image and fails closed.
        let mut pinned_only = vec![image(1, false), image(2, true), image(3, false)];
        assert!(!trim_images(&mut pinned_only, 0, |_| 1));
        assert_eq!(pinned_only.len(), 1);
        assert!(
            matches!(&pinned_only[0], SuffixPart::Image { url, pinned: true, .. } if url == "data:image/png;base64,2")
        );
    }

    #[test]
    fn trim_images_uses_checked_measure_sums() {
        let image = |url: &str, pinned: bool| SuffixPart::Image {
            url: url.to_owned(),
            origin: None,
            width: 1,
            height: 1,
            pinned,
            captured_us: 0,
            annotations: Vec::new(),
            ephemeral: false,
        };
        let cost = |part: &SuffixPart| match part {
            SuffixPart::Image { url, .. } if url == "max" => u64::MAX,
            SuffixPart::Image { .. } => 1,
            SuffixPart::Text { .. } | SuffixPart::Notice { .. } | SuffixPart::Audio { .. } => 0,
        };

        // Adding the oldest unpinned u64::MAX image overflows; it is dropped, newest survives.
        let mut overflow = vec![image("max", false), image("newest", false)];
        assert!(trim_images(&mut overflow, u64::MAX, cost));
        assert_eq!(overflow.len(), 1);
        assert!(matches!(&overflow[0], SuffixPart::Image { url, .. } if url == "newest"));

        // A single unpinned image exactly at u64::MAX still fits without overflowing.
        let mut exact = vec![image("max", false)];
        assert!(trim_images(&mut exact, u64::MAX, cost));
        assert_eq!(exact.len(), 1);

        // Two pinned u64::MAX images overflow the pinned sum: keep them and fail closed.
        let mut pinned_overflow = vec![image("max", true), image("max", true)];
        assert!(!trim_images(&mut pinned_overflow, u64::MAX, cost));
        assert_eq!(pinned_overflow.len(), 2);

        // Pinned at u64::MAX plus an unpinned image overflows; only the unpinned image goes.
        let mut pinned_plus = vec![image("max", true), image("newest", false)];
        assert!(trim_images(&mut pinned_plus, u64::MAX, cost));
        assert_eq!(pinned_plus.len(), 1);
        assert!(
            matches!(&pinned_plus[0], SuffixPart::Image { url, pinned: true, .. } if url == "max")
        );
    }

    fn extras_budget_fixture() -> (Host, Recipe) {
        let host = Host::new(
            super::super::config::HostConfig::default(),
            super::super::HostDeps::new(Arc::new(super::super::testing::RecordingDevice::new(
                super::super::testing::scene("https://example.com", 1, 1),
            ))),
        );
        let root = CachePoint::committed(
            vec![json!({"role": "system", "content": [{"type": "input_text", "text": "sys prompt"}]})],
            Vec::new(),
            Protocol::Functions,
        )
        .unwrap();
        let child = CachePoint::for_test_branch(
            &root,
            vec![Arc::new(json!({"role": "user", "content": "history content"}))],
        );
        (host, Recipe::for_test(child))
    }

    #[test]
    fn protocol_instructions_are_charged_on_identical_inputs_with_hint_text_deltas() {
        let (host, recipe) = extras_budget_fixture();
        let parts = vec![SuffixPart::Text { text: "look at the screen".into(), pinned: false }];
        let tools = vec![
            json!({"type": "function", "name": "click", "description": "Click", "parameters": {"type": "object"}}),
            json!({"type": "function", "name": "move", "description": "Move", "parameters": {"type": "object"}}),
        ];
        let limits = ModelLimits {
            context: 1_000_000,
            max_output: 24,
            default_output: 24,
            ..ModelLimits::deepseek()
        };
        let instructions = |protocol: Protocol, hint: bool| {
            Profile { protocol, ..Profile::default() }
                .request_with_renewal(json!([]), Vec::new(), hint)["instructions"]
                .as_str()
                .map(str::to_owned)
        };
        let report = |protocol: Protocol, hint: bool, limits: &ModelLimits| {
            let text = instructions(protocol, hint);
            estimate_cached_with(
                &host,
                &recipe,
                &parts,
                &tools,
                Some(24),
                limits,
                budget::RequestExtras { instructions: text.as_deref(), ..Default::default() },
            )
        };
        let functions = report(Protocol::Functions, false, &limits);
        assert_eq!(
            functions,
            estimate(&history_shape(&recipe), &parts, &tools, Some(24), &limits),
            "Functions carries no instructions and keeps its exact previous budget"
        );
        assert_eq!(
            functions.section(crate::budget::SectionKind::Framing),
            limits.text.per_request
        );
        for protocol in [Protocol::Compact, Protocol::Symbols] {
            let false_text = instructions(protocol, false).expect("protocol instructions");
            let true_text = instructions(protocol, true).expect("protocol instructions");
            match protocol {
                Protocol::Compact => {
                    assert!(true_text.ends_with(" R;"), "Compact hint adds renew grammar: {true_text}");
                    assert!(!false_text.contains(" R;"), "Compact without hint omits renew grammar: {false_text}");
                }
                Protocol::Symbols => {
                    assert!(true_text.contains("Append + to renew."), "Symbols hint adds renew text: {true_text}");
                    assert!(!false_text.contains("Append + to renew."), "Symbols without hint omits renew text: {false_text}");
                }
                Protocol::Functions => unreachable!(),
            }
            let false_report = report(protocol, false, &limits);
            let true_report = report(protocol, true, &limits);
            for (hint, text, rep) in [(false, &false_text, &false_report), (true, &true_text, &true_report)] {
                let text_tokens = limits.text.text_tokens(text);
                assert!(text_tokens > 0, "{protocol:?} hint={hint} instructions are non-empty");
                assert_eq!(
                    rep.total_tokens,
                    functions.total_tokens + text_tokens,
                    "{protocol:?} hint={hint} charges exactly the instructions text with identical tools/suffix"
                );
                assert_eq!(
                    rep.section(crate::budget::SectionKind::Framing),
                    limits.text.per_request + text_tokens,
                    "{protocol:?} hint={hint} instructions live in fixed framing"
                );
                assert_eq!(rep.text_tokens, functions.text_tokens, "instructions do not inflate suffix text");
                assert_eq!(rep.suffix, functions.suffix, "suffix blocks are identical across protocols");
                assert_eq!(rep.tools, functions.tools, "tool catalog is identical across protocols");
                assert_eq!(
                    rep.sections.iter().map(|section| section.tokens).sum::<u64>(),
                    rep.total_tokens,
                    "{protocol:?} hint={hint} section sum stays exact"
                );
            }
            let hint_delta = true_report.total_tokens - false_report.total_tokens;
            let text_delta = limits.text.text_tokens(&true_text) - limits.text.text_tokens(&false_text);
            assert!(hint_delta > 0, "{protocol:?} hint=true text costs more than hint=false");
            assert_eq!(
                hint_delta, text_delta,
                "{protocol:?} hint=true/false budget difference equals the exact text token difference"
            );
            assert_eq!(
                true_report.section(crate::budget::SectionKind::Framing)
                    - false_report.section(crate::budget::SectionKind::Framing),
                text_delta
            );

            // The context that exactly fits Functions rejects both hint states.
            let tight = ModelLimits { context: functions.total_tokens, ..limits.clone() };
            let functions_tight = report(Protocol::Functions, false, &tight);
            assert!(functions_tight.fits, "Functions fits the tight window");
            assert_eq!(functions_tight.total_tokens, tight.context);
            for (hint, text) in [(false, &false_text), (true, &true_text)] {
                let rep = report(protocol, hint, &tight);
                assert!(!rep.fits, "{protocol:?} hint={hint} is rejected in the Functions-only window");
                assert_eq!(rep.over_tokens, limits.text.text_tokens(text));
            }
        }
    }

    #[test]
    fn voice_without_real_suffix_shares_notice_envelope_and_empty_payload_charges_only_envelope() {
        let (host, recipe) = extras_budget_fixture();
        let parts = vec![SuffixPart::Notice { text: "[HR_CLOCK] now_ms=10".into() }];
        let tools: Vec<Value> = Vec::new();
        let limits = ModelLimits {
            context: 1_000_000,
            max_output: 24,
            default_output: 24,
            ..ModelLimits::deepseek()
        };
        let rule = limits.text;
        let voice = "{\"voice_query\":{\"text\":\"open settings\"}}";
        let estimate_extras = |appended_user_text, suffix_message_present, limits: &ModelLimits| {
            estimate_cached_with(
                &host,
                &recipe,
                &parts,
                &tools,
                Some(24),
                limits,
                budget::RequestExtras {
                    instructions: None,
                    appended_user_text,
                    suffix_message_present,
                },
            )
        };
        let base = estimate_extras(None, false, &limits);
        assert_eq!(base, estimate_cached(&host, &recipe, &parts, &tools, Some(24), &limits));
        let voice_no_suffix = estimate_extras(Some(voice), false, &limits);
        let expected_no_suffix = rule.per_block + rule.text_tokens(voice);
        assert_eq!(
            voice_no_suffix.total_tokens - base.total_tokens,
            expected_no_suffix,
            "suffix_message_present=false joins the notice message and adds no per-item envelope"
        );
        assert_eq!(voice_no_suffix.branch.suffix_tokens - base.branch.suffix_tokens, expected_no_suffix);
        assert_eq!(voice_no_suffix.text_tokens - base.text_tokens, rule.text_tokens(voice));
        assert_eq!(voice_no_suffix.overhead_tokens - base.overhead_tokens, rule.per_block);
        assert_eq!(
            voice_no_suffix.sections.iter().map(|section| section.tokens).sum::<u64>(),
            voice_no_suffix.total_tokens
        );
        assert_ne!(
            voice_no_suffix.total_tokens - base.total_tokens,
            rule.per_item + rule.per_block + rule.text_tokens(voice),
            "no-suffix voice must not double-charge the shared per-item envelope"
        );
        let voice_with_suffix = estimate_extras(Some(voice), true, &limits);
        assert_eq!(
            voice_with_suffix.total_tokens - voice_no_suffix.total_tokens,
            rule.per_item,
            "a real suffix message adds the extra per-item envelope for the voice message"
        );

        let empty_with_suffix = estimate_extras(Some(""), true, &limits);
        assert_eq!(
            empty_with_suffix.total_tokens - base.total_tokens,
            rule.per_item + rule.per_block,
            "an empty payload still appends a user message and block envelope"
        );
        assert_eq!(empty_with_suffix.text_tokens, base.text_tokens, "empty payload adds zero text tokens");
        let empty_no_suffix = estimate_extras(Some(""), false, &limits);
        assert_eq!(
            empty_no_suffix.total_tokens - base.total_tokens,
            rule.per_block,
            "empty payload without a real suffix reuses the notice item envelope"
        );
    }

    #[test]
    fn instructions_and_voice_are_both_charged_and_huge_or_saturating_inputs_never_fit() {
        let (host, recipe) = extras_budget_fixture();
        let parts = vec![SuffixPart::Text { text: "look".into(), pinned: false }];
        let tools = vec![json!({"type": "function", "name": "click", "description": "Click", "parameters": {"type": "object"}})];
        let limits = ModelLimits {
            context: 1_000_000,
            max_output: 24,
            default_output: 24,
            ..ModelLimits::deepseek()
        };
        let rule = limits.text;
        let instructions = "Actions first. Commands only. No labels or commentary. Each command ends with ;. Raw grammar: C x y; S text; A id;";
        let voice = "{\"voice_query\":{\"text\":\"open settings\"}}";
        let report = |instructions: Option<&str>, appended_user_text: Option<&str>, limits: &ModelLimits| {
            estimate_cached_with(
                &host,
                &recipe,
                &parts,
                &tools,
                Some(24),
                limits,
                budget::RequestExtras {
                    instructions,
                    appended_user_text,
                    suffix_message_present: true,
                },
            )
        };
        let base = report(None, None, &limits);
        let instructions_only = report(Some(instructions), None, &limits);
        let voice_only = report(None, Some(voice), &limits);
        let combined = report(Some(instructions), Some(voice), &limits);
        let instruction_tokens = rule.text_tokens(instructions);
        let voice_tokens = rule.per_item + rule.per_block + rule.text_tokens(voice);
        assert_eq!(instructions_only.total_tokens - base.total_tokens, instruction_tokens);
        assert_eq!(voice_only.total_tokens - base.total_tokens, voice_tokens);
        assert_eq!(
            combined.total_tokens - base.total_tokens,
            instruction_tokens + voice_tokens,
            "instructions and voice are both charged exactly once"
        );
        assert_eq!(
            combined.total_tokens,
            instructions_only.total_tokens + voice_only.total_tokens - base.total_tokens,
            "the two fixed extras add linearly"
        );
        assert_eq!(
            combined.section(crate::budget::SectionKind::Framing),
            rule.per_request + instruction_tokens
        );
        assert_eq!(combined.branch.suffix_tokens, voice_only.branch.suffix_tokens);
        assert_eq!(
            combined.fixed_tokens(),
            base.fixed_tokens() + instruction_tokens + voice_tokens,
            "compaction cannot free either fixed extra"
        );
        assert_eq!(
            combined.sections.iter().map(|section| section.tokens).sum::<u64>(),
            combined.total_tokens
        );

        let tight = ModelLimits { context: base.total_tokens, ..limits.clone() };
        let combined_tight = report(Some(instructions), Some(voice), &tight);
        assert!(!combined_tight.fits, "the original window rejects instructions+voice");
        assert_eq!(combined_tight.over_tokens, instruction_tokens + voice_tokens);
        let huge = "x".repeat(100_000);
        let huge_window = ModelLimits { context: base.total_tokens + 10, ..limits.clone() };
        let huge_report = report(Some(instructions), Some(&huge), &huge_window);
        let huge_cost = instruction_tokens + rule.per_item + rule.per_block + rule.text_tokens(&huge);
        assert_eq!(huge_report.total_tokens, base.total_tokens + huge_cost);
        assert!(!huge_report.fits, "a huge payload exceeds the window that fit the base request");
        assert_eq!(huge_report.over_tokens, huge_report.total_tokens - huge_report.limit);

        let saturated_limits = ModelLimits {
            context: 100,
            max_output: 24,
            default_output: 24,
            text: crate::budget::TextRule {
                per_request: u64::MAX,
                per_item: u64::MAX,
                per_block: u64::MAX,
                ..rule
            },
            ..limits.clone()
        };
        let saturated = report(Some(instructions), Some(voice), &saturated_limits);
        assert!(!saturated.fits, "saturating arithmetic never wraps into a fit");
        assert_eq!(saturated.total_tokens, u64::MAX);
        assert_eq!(saturated.input_tokens, u64::MAX);
        assert_eq!(saturated.over_tokens, u64::MAX - 100);
    }
}
