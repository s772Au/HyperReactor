//! Opt-in shadow validation of `request_cache` inside production assembly.
//!
//! When a host enables this mode, `host::assembly` additionally builds the
//! round through [`crate::request_cache::AssemblyCache`] and compares that
//! candidate byte for byte (against the authoritative `ModelRequest` as
//! `transport::build_body` serializes it) and budget for budget (against the
//! host's full estimate). Nothing here sends: the authoritative request is
//! still the only one dispatched. A difference is counted, the cache is
//! cleared, and the next round is built again from its inputs. A cache error
//! is likewise counted and never becomes an assembly error.
//!
//! Default is off. The flags, versions and reader scopes below are host-owned;
//! `request_cache` itself still trusts the caller to reuse a version only for
//! the same content. That trust is bounded here by:
//!
//! * history: the identity of the immutable `Arc<CachePoint>` (a new point is
//!   a new version; an old allocation cannot be recycled while its `Weak` is
//!   held, and versions whose point is no longer alive are pruned every round).
//!   Values are cloned and normalised exactly like the owned provider copy in
//!   `Profile::request_with_renewal` (host-only `pinned` stripped from history
//!   `input_image` parts); the stored `CachePoint` itself is never modified;
//! * tools: the serialized tool catalog, looked up by hash and checked against
//!   a stored byte witness, so a hash collision gets a fresh version instead of
//!   reusing another catalog;
//! * readers: one id per Trigger source slot, part of every `SegmentKey`;
//! * suffix and request header: never cached. The volatile clock/Grace notice
//!   is excluded from both the candidate and the compared request, as it is
//!   appended by `host::llm` after assembly.
//!
//! Rounds whose request is not representable by the cache module's wire layout
//! are counted as ineligible and keep the authoritative path: protocol
//! `instructions`, shared-dispatch image slots, audio, annotated images, image
//! detail hints, an explicit empty tools array, reader ids outside the module's
//! range, and a transport that does not declare its tool-forwarding policy
//! (`ModelTransport::sends_tools` returning `None`). Whole-item string content
//! (the shape `history::edit_as` produces) is estimated by `request_cache` like
//! the host's `item_of`. See `docs/REQUEST-ASSEMBLY.md` section 10.

use super::Host;
use crate::{
    budget::{BudgetReport, ModelLimits},
    prompt::{CachePoint, Recipe},
    request_cache::{
        AssembledRequest, AssemblyCache, BudgetSummary, DegradeRules, MAX_READERS, Parts, Readable,
        Segment, SegmentKind, SuffixBlock,
    },
    transport::{ModelRequest, ProviderConfig, build_body},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

const HISTORY: SegmentKind = SegmentKind::History;
const TOOLS: SegmentKind = SegmentKind::Tools;

/// Host-owned opt-in shadow mode. One cache per model name; every segment key
/// also carries the reader scope, so two principals never share an entry.
pub(crate) struct RequestCacheShadow {
    enabled: AtomicBool,
    state: Mutex<ShadowState>,
}

impl Default for RequestCacheShadow {
    fn default() -> Self {
        Self { enabled: AtomicBool::new(false), state: Mutex::new(ShadowState::default()) }
    }
}

/// What the opt-in shadow validation has done so far on one host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestCacheShadowStats {
    /// Whether the host has enabled shadow validation.
    pub enabled: bool,
    /// Rounds whose candidate reached the post-`check_dispatch` comparison.
    /// A round rejected by `check_dispatch` is not counted here.
    pub eligible: u64,
    /// Eligible rounds whose candidate bytes and budget both matched.
    pub matches: u64,
    /// Eligible rounds that differed from the authoritative request. The
    /// authoritative request was still the one sent and the cache was cleared.
    pub mismatches: u64,
    /// Rounds skipped before a candidate was built because their request is not
    /// cache-representable (or rejected by a guard such as an undeclared tool
    /// policy); they never touch a cache entry.
    pub ineligible: u64,
    /// Shadow errors: candidate assembly refusals, or failures to build the
    /// expected wire body. Assembly errors occur before `eligible`; comparison
    /// errors occur inside `eligible`. Every error clears the shadow caches.
    pub errors: u64,
    /// Segment cache hits (a version and scope already present).
    pub hits: u64,
    /// Segments serialized for a new key.
    pub builds: u64,
    /// Segments whose estimate was derived again for changed model limits.
    pub reestimates: u64,
    /// Versions reused for different content and replaced.
    pub collisions: u64,
    /// Entries dropped by pruning or by clearing after a mismatch.
    pub invalidations: u64,
    /// Candidate assemblies recorded by the shadow cache. A round rejected by
    /// `check_dispatch` after candidate construction is not `eligible`, so this
    /// may be larger than `matches + mismatches`.
    pub assemblies: u64,
    /// Bytes written into candidate buffers.
    pub copied_bytes: u64,
    /// Bytes of those buffers that came from serializing the suffix.
    pub suffix_bytes: u64,
    /// Segment entries currently held across all model caches.
    pub entries: usize,
    /// Serialized fragment bytes currently held across all model caches.
    ///
    /// This reports residency for the opt-in shadow validator. It does not
    /// impose eviction because the host must retain every live checkpoint
    /// needed by its active recipes.
    pub resident_bytes: usize,
    /// Model caches currently held.
    pub caches: usize,
    /// Why the most recent round was ineligible.
    pub last_ineligible: Option<String>,
    /// The first byte or budget difference of the most recent mismatch.
    pub last_mismatch: Option<String>,
    /// The most recent candidate assembly or comparison error.
    pub last_error: Option<String>,
}

#[derive(Default)]
struct ShadowState {
    caches: HashMap<String, ModelCache>,
    eligible: u64,
    matches: u64,
    mismatches: u64,
    ineligible: u64,
    errors: u64,
    last_ineligible: Option<String>,
    last_mismatch: Option<String>,
    last_error: Option<String>,
    /// Model cache used by the most recent candidate-producing round (test hook only).
    last_model: Option<String>,
}

struct ModelCache {
    cache: AssemblyCache,
    limits: ModelLimits,
    history: HashMap<usize, (Weak<CachePoint>, u64)>,
    next_history: u64,
    tools_witness: HashMap<u64, Vec<ToolWitness>>,
    next_tools: u64,
    /// Last successfully assembled round's reader/versions (test hook only).
    last_reader: u32,
    last_history: Option<u64>,
    last_tools: Option<u64>,
}

impl ModelCache {
    fn new(limits: &ModelLimits) -> Self {
        Self {
            cache: AssemblyCache::new(),
            limits: limits.clone(),
            history: HashMap::new(),
            next_history: 1,
            tools_witness: HashMap::new(),
            next_tools: 1,
            last_reader: 0,
            last_history: None,
            last_tools: None,
        }
    }
}

struct ToolWitness {
    version: u64,
    fragment: Arc<str>,
}

/// One candidate produced by the shadow path, still to be compared with the
/// authoritative request that assembly already built.
pub(crate) struct PreparedShadow {
    bytes: Vec<u8>,
    budget: BudgetSummary,
    plain_budget: BudgetSummary,
    /// The real transport's tool-forwarding policy at candidate build time.
    send_tools: bool,
}

/// Everything the shadow path needs from one final assembly attempt. All
/// fields are borrowed from the authoritative round; nothing is captured.
pub(crate) struct ShadowAttempt<'a> {
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub max_output: Option<u32>,
    pub tool_choice: Option<&'a str>,
    pub send_tools: bool,
    /// `transport.sends_tools(provider, model)` answered `Some(_)`; a transport
    /// that does not declare its policy is ineligible instead of guessed.
    pub tool_policy_known: bool,
    pub instructions: Option<&'a str>,
    pub tools: &'a [Value],
    pub tools_present: bool,
    pub reader: u32,
    pub shared_images: bool,
    pub recipe: &'a Recipe,
    /// Final suffix blocks (no `Notice`) or the reason one is not representable.
    pub suffix: Option<Vec<SuffixBlock<'a>>>,
    pub suffix_ineligible: Option<&'static str>,
    /// The host's full estimate of the same final parts, without the notice.
    pub plain_report: &'a BudgetReport,
    pub limits: &'a ModelLimits,
}

fn lock_shadow(shadow: &RequestCacheShadow) -> std::sync::MutexGuard<'_, ShadowState> {
    shadow.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn mark_ineligible(state: &mut ShadowState, reason: &'static str) -> Option<PreparedShadow> {
    state.ineligible += 1;
    state.last_ineligible = Some(reason.to_owned());
    None
}

/// Build one candidate from the final suffix the host would send. Returns
/// `None` when shadow mode is off, the request is not representable, or the
/// cache module refused to assemble it; stats record which of those happened.
pub(crate) fn prepare_shadow(host: &Host, attempt: ShadowAttempt<'_>) -> Option<PreparedShadow> {
    if !host.request_cache_shadow_enabled() {
        return None;
    }
    let mut state = lock_shadow(&host.request_cache_shadow);
    if attempt.instructions.is_some() {
        return mark_ineligible(&mut state, "protocol instructions are not cache-representable");
    }
    if attempt.shared_images {
        return mark_ineligible(&mut state, "shared-dispatch image slots are not cache-representable yet");
    }
    if attempt.reader >= MAX_READERS {
        return mark_ineligible(&mut state, "reader id is outside request_cache's range");
    }
    if !attempt.tool_policy_known {
        return mark_ineligible(
            &mut state,
            "the transport does not declare whether it forwards tools",
        );
    }
    let suffix = match attempt.suffix.as_deref() {
        Some(suffix) => suffix,
        None => {
            return mark_ineligible(
                &mut state,
                attempt.suffix_ineligible.unwrap_or("suffix is not cache-representable"),
            );
        }
    };
    if attempt.send_tools && attempt.tools_present && attempt.tools.is_empty() {
        return mark_ineligible(&mut state, "an explicit empty tools array is omitted by request_cache");
    }
    if !attempt.send_tools && !attempt.tools.is_empty() {
        return mark_ineligible(&mut state, "provider tool suppression does not match the host budget");
    }
    let attempted = if let Some(cache) = state.caches.get_mut(attempt.model) {
        assemble_candidate(cache, &attempt, suffix)
    } else {
        let model = attempt.model.to_owned();
        let cache = state
            .caches
            .entry(model)
            .or_insert_with(|| ModelCache::new(attempt.limits));
        assemble_candidate(cache, &attempt, suffix)
    };
    match attempted {
        Ok(assembled) => {
            if state.last_model.as_deref() != Some(attempt.model) {
                state.last_model = Some(attempt.model.to_owned());
            }
            Some(PreparedShadow {
                bytes: assembled.bytes,
                budget: assembled.budget,
                plain_budget: BudgetSummary::from_report(attempt.plain_report),
                send_tools: attempt.send_tools,
            })
        }
        Err(reason) => {
            state.errors += 1;
            state.last_error = Some(reason);
            clear_shadow_caches(&mut state);
            None
        }
    }
}

fn history_version(cache: &mut ModelCache, point: &Arc<CachePoint>) -> u64 {
    let pointer = Arc::as_ptr(point) as usize;
    if let Some((weak, version)) = cache.history.get(&pointer)
        && weak.upgrade().is_some_and(|strong| Arc::ptr_eq(&strong, point))
    {
        return *version;
    }
    let version = cache.next_history;
    cache.next_history = cache.next_history.wrapping_add(1);
    cache.history.insert(pointer, (Arc::downgrade(point), version));
    version
}

/// Comma-joined compact JSON of a value slice, byte-identical to the fragment
/// `request_cache::Segment::build` produces.
fn serialized_fragment_bytes(values: &[Value]) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            buf.push(b',');
        }
        serde_json::to_writer(&mut buf, value).expect("serializing a JSON value into memory cannot fail");
    }
    buf
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn assemble_candidate(
    cache: &mut ModelCache,
    attempt: &ShadowAttempt<'_>,
    suffix: &[SuffixBlock<'_>],
) -> Result<AssembledRequest, String> {
    let limits = attempt.limits;
    let readers = Readable::of(attempt.reader);
    let mut chain: Vec<&Arc<CachePoint>> = Vec::new();
    let mut cursor = Some(&attempt.recipe.point);
    while let Some(point) = cursor {
        chain.push(point);
        cursor = point.parent();
    }
    chain.reverse();
    let mut segments: Vec<Arc<Segment>> = Vec::with_capacity(chain.len());
    let mut last_history: Option<u64> = None;
    for point in chain.iter().copied() {
        let version = history_version(cache, point);
        last_history = Some(version);
        let cached = cache.cache.get(HISTORY, version, readers).is_some();
        let owned: Vec<Value>;
        let values: &[Value] = if cached {
            // The cache already holds these bytes; segment() will not read values.
            &[]
        } else {
            // The authoritative provider copy is Profile::request_with_renewal's
            // owned input after strip_host_only_image_fields. Mirror that boundary
            // on this clone only: stored CachePoint.delta keeps host-only `pinned`;
            // the candidate wire must not carry it. The normalisation does not
            // change token estimation (pinned is not part of ImageShape cost).
            owned = point
                .delta
                .iter()
                .map(|value| {
                    let mut value = (**value).clone();
                    crate::prompt::strip_host_only_image_fields_from_item(&mut value);
                    value
                })
                .collect();
            &owned
        };
        segments.push(cache.cache.segment(HISTORY, version, readers, values, limits));
    }
    // Keep every version whose CachePoint is still alive in any recipe, not only
    // this round's chain: sibling Triggers and readers must not prune each other.
    let mut live_history: Vec<u64> = Vec::with_capacity(cache.history.len());
    cache.history.retain(|_, (weak, version)| {
        let alive = weak.strong_count() > 0;
        if alive {
            live_history.push(*version);
        }
        alive
    });
    cache.cache.prune_to(HISTORY, &live_history);

    let mut tools_version: Option<u64> = None;
    let mut tools_segment: Option<Arc<Segment>> = None;
    if attempt.send_tools && !attempt.tools.is_empty() {
        let fragment_bytes = serialized_fragment_bytes(attempt.tools);
        let fragment_str =
            std::str::from_utf8(&fragment_bytes).expect("serde_json writes well-formed UTF-8");
        let hash = fnv1a(&fragment_bytes);
        let existing = cache
            .tools_witness
            .get(&hash)
            .and_then(|list| {
                list.iter()
                    .find(|witness| witness.fragment.as_ref() == fragment_str)
                    .map(|witness| witness.version)
            });
        let version = match existing {
            Some(version) => version,
            None => {
                // A new catalog, or a real hash collision with another witness:
                // both get their own version instead of reusing cached bytes.
                let version = cache.next_tools;
                cache.next_tools = cache.next_tools.wrapping_add(1);
                let fragment: Arc<str> = Arc::from(fragment_str);
                cache.tools_witness.entry(hash).or_default().push(ToolWitness { version, fragment });
                version
            }
        };
        cache.tools_witness.retain(|_, list| {
            list.retain(|witness| witness.version == version);
            !list.is_empty()
        });
        cache.cache.prune_to(TOOLS, &[version]);
        tools_segment = Some(cache.cache.segment(TOOLS, version, readers, attempt.tools, limits));
        tools_version = Some(version);
    } else {
        cache.tools_witness.clear();
        cache.cache.prune_to(TOOLS, &[]);
    }

    let mut parts = Parts::new(attempt.model, limits, attempt.reader);
    parts.effort = attempt.effort;
    parts.max_output = attempt.max_output;
    parts.tool_choice = attempt.tool_choice;
    parts.send_tools = attempt.send_tools;
    parts.items = &segments;
    parts.anchor = segments.len().checked_sub(1);
    parts.tools = tools_segment.as_ref();
    parts.rules = DegradeRules::strict();
    let assembled = cache.cache.assemble(&parts, suffix).map_err(|error| error.to_string())?;
    cache.limits = limits.clone();
    cache.last_reader = attempt.reader;
    cache.last_history = last_history;
    cache.last_tools = tools_version;
    Ok(assembled)
}

fn clear_shadow_caches(state: &mut ShadowState) {
    for cache in state.caches.values_mut() {
        cache.cache.clear();
    }
}

/// Compare the candidate with the authoritative request that is about to be
/// dispatched. This never changes the request: it first counts one `eligible`
/// round (the caller has already passed `check_dispatch`). A match only
/// increments `matches`; a mismatch increments `mismatches`, records the first
/// difference and clears all shadow caches so the next round rebuilds from inputs.
pub(crate) fn finish_shadow(host: &Host, candidate: PreparedShadow, request: &ModelRequest) {
    let mut state = lock_shadow(&host.request_cache_shadow);
    state.eligible += 1;
    let mut provider = ProviderConfig::deepseek_official();
    provider.name = request.provider.clone();
    // The real transport answered `Some(policy)` before this candidate was built.
    provider.send_tools = candidate.send_tools;
    provider.models = None;
    provider.max_output_tokens = None;
    let expected = match build_body(&provider, request)
        .map_err(|error| error.to_string())
        .and_then(|body| serde_json::to_vec(&body).map_err(|error| error.to_string()))
    {
        Ok(expected) => expected,
        Err(reason) => {
            state.errors += 1;
            state.last_error = Some(format!("wire body: {reason}"));
            clear_shadow_caches(&mut state);
            return;
        }
    };
    let mut reason: Option<String> = None;
    if candidate.bytes != expected {
        let offset = candidate
            .bytes
            .iter()
            .zip(expected.iter())
            .position(|(left, right)| left != right)
            .unwrap_or_else(|| candidate.bytes.len().min(expected.len()));
        reason = Some(format!(
            "bytes differ at offset {offset}: candidate {} bytes, authoritative {} bytes",
            candidate.bytes.len(),
            expected.len(),
        ));
    } else {
        // Segment ids are the host's chain positions in the authoritative
        // report and the cache's owned versions in the candidate; compare what
        // the ids stand for (item count and tokens) instead of requiring equal
        // numbering.
        let differences: Vec<&'static str> = candidate
            .budget
            .differences(&candidate.plain_budget)
            .into_iter()
            .filter(|name| *name != "segments")
            .collect();
        let segments_match = candidate.budget.segments.len() == candidate.plain_budget.segments.len()
            && candidate
                .budget
                .segments
                .iter()
                .zip(candidate.plain_budget.segments.iter())
                .all(|(left, right)| left.items == right.items && left.tokens == right.tokens);
        if !differences.is_empty() || !segments_match {
            reason = Some(format!(
                "budget differs: fields={differences:?} segments_match={segments_match}"
            ));
        }
    }
    match reason {
        None => state.matches += 1,
        Some(reason) => {
            state.mismatches += 1;
            state.last_mismatch = Some(reason);
            clear_shadow_caches(&mut state);
        }
    }
}

impl RequestCacheShadow {
    fn snapshot(&self) -> RequestCacheShadowStats {
        let state = lock_shadow(self);
        let mut stats = RequestCacheShadowStats {
            enabled: self.enabled.load(Ordering::Relaxed),
            eligible: state.eligible,
            matches: state.matches,
            mismatches: state.mismatches,
            ineligible: state.ineligible,
            errors: state.errors,
            last_ineligible: state.last_ineligible.clone(),
            last_mismatch: state.last_mismatch.clone(),
            last_error: state.last_error.clone(),
            ..RequestCacheShadowStats::default()
        };
        for cache in state.caches.values() {
            let inner = cache.cache.stats();
            stats.hits = stats.hits.saturating_add(inner.hits);
            stats.builds = stats.builds.saturating_add(inner.builds);
            stats.reestimates = stats.reestimates.saturating_add(inner.reestimates);
            stats.collisions = stats.collisions.saturating_add(inner.collisions);
            stats.invalidations = stats.invalidations.saturating_add(inner.invalidations);
            stats.assemblies = stats.assemblies.saturating_add(inner.assemblies);
            stats.copied_bytes = stats.copied_bytes.saturating_add(inner.copied_bytes);
            stats.suffix_bytes = stats.suffix_bytes.saturating_add(inner.suffix_bytes);
            stats.entries = stats.entries.saturating_add(cache.cache.len());
            stats.resident_bytes = stats
                .resident_bytes
                .saturating_add(cache.cache.resident_bytes());
        }
        stats.caches = state.caches.len();
        stats
    }

    /// Test hook: replace the most recently used cached history segment (or
    /// the tools segment) with other content under the same version, so the
    /// next shadow round produces a candidate that must be rejected. Returns
    /// whether an entry was poisoned.
    fn poison_for_test(&self) -> bool {
        let mut state = lock_shadow(self);
        let Some(model) = state.last_model.clone() else {
            return false;
        };
        let Some(cache) = state.caches.get_mut(&model) else {
            return false;
        };
        let wrong = vec![json!({
            "role": "user",
            "content": [{"type": "input_text", "text": "[shadow-test] poisoned cached segment"}]
        })];
        let reader = Readable::of(cache.last_reader);
        let limits = cache.limits.clone();
        if let Some(version) = cache.last_history {
            let _ = cache.cache.segment_verified(HISTORY, version, reader, &wrong, &limits);
            return true;
        }
        if let Some(version) = cache.last_tools {
            let _ = cache.cache.segment_verified(TOOLS, version, reader, &wrong, &limits);
            return true;
        }
        false
    }
}

impl Host {
    /// Opt in to (or out of) the shadow `request_cache` validation described in
    /// `docs/REQUEST-ASSEMBLY.md` section 10. Off by default; while on, each
    /// eligible round does the extra candidate assembly and comparison, and the
    /// authoritative assembled request is still the only one sent. Disabling
    /// (including calling `enable(false)`) drops every shadow cache, witness and
    /// counter, so the shadow retains no serialized history while off.
    pub fn enable_request_cache_shadow(&mut self, enabled: bool) {
        self.request_cache_shadow.enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            let mut state = lock_shadow(&self.request_cache_shadow);
            *state = ShadowState::default();
        }
    }

    /// Whether shadow `request_cache` validation is enabled on this host.
    pub fn request_cache_shadow_enabled(&self) -> bool {
        self.request_cache_shadow.enabled.load(Ordering::Relaxed)
    }

    /// A snapshot of the shadow validation's counters and the request-cache
    /// hit/build/estimate/assembly counters aggregated over its model caches.
    pub fn request_cache_shadow_stats(&self) -> RequestCacheShadowStats {
        self.request_cache_shadow.snapshot()
    }

    /// Test hook for the mismatch fallback: poisons one cached segment under
    /// its existing version. The next shadow round must count a mismatch and
    /// still dispatch the authoritative request.
    #[doc(hidden)]
    pub fn poison_request_cache_shadow_for_test(&mut self) -> bool {
        self.request_cache_shadow.poison_for_test()
    }
}
