//! T-ASSEMBLY: versioned request segments, the incremental budget, protocol
//! equivalence, authorization, degradation and the assembly queue.
//!
//! Every expectation below is computed from the formulas in `docs/BUDGET.md`
//! and the layout in `docs/REQUEST-ASSEMBLY.md`; the comments show the
//! arithmetic. Nothing here sends a request or touches a clock of the host.

use hyperreactor_kernel::{
    budget::{Detail, ImageShape, ModelLimits},
    request_cache::{
        AssembledRequest, AssemblyCache, AssemblyError, AssemblyJob, AssemblyQueue, BudgetSummary,
        CacheLimits,
        Degradation, DegradeRules, ExcludeReason, Excluded, Lane, OwnedBlock, Parts, QueueConfig,
        QueueError, Readable, Segment, SegmentKind, SuffixBlock, assemble,
        naive::{NaiveParts, NaiveSegment, assemble_naive},
        recompute_full,
    },
    transport::{ModelRequest, ProviderConfig, build_body},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

/// The reader every scenario assembles for.
const READER: u32 = 1;
/// A second reader, used by the authorization tests.
const OTHER: u32 = 2;

/// DeepSeek flash: 3.5 ASCII bytes per token, 4 tokens per item, 2 per part.
fn limits() -> ModelLimits {
    ModelLimits::deepseek()
}

/// DeepSeek flash with another context window, for the window tests.
fn limits_with(context: u64) -> ModelLimits {
    ModelLimits::deepseek()
        .with_overrides(&json!({ "context": context }))
        .expect("a context override")
}

#[test]
fn cached_summary_rejects_saturated_input_without_output_reserve() {
    let mut pathological = limits();
    pathological.context = u64::MAX;
    pathological.max_output = 0;
    pathological.default_output = 0;
    pathological.text.ascii_bytes_per_token = f64::MIN_POSITIVE;

    let item = text_item("user", "x");
    let mut cache = AssemblyCache::new();
    let segment = cache.segment(
        SegmentKind::History,
        1,
        Readable::of(READER),
        std::slice::from_ref(&item),
        &pathological,
    );
    let items = vec![segment];
    let parts = Parts::new("deepseek-flash", &pathological, READER).with_items(&items);
    match assemble(&parts, &[]) {
        Err(AssemblyError::OverBudget { over_by, .. }) => {
            assert_eq!(over_by, 1, "the saturation sentinel reports a lower bound")
        }
        other => panic!("saturated input must fail closed: {other:?}"),
    }
}

fn text_item(role: &str, text: &str) -> Value {
    json!({ "role": role, "content": [{ "type": "input_text", "text": text }] })
}

/// Exactly `bytes` ASCII bytes, deterministic for a seed.
fn filler(bytes: usize, seed: u64) -> String {
    let mut out = String::with_capacity(bytes);
    let mut state = seed.max(1);
    while out.len() < bytes {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push((b'a' + ((state >> 33) % 26) as u8) as char);
    }
    out
}

fn tool(name: &str) -> Value {
    json!({
        "type": "function",
        "name": name,
        "description": "A tool of the round.",
        "parameters": {"type": "object", "properties": {}}
    })
}

fn image_url(bytes: usize) -> String {
    format!("data:image/jpeg;base64,{}", filler(bytes, bytes as u64))
}

fn image_block(url: &str) -> SuffixBlock<'_> {
    SuffixBlock::Image {
        url,
        width: 1280,
        height: 720,
        pinned: false,
    }
}

/// One scenario: the immutable content and the images of a round.
struct Fixture {
    limits: ModelLimits,
    system: Vec<Value>,
    history: Vec<Vec<Value>>,
    tools: Vec<Value>,
    urls: Vec<String>,
    scope: Readable,
}

impl Fixture {
    /// `history_bytes` of ASCII history in two deltas, `images` image URLs of
    /// `image_bytes` bytes each.
    fn new(history_bytes: usize, images: usize, image_bytes: usize) -> Self {
        let item_bytes = 3500;
        let items = (history_bytes / item_bytes).max(2);
        let head = items / 2;
        let mut history = vec![Vec::new(), Vec::new()];
        for index in 0..items {
            let delta = if index < head { 0 } else { 1 };
            history[delta].push(text_item(
                if index % 2 == 0 { "user" } else { "assistant" },
                &filler(item_bytes, index as u64 + 1),
            ));
        }
        Self {
            limits: limits(),
            system: vec![text_item("system", &filler(400, 7))],
            history,
            tools: vec![tool("click"), tool("speak"), tool("end")],
            urls: (0..images).map(|i| image_url(image_bytes + i)).collect(),
            scope: Readable::of(READER),
        }
    }

    /// The segments of this fixture, estimated under `limits`.
    fn segments_with(
        &self,
        cache: &mut AssemblyCache,
        limits: &ModelLimits,
    ) -> (Vec<Arc<Segment>>, Arc<Segment>) {
        let mut items = vec![cache.segment(
            SegmentKind::System,
            1,
            self.scope,
            &self.system,
            limits,
        )];
        for (index, delta) in self.history.iter().enumerate() {
            items.push(cache.segment(
                SegmentKind::History,
                10 + index as u64,
                self.scope,
                delta,
                limits,
            ));
        }
        let tools = cache.segment(SegmentKind::Tools, 1, self.scope, &self.tools, limits);
        (items, tools)
    }

    /// The segments of this fixture, estimated under its own limits.
    fn segments(&self, cache: &mut AssemblyCache) -> (Vec<Arc<Segment>>, Arc<Segment>) {
        self.segments_with(cache, &self.limits)
    }

    /// The same content as the naive path sees it.
    fn naive_segments(&self) -> Vec<NaiveSegment<'_>> {
        let mut out = vec![NaiveSegment {
            kind: SegmentKind::System,
            version: 1,
            readers: self.scope,
            values: &self.system,
        }];
        for (index, delta) in self.history.iter().enumerate() {
            out.push(NaiveSegment {
                kind: SegmentKind::History,
                version: 10 + index as u64,
                readers: self.scope,
                values: delta,
            });
        }
        out.push(NaiveSegment {
            kind: SegmentKind::Tools,
            version: 1,
            readers: self.scope,
            values: &self.tools,
        });
        out
    }

    /// The parts of a round of this fixture, anchored at the last history
    /// segment: everything up to it is shared with sibling rounds.
    fn parts<'a>(&'a self, items: &'a [Arc<Segment>], tools: &'a Arc<Segment>) -> Parts<'a> {
        Parts::new("deepseek-flash", &self.limits, READER)
            .with_items(items)
            .with_tools(tools)
            .with_anchor(items.len() - 1)
    }

    /// A suffix of one text block and every image of the fixture.
    fn suffix(&self) -> Vec<SuffixBlock<'_>> {
        let mut blocks = vec![SuffixBlock::Text {
            text: "round text",
            pinned: false,
        }];
        blocks.extend(self.urls.iter().map(|url| image_block(url)));
        blocks
    }
}

/// The scenarios of the audit: no image, 1 / 4 / 8 images, 32 and 256 KiB of
/// history and a 100K token prefix.
fn scenarios() -> Vec<(&'static str, usize, usize, usize)> {
    vec![
        ("text/32KiB", 32 * 1024, 0, 0),
        ("text/256KiB", 256 * 1024, 0, 0),
        ("image/1", 32 * 1024, 1, 140_000),
        ("image/4", 32 * 1024, 4, 140_000),
        ("image/8", 32 * 1024, 8, 140_000),
        ("prefix/100k-tokens+8-images", 350_000, 8, 140_000),
    ]
}

fn images_in(body: &str) -> usize {
    body.matches("\"input_image\"").count()
}

/// Compare two bodies and report the first byte that differs, with a window
/// around it, instead of printing both buffers.
fn assert_bytes_eq(actual: &[u8], expected: &[u8], what: &str) {
    if actual == expected {
        return;
    }
    let at = actual
        .iter()
        .zip(expected.iter())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| actual.len().min(expected.len()));
    let from = at.saturating_sub(40);
    let window = |bytes: &[u8]| {
        String::from_utf8_lossy(&bytes[from..bytes.len().min(at + 40)]).into_owned()
    };
    panic!(
        "{what}: the bodies differ at byte {at} ({} vs {} bytes)\n  actual:   {}\n  expected: {}",
        actual.len(),
        expected.len(),
        window(actual),
        window(expected)
    );
}

#[test]
fn the_same_version_is_the_same_arc_in_every_round() {
    for (label, history_bytes, images, image_bytes) in scenarios() {
        let fixture = Fixture::new(history_bytes, images, image_bytes);
        let mut cache = AssemblyCache::new();
        let (items, tools) = fixture.segments(&mut cache);
        let builds = cache.stats().builds;
        assert_eq!(
            builds,
            items.len() as u64 + 1,
            "{label}: every segment is serialized once"
        );

        let first_suffix = fixture.suffix();
        let mut second_suffix = fixture.suffix();
        second_suffix.push(SuffixBlock::Text {
            text: "a second round says something else",
            pinned: false,
        });
        let parts = fixture.parts(&items, &tools);
        let first = assemble(&parts, &first_suffix).expect("the first round assembles");
        let second = assemble(&parts, &second_suffix).expect("the second round assembles");

        // The suffix changed and the prefix did not: the bodies differ, the
        // prefix estimate does not, and nothing was serialized again.
        assert_ne!(first.bytes, second.bytes, "{label}: the suffix differs");
        assert_eq!(
            first.budget.prefix_tokens, second.budget.prefix_tokens,
            "{label}: the prefix cost is the same"
        );
        assert_eq!(
            cache.stats().builds,
            builds,
            "{label}: assembling serialized nothing"
        );
        assert_eq!(images_in(first.body_str()), images, "{label}");
        assert_eq!(images_in(second.body_str()), images, "{label}");

        // Asking for the same versions again hands back the very same Arcs,
        // and the very same serialized bytes.
        let (items_again, tools_again) = fixture.segments(&mut cache);
        assert_eq!(items_again.len(), items.len(), "{label}");
        for (before, after) in items.iter().zip(items_again.iter()) {
            assert!(Arc::ptr_eq(before, after), "{label}: same segment Arc");
            assert!(
                Segment::shares_fragment(before, after),
                "{label}: same serialized bytes"
            );
        }
        assert!(Arc::ptr_eq(&tools, &tools_again), "{label}: same tool Arc");
        assert_eq!(
            cache.stats().builds,
            builds,
            "{label}: a second round builds nothing"
        );
        assert_eq!(
            cache.stats().hits,
            items.len() as u64 + 1,
            "{label}: every segment was a hit"
        );
    }
}

#[test]
fn a_new_version_invalidates_only_its_own_segment() {
    let fixture = Fixture::new(32 * 1024, 1, 140_000);
    let mut cache = AssemblyCache::new();
    let (items, tools) = fixture.segments(&mut cache);
    let builds = cache.stats().builds;
    let suffix = fixture.suffix();

    // The tool catalog changes: one new entry, one new segment.
    let mut next_tools = fixture.tools.clone();
    next_tools.push(tool("capture"));
    let tools_v2 =
        cache.segment(SegmentKind::Tools, 2, fixture.scope, &next_tools, &fixture.limits);
    assert!(
        !Arc::ptr_eq(&tools, &tools_v2),
        "the catalog is a new segment"
    );
    assert!(!Segment::shares_fragment(&tools, &tools_v2));
    assert_eq!(
        cache.stats().builds,
        builds + 1,
        "only the catalog was built"
    );
    let (items_after, _) = fixture.segments(&mut cache);
    for (before, after) in items.iter().zip(items_after.iter()) {
        assert!(Arc::ptr_eq(before, after), "the path is untouched");
    }

    // One history delta changes: exactly that segment is replaced, and the old
    // version keeps its own entry.
    let mut next_delta = fixture.history[1].clone();
    next_delta.push(text_item("user", "one more committed item"));
    let history_v2 = cache.segment(
        SegmentKind::History,
        12,
        fixture.scope,
        &next_delta,
        &fixture.limits,
    );
    assert!(!Arc::ptr_eq(&items[2], &history_v2));
    assert!(
        Arc::ptr_eq(
            &items[2],
            &cache
                .get(SegmentKind::History, 11, fixture.scope)
                .expect("the old version is still cached")
        ),
        "the old version of the delta is untouched"
    );
    assert!(
        Arc::ptr_eq(&items[0], &items_after[0]),
        "the system prefix stays"
    );
    assert!(
        Arc::ptr_eq(&items[1], &items_after[1]),
        "the first delta stays"
    );
    assert_eq!(cache.stats().builds, builds + 2);

    // A new version of the system prefix leaves the catalog alone.
    let next_system = vec![text_item("system", "a shorter instruction")];
    let system_v2 = cache.segment(
        SegmentKind::System,
        2,
        fixture.scope,
        &next_system,
        &fixture.limits,
    );
    assert!(!Arc::ptr_eq(&items[0], &system_v2));
    assert!(Arc::ptr_eq(
        &tools_v2,
        &cache
            .get(SegmentKind::Tools, 2, fixture.scope)
            .expect("the new catalog is cached")
    ));
    assert_eq!(cache.stats().builds, builds + 3);

    // The assembled body of the new versions carries the new content.
    let items = vec![system_v2, items[1].clone(), history_v2];
    let assembled = assemble(&fixture.parts(&items, &tools_v2), &suffix).expect("assembles");
    assert!(assembled.body_str().contains("a shorter instruction"));
    assert!(assembled.body_str().contains("one more committed item"));
    assert!(assembled.body_str().contains("\"capture\""));

    // Pruning keeps exactly the versions of a live chain.
    assert_eq!(cache.prune_to(SegmentKind::History, &[10, 12]), 1);
    assert!(cache.get(SegmentKind::History, 11, fixture.scope).is_none());
    assert!(cache.get(SegmentKind::History, 10, fixture.scope).is_some());
    assert!(cache.get(SegmentKind::History, 12, fixture.scope).is_some());
    assert_eq!(cache.invalidate(SegmentKind::Tools), 2);
    assert!(cache.get(SegmentKind::Tools, 1, fixture.scope).is_none());
}

#[test]
fn resident_bytes_follow_explicit_pruning_and_clear() {
    let fixture = Fixture::new(32 * 1024, 1, 140_000);
    let mut cache = AssemblyCache::new();
    let history = fixture.history[0].clone();
    let tools = fixture.tools.clone();
    let first = cache.segment(SegmentKind::History, 10, fixture.scope, &history, &fixture.limits);
    let second = cache.segment(SegmentKind::History, 11, fixture.scope, &history, &fixture.limits);
    let catalog = cache.segment(SegmentKind::Tools, 1, fixture.scope, &tools, &fixture.limits);
    let expected = first.byte_len() + second.byte_len() + catalog.byte_len();
    assert_eq!(cache.resident_bytes(), expected);

    assert_eq!(cache.prune_to(SegmentKind::History, &[11]), 1);
    assert_eq!(cache.resident_bytes(), second.byte_len() + catalog.byte_len());
    cache.clear();
    assert_eq!(cache.resident_bytes(), 0);
    assert!(cache.is_empty());
}

#[test]
fn assembly_cache_evicts_least_recently_used_entries_under_bounds() {
    let fixture = Fixture::new(32 * 1024, 1, 0);
    let mut cache = AssemblyCache::with_limits(CacheLimits {
        max_entries: 2,
        max_bytes: usize::MAX,
    });
    let history = fixture.history[0].clone();
    cache.segment(SegmentKind::History, 1, fixture.scope, &history, &fixture.limits);
    cache.segment(SegmentKind::History, 2, fixture.scope, &history, &fixture.limits);
    // Reusing an entry updates its recency, so version 2 is oldest.
    cache.segment(SegmentKind::History, 1, fixture.scope, &history, &fixture.limits);
    cache.segment(SegmentKind::History, 3, fixture.scope, &history, &fixture.limits);
    assert!(cache.get(SegmentKind::History, 1, fixture.scope).is_some());
    assert!(cache.get(SegmentKind::History, 2, fixture.scope).is_none());
    assert!(cache.get(SegmentKind::History, 3, fixture.scope).is_some());
    assert_eq!(cache.stats().evictions, 1);

    let first = cache
        .get(SegmentKind::History, 1, fixture.scope)
        .expect("version 1 remains");
    let mut bytes = AssemblyCache::with_limits(CacheLimits {
        max_entries: 8,
        max_bytes: first.byte_len() + 1,
    });
    bytes.segment(SegmentKind::History, 1, fixture.scope, &history, &fixture.limits);
    bytes.segment(SegmentKind::History, 2, fixture.scope, &history, &fixture.limits);
    assert!(bytes.resident_bytes() <= first.byte_len() + 1);
    assert!(bytes.len() <= 1);
    assert!(bytes.stats().evictions >= 1);
}

#[test]
fn a_model_change_reestimates_without_reserializing() {
    let fixture = Fixture::new(32 * 1024, 0, 0);
    let mut cache = AssemblyCache::new();
    let (items, tools) = fixture.segments(&mut cache);
    let suffix = fixture.suffix();

    // A different window changes the limits, so every estimate is derived
    // again; the serialized bytes are shared.
    let other = limits_with(2_000_000);
    let (rebuilt, rebuilt_tools) = fixture.segments_with(&mut cache, &other);
    assert_eq!(cache.stats().reestimates, 4);
    assert_eq!(cache.stats().builds, 4, "nothing was serialized again");
    for (before, after) in items.iter().zip(rebuilt.iter()) {
        assert!(!Arc::ptr_eq(before, after), "the estimate is a new segment");
        assert!(
            Segment::shares_fragment(before, after),
            "the bytes are shared"
        );
    }
    assert!(Segment::shares_fragment(&tools, &rebuilt_tools));

    let parts = Parts::new("deepseek-flash", &other, READER)
        .with_items(&rebuilt)
        .with_tools(&rebuilt_tools);
    let assembled = assemble(&parts, &suffix).expect("assembles under the new limits");
    assert_eq!(assembled.budget.limit, 2_000_000);

    // A segment estimated under the old limits is refused, never mixed in.
    let stale = Parts::new("deepseek-flash", &other, READER)
        .with_items(&items)
        .with_tools(&tools);
    assert_eq!(
        assemble(&stale, &suffix).unwrap_err(),
        AssemblyError::StaleEstimate {
            kind: SegmentKind::System,
            version: 1
        }
    );
}

#[test]
fn the_incremental_budget_equals_a_full_recomputation() {
    // A deterministic generator; the crate has no random dependency.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: u64) -> u64 {
            if n == 0 { 0 } else { self.next() % n }
        }
    }

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut over_budget = 0;
    let mut degraded = 0;
    for case in 0..300u64 {
        let model = if rng.below(3) == 0 {
            limits_with(2_000 + rng.below(20_000))
        } else {
            limits()
        };
        let deltas = rng.below(5) as usize;
        let mut cache = AssemblyCache::new();
        let mut items: Vec<Arc<Segment>> = Vec::new();
        items.push(cache.segment(
            SegmentKind::System,
            1,
            Readable::of(READER),
            &[text_item("system", &filler(64, case))],
            &model,
        ));
        for index in 0..deltas {
            let count = 1 + rng.below(4) as usize;
            let values: Vec<Value> = (0..count)
                .map(|i| {
                    let len = 1 + rng.below(3000) as usize;
                    text_item("user", &filler(len, case * 31 + i as u64))
                })
                .collect();
            // Every third delta is readable by the other reader only, so that
            // the anchor and the exclusion interact.
            let scope = if index % 3 == 2 {
                Readable::of(OTHER)
            } else {
                Readable::of(READER)
            };
            items.push(cache.segment(
                SegmentKind::History,
                100 + index as u64,
                scope,
                &values,
                &model,
            ));
        }
        let tool_count = rng.below(4) as usize;
        let tool_values: Vec<Value> = (0..tool_count).map(|i| tool(&format!("tool-{i}"))).collect();
        let tools = cache.segment(SegmentKind::Tools, 1, Readable::of(READER), &tool_values, &model);

        let block_count = rng.below(6) as usize;
        let urls: Vec<String> = (0..block_count).map(|i| image_url(16 + 40 * i)).collect();
        let mut pinned = Vec::with_capacity(block_count);
        for _ in 0..block_count {
            pinned.push(rng.below(4) == 0);
        }
        let suffix: Vec<SuffixBlock<'_>> = (0..block_count)
            .map(|i| {
                if i % 2 == 0 {
                    SuffixBlock::Image {
                        url: urls[i].as_str(),
                        width: 640,
                        height: 480,
                        pinned: pinned[i],
                    }
                } else {
                    SuffixBlock::Text {
                        text: "a block of the round",
                        pinned: pinned[i],
                    }
                }
            })
            .collect();

        let rules = DegradeRules {
            max_images: (rng.below(2) == 0).then(|| rng.below(4)),
            max_image_bytes: (rng.below(2) == 0).then(|| 32 + rng.below(64)),
            max_image_tokens: (rng.below(2) == 0).then(|| 1 + rng.below(2000)),
            truncate_suffix: rng.below(2) == 0,
            keep_last_block: rng.below(2) == 0,
        };
        let anchor = (rng.below(2) == 0).then(|| rng.below(deltas as u64 + 2) as usize);
        let max_output = (rng.below(2) == 0).then(|| 64 + rng.below(4096) as u32);

        let mut parts = Parts::new("deepseek-flash", &model, READER)
            .with_items(&items)
            .with_tools(&tools)
            .with_rules(rules);
        parts.anchor = anchor;
        parts.max_output = max_output;
        if rng.below(2) == 0 {
            parts = parts.with_effort("high");
        }
        if rng.below(2) == 0 {
            parts = parts.with_tool_choice("auto");
        }

        let full = recompute_full(&parts, &suffix);
        match assemble(&parts, &suffix) {
            Ok(assembled) => {
                assert!(full.report.fits, "case {case}: the full estimate fits too");
                let differences = assembled
                    .budget
                    .differences(&BudgetSummary::from_report(&full.report));
                assert!(differences.is_empty(), "case {case}: {differences:?}");
                assert_eq!(
                    assembled.degradations, full.degradations,
                    "case {case}: both paths degrade the same way"
                );
                if assembled.degraded {
                    degraded += 1;
                }
            }
            Err(AssemblyError::OverBudget { over_by, .. }) => {
                assert!(
                    !full.report.fits,
                    "case {case}: the full estimate is over too"
                );
                assert_eq!(over_by, full.report.over_tokens, "case {case}");
                over_budget += 1;
            }
            Err(other) => panic!("case {case}: unexpected {other:?}"),
        }
    }
    assert!(over_budget > 0, "the generator reached the refusal path");
    assert!(degraded > 0, "the generator reached the degradation path");
}

#[test]
fn the_body_is_byte_identical_to_per_segment_concatenation() {
    for (label, history_bytes, images, image_bytes) in scenarios() {
        let fixture = Fixture::new(history_bytes, images, image_bytes);
        let mut cache = AssemblyCache::new();
        let (items, tools) = fixture.segments(&mut cache);
        let parts = fixture.parts(&items, &tools).with_effort("high");
        let suffix = fixture.suffix();

        let cached = assemble(&parts, &suffix).expect("the cached path assembles");
        let naive_segments = fixture.naive_segments();
        let naive = assemble_naive(&NaiveParts::from_parts(&parts, &naive_segments), &suffix)
            .expect("the naive path assembles");

        assert_bytes_eq(
            &cached.bytes,
            &naive.bytes,
            &format!("{label}: the cached body is the per-segment concatenation"),
        );
        assert_eq!(cached.budget, naive.budget, "{label}: same budget");
        assert_eq!(cached.copied_bytes, naive.copied_bytes, "{label}");
        assert_eq!(cached.suffix_bytes, naive.suffix_bytes, "{label}");
        assert_eq!(cached.excluded, naive.excluded, "{label}");
        assert_eq!(cached.item_segments, naive.item_segments, "{label}");
        assert_eq!(cached.tools, naive.tools, "{label}");

        // The same body the transport builds for an equivalent request.
        let mut input = fixture.system.clone();
        for delta in &fixture.history {
            input.extend(delta.iter().cloned());
        }
        input.push(json!({
            "role": "user",
            "content": suffix
                .iter()
                .map(|block| match block {
                    SuffixBlock::Text { text, .. } => json!({"type": "input_text", "text": text}),
                    SuffixBlock::Image { url, .. } => {
                        json!({"type": "input_image", "image_url": url})
                    }
                })
                .collect::<Vec<_>>()
        }));
        let request = ModelRequest {
            model: parts.model.to_owned(),
            provider: "deepseek-official".to_owned(),
            input,
            tools: Some(fixture.tools.clone()),
            tool_choice: parts.tool_choice.map(str::to_owned),
            instructions: None,
            effort: parts.effort.map(str::to_owned),
            max_output: parts.max_output,
            stream: true,
        };
        let body = build_body(&ProviderConfig::deepseek_official(), &request)
            .expect("the transport accepts the request");
        assert_bytes_eq(
            &cached.bytes,
            &serde_json::to_vec(&body).expect("the body serializes"),
            &format!("{label}: the body is what the transport would send"),
        );
    }
}

#[test]
fn a_prefix_of_100k_tokens_is_estimated_with_the_model_rule() {
    // 100 items of 3500 ASCII bytes: ceil(3500 / 3.5) = 1000 text tokens each,
    // plus 4 + 2 envelope tokens per item. The system prefix is one item of
    // 400 bytes: ceil(400 / 3.5) = 115 tokens.
    let fixture = Fixture::new(350_000, 0, 0);
    let mut cache = AssemblyCache::new();
    let (items, tools) = fixture.segments(&mut cache);
    let parts = fixture.parts(&items, &tools);
    let suffix = vec![SuffixBlock::Text {
        text: "go",
        pinned: false,
    }];
    let assembled = assemble(&parts, &suffix).expect("assembles");

    let history_text: u64 = items[1..]
        .iter()
        .map(|segment| segment.estimate().text_tokens)
        .sum();
    assert_eq!(history_text, 100_000, "100 items of 1000 tokens");
    assert_eq!(items[0].estimate().text_tokens, 115);
    assert_eq!(
        assembled.budget.prefix_tokens,
        100_000 + 115 + 101 * 6,
        "text plus 4 + 2 envelope tokens per item"
    );
    assert_eq!(assembled.budget.branch_tokens, 0, "the anchor is the last segment");
    assert_eq!(assembled.budget.suffix_tokens, 4 + 1 + 2, "one item, one part, \"go\"");
    assert!(assembled.budget.fits);
    assert_eq!(assembled.budget.limit, 1_000_000);
}

#[test]
fn a_segment_outside_the_readable_scope_is_left_out() {
    let fixture = Fixture::new(32 * 1024, 1, 140_000);
    let mut cache = AssemblyCache::new();
    let secret = text_item("user", "a line only the other reader may see");
    let system = cache.segment(
        SegmentKind::System,
        1,
        Readable::of(READER),
        &fixture.system,
        &fixture.limits,
    );
    let mine = cache.segment(
        SegmentKind::History,
        10,
        Readable::of(READER),
        &fixture.history[0],
        &fixture.limits,
    );
    let theirs = cache.segment(
        SegmentKind::History,
        11,
        Readable::of(OTHER),
        std::slice::from_ref(&secret),
        &fixture.limits,
    );
    let tools = cache.segment(
        SegmentKind::Tools,
        1,
        Readable::of(READER),
        &fixture.tools,
        &fixture.limits,
    );
    let items = vec![system, mine, theirs.clone()];
    let suffix = fixture.suffix();

    let parts = Parts::new("deepseek-flash", &fixture.limits, READER)
        .with_items(&items)
        .with_tools(&tools)
        .with_anchor(2);
    let assembled = assemble(&parts, &suffix).expect("assembles");
    assert_eq!(assembled.item_segments, 2);
    assert_eq!(
        assembled.excluded,
        vec![Excluded {
            kind: SegmentKind::History,
            version: 11,
            reason: ExcludeReason::NotReadable { reader: READER },
        }]
    );
    assert!(!assembled.body_str().contains("only the other reader"));
    assert!(assembled.body_str().contains("round text"));
    // The anchor named an excluded segment: the shared prefix ends at the last
    // included segment before it.
    assert!(assembled.budget.prefix_tokens > 0);
    assert_eq!(assembled.budget.branch_tokens, 0);

    // The naive path agrees.
    let mut naive_list = fixture.naive_segments();
    naive_list[2] = NaiveSegment {
        kind: SegmentKind::History,
        version: 11,
        readers: Readable::of(OTHER),
        values: std::slice::from_ref(&secret),
    };
    let naive = assemble_naive(&NaiveParts::from_parts(&parts, &naive_list), &suffix)
        .expect("the naive path assembles");
    assert_eq!(assembled.bytes, naive.bytes);
    assert_eq!(assembled.budget, naive.budget);
    assert_eq!(assembled.excluded, naive.excluded);

    // A different scope is a different cache entry: no cross-scope reuse.
    let same_content_other_scope = cache.segment(
        SegmentKind::History,
        11,
        Readable::of(READER),
        std::slice::from_ref(&secret),
        &fixture.limits,
    );
    assert!(!Arc::ptr_eq(&theirs, &same_content_other_scope));
    assert!(!Segment::shares_fragment(
        &theirs,
        &same_content_other_scope
    ));
    assert_eq!(cache.len(), 5);

    // A reader out of range reads nothing at all.
    assert!(!Readable::of(READER).allows(64));
    assert!(Readable::NONE.is_empty());
    assert_eq!(Readable::ALL.readers(), 64);
    assert!(Readable::of(READER).union(Readable::of(OTHER)).allows(OTHER));
}

#[test]
fn the_capture_budget_drops_the_oldest_unpinned_images() {
    let fixture = Fixture::new(32 * 1024, 8, 140_000);
    let mut cache = AssemblyCache::new();
    let (items, tools) = fixture.segments(&mut cache);
    let suffix = fixture.suffix();
    let rules = DegradeRules {
        max_images: Some(4),
        ..DegradeRules::strict()
    };
    let parts = fixture.parts(&items, &tools).with_rules(rules);
    let assembled = assemble(&parts, &suffix).expect("assembles");

    assert!(assembled.degraded);
    assert_eq!(
        assembled.degradations,
        vec![Degradation::ImageBudget {
            dropped: 4,
            reason: "the capture budget dropped 4 oldest unpinned image(s)".to_owned(),
        }]
    );
    assert_eq!(images_in(assembled.body_str()), 4);
    assert_eq!(assembled.suffix_blocks, 5, "the text block and four images");
    // The oldest images are the ones that went.
    assert!(!assembled.body_str().contains(&fixture.urls[0]));
    assert!(assembled.body_str().contains(&fixture.urls[7]));

    // Pinned images are never dropped; the budget reports that it cannot be
    // met instead.
    let pinned: Vec<SuffixBlock<'_>> = fixture
        .urls
        .iter()
        .map(|url| SuffixBlock::Image {
            url,
            width: 1280,
            height: 720,
            pinned: true,
        })
        .collect();
    let assembled = assemble(&parts, &pinned).expect("assembles");
    assert_eq!(images_in(assembled.body_str()), 8);
    assert_eq!(
        assembled.degradations,
        vec![Degradation::ImageBudget {
            dropped: 0,
            reason: "the capture budget of 4 images cannot be met: every remaining image is pinned"
                .to_owned()
        }]
    );

    // The byte budget counts URL bytes: two images of about 140 KB fit 300 KB.
    let byte_rules = DegradeRules {
        max_image_bytes: Some(300_000),
        ..DegradeRules::strict()
    };
    let assembled = assemble(
        &fixture.parts(&items, &tools).with_rules(byte_rules),
        &suffix,
    )
    .expect("assembles");
    assert_eq!(images_in(assembled.body_str()), 2);

    // The token budget counts visual tokens: one 1280x720 image costs
    // ceil(921600 * 1024 / 1690000) = 559 tokens, so 1200 holds two.
    let token_rules = DegradeRules {
        max_image_tokens: Some(1200),
        ..DegradeRules::strict()
    };
    let assembled = assemble(
        &fixture.parts(&items, &tools).with_rules(token_rules),
        &suffix,
    )
    .expect("assembles");
    assert_eq!(images_in(assembled.body_str()), 2);
}

#[test]
fn a_request_over_the_window_is_cut_or_refused_with_the_reason() {
    let fixture = Fixture::new(32 * 1024, 8, 140_000);
    let mut cache = AssemblyCache::new();
    let (items, tools) = fixture.segments(&mut cache);

    // Everything the suffix cannot change: framing, path, tools and the
    // output reserve.
    let rule = &fixture.limits.text;
    let fixed = rule.per_request
        + items.iter().map(|s| s.estimate().tokens).sum::<u64>()
        + tools.estimate().tokens
        + fixture.limits.reserved_output(None);
    let image_tokens = fixture
        .limits
        .image_tokens(&ImageShape::new(1280, 720, Detail::High));
    assert_eq!(image_tokens, 559, "ceil(921600 * 1024 / 1690000)");

    // A window that holds the prefix and exactly two images.
    let limits = limits_with(fixed + rule.per_item + 2 * (image_tokens + rule.per_block));
    let (items, tools) = fixture.segments_with(&mut cache, &limits);
    let suffix: Vec<SuffixBlock<'_>> = fixture.urls.iter().map(|url| image_block(url)).collect();

    // Strict rules: refused, with the numbers.
    let strict = Parts::new("deepseek-flash", &limits, READER)
        .with_items(&items)
        .with_tools(&tools)
        .with_anchor(items.len() - 1);
    match assemble(&strict, &suffix).unwrap_err() {
        AssemblyError::OverBudget {
            over_by,
            fixed_tokens,
            reason,
        } => {
            // The window holds two images; eight are asked for. The one item
            // envelope is in both the total and the limit, so it cancels.
            assert_eq!(over_by, 6 * (image_tokens + rule.per_block));
            // What no compaction step can free: framing, the injected blocks,
            // the tools and the output reserve — never the path.
            let path_tokens: u64 = items.iter().map(|s| s.estimate().tokens).sum();
            assert_eq!(
                fixed_tokens,
                fixed - path_tokens + rule.per_item + 8 * (image_tokens + rule.per_block)
            );
            assert!(reason.contains("token(s) over"), "{reason}");
        }
        other => panic!("unexpected {other:?}"),
    }

    // Truncating rules: the suffix is cut until the request fits, and the
    // degradation says how much went.
    let truncating = strict.with_rules(DegradeRules::truncating());
    let assembled = assemble(&truncating, &suffix).expect("the cut request fits");
    assert!(assembled.degraded);
    assert!(assembled.budget.fits);
    assert_eq!(assembled.suffix_blocks, 2, "two images are left");
    assert_eq!(images_in(assembled.body_str()), 2);
    assert!(!assembled.body_str().contains(&fixture.urls[0]));
    assert!(assembled.body_str().contains(&fixture.urls[7]));
    assert_eq!(
        assembled.degradations,
        vec![Degradation::SuffixTruncated {
            dropped_blocks: 6,
            tokens: assembled.budget.total_tokens,
            reason: "the suffix lost 6 oldest block(s) to fit the context window".to_owned(),
        }]
    );
    assert_eq!(
        assembled.budget.total_tokens,
        fixed + rule.per_item + 2 * (image_tokens + rule.per_block)
    );

    // The naive path cuts the same request the same way.
    let naive_segments = fixture.naive_segments();
    let naive = assemble_naive(
        &NaiveParts::from_parts(&truncating, &naive_segments),
        &suffix,
    )
    .expect("the naive path assembles");
    assert_eq!(assembled.bytes, naive.bytes);
    assert_eq!(assembled.budget, naive.budget);
    assert_eq!(assembled.degradations, naive.degradations);

    // A window that even the prefix alone exceeds is refused after the cut.
    let tiny = limits_with(100);
    let (items, tools) = fixture.segments_with(&mut cache, &tiny);
    let too_small = Parts::new("deepseek-flash", &tiny, READER)
        .with_items(&items)
        .with_tools(&tools)
        .with_rules(DegradeRules::truncating());
    assert!(matches!(
        assemble(&too_small, &suffix),
        Err(AssemblyError::OverBudget { .. })
    ));

    // Nothing to send at all is its own reason.
    let empty = Parts::new("deepseek-flash", &tiny, READER);
    assert_eq!(assemble(&empty, &[]).unwrap_err(), AssemblyError::Empty);
}

#[test]
fn only_the_suffix_is_serialized_every_round() {
    let fixture = Fixture::new(32 * 1024, 2, 140_000);
    let mut cache = AssemblyCache::new();
    let (items, tools) = fixture.segments(&mut cache);
    let parts = fixture.parts(&items, &tools);
    let suffix = vec![SuffixBlock::Text {
        text: "hi",
        pinned: false,
    }];

    let assembled = cache.assemble(&parts, &suffix).expect("assembles");
    let expected = json!({
        "role": "user",
        "content": [{"type": "input_text", "text": "hi"}]
    })
    .to_string();
    assert_eq!(assembled.suffix_bytes, expected.len());
    assert_eq!(assembled.copied_bytes, assembled.byte_len());
    assert!(assembled.suffix_bytes * 100 < assembled.copied_bytes);
    assert_eq!(cache.stats().assemblies, 1);
    assert_eq!(cache.stats().suffix_bytes, expected.len() as u64);
    assert_eq!(cache.stats().copied_bytes, assembled.byte_len() as u64);

    // The rest of the body is copied from the segments, framing included.
    let prefix: usize = items.iter().map(|s| s.byte_len()).sum::<usize>() + tools.byte_len();
    assert!(prefix < assembled.copied_bytes);
    assert_eq!(
        assembled.copied_bytes - assembled.suffix_bytes,
        assembled.byte_len() - expected.len()
    );
}

/// A job that assembles the fixture, so that a queue test takes a real body.
fn job(
    fixture: &Fixture,
    items: &[Arc<Segment>],
    tools: &Arc<Segment>,
    text: &str,
    bytes: u64,
) -> AssemblyJob {
    let items: Vec<Arc<Segment>> = items.to_vec();
    let tools = tools.clone();
    let limits = fixture.limits.clone();
    let model = "deepseek-flash".to_owned();
    let suffix = vec![OwnedBlock::text(text, false)];
    AssemblyJob::new(bytes, move || {
        let blocks = OwnedBlock::as_blocks(&suffix);
        let parts = Parts::new(&model, &limits, READER)
            .with_items(&items)
            .with_tools(&tools);
        assemble(&parts, &blocks)
    })
}

/// The same job, held inside the worker until `gate` opens.
fn blocked_job(
    fixture: &Fixture,
    items: &[Arc<Segment>],
    tools: &Arc<Segment>,
    gate: &Gate,
    text: &str,
    bytes: u64,
) -> AssemblyJob {
    let inner = job(fixture, items, tools, text, bytes);
    let gate = gate.clone();
    AssemblyJob::new(bytes, move || {
        gate.wait();
        (inner.work)()
    })
}

/// A gate a worker waits on, so that a large job stays in flight.
#[derive(Clone, Default)]
struct Gate {
    open: Arc<(Mutex<bool>, Condvar)>,
}

impl Gate {
    fn wait(&self) {
        let (lock, condvar) = &*self.open;
        let mut open = lock.lock().expect("the gate is not poisoned");
        while !*open {
            open = condvar.wait(open).expect("the gate is not poisoned");
        }
    }

    fn release(&self) {
        let (lock, condvar) = &*self.open;
        *lock.lock().expect("the gate is not poisoned") = true;
        condvar.notify_all();
    }
}

fn thread_executor() -> impl Fn(Box<dyn FnOnce() + Send + 'static>) {
    |job: Box<dyn FnOnce() + Send + 'static>| {
        std::thread::spawn(job);
    }
}

fn test_config() -> QueueConfig {
    QueueConfig {
        max_inflight_bytes: 1000,
        reserved_small_bytes: 200,
        small_bytes: 400,
        max_large_inflight: 1,
        max_small_inflight: 8,
        inline_small: true,
    }
}

fn small_fixture() -> (Fixture, Vec<Arc<Segment>>, Arc<Segment>) {
    let fixture = Fixture::new(700, 0, 0);
    let mut cache = AssemblyCache::new();
    let (items, tools) = fixture.segments(&mut cache);
    (fixture, items, tools)
}

#[test]
fn a_large_job_goes_to_the_executor_and_a_small_one_does_not_wait_for_it() {
    let (fixture, items, tools) = small_fixture();
    let gate = Gate::default();
    let queue = AssemblyQueue::new(test_config(), thread_executor());

    // The large job blocks inside the worker until the gate opens. Submitting
    // it returns at once: the host thread never assembles it.
    let large = queue
        .submit(blocked_job(&fixture, &items, &tools, &gate, "large", 700))
        .expect("the large job is admitted");
    assert_eq!(large.lane(), Lane::Large);
    assert!(!large.is_ready(), "the host thread did not wait for it");
    assert_eq!(queue.inflight_bytes(), 700);
    assert_eq!(queue.stats().large_inflight, 1);

    // A second large job is refused, not queued behind the first.
    let second = queue.submit(job(&fixture, &items, &tools, "second", 700));
    assert_eq!(
        second.unwrap_err(),
        QueueError::LaneBusy {
            lane: Lane::Large,
            inflight: 1,
            limit: 1
        }
    );

    // Small jobs are admitted while the large lane is busy, and they are done
    // before the large job is: they never starve behind it.
    let small = queue
        .submit(job(&fixture, &items, &tools, "small", 300))
        .expect("a small job is admitted");
    assert_eq!(small.lane(), Lane::Small);
    assert!(small.is_ready(), "a small job is assembled on the spot");
    assert!(!large.is_ready(), "the large job is still in flight");
    assert_eq!(queue.inflight_bytes(), 1000, "the reserve was not touched");

    let assembled = small.try_take().expect("ready").expect("assembled");
    assert!(assembled.body_str().contains("small"));
    assert_eq!(queue.inflight_bytes(), 700, "the small bytes came back");

    // The large job may never charge the bytes reserved for small ones.
    let greedy = queue.submit(job(&fixture, &items, &tools, "greedy", 900));
    assert_eq!(
        greedy.unwrap_err(),
        QueueError::TooLarge {
            bytes: 900,
            limit: 800,
            lane: Lane::Large
        }
    );

    gate.release();
    assert!(large.wait_ready(Duration::from_secs(10)));
    let assembled = large.try_take().expect("ready").expect("assembled");
    assert!(assembled.body_str().contains("large"));
    assert_eq!(queue.inflight_bytes(), 0);
    assert_eq!(queue.stats().finished, 2);
    assert_eq!(queue.stats().rejected, 2);
    assert_eq!(queue.stats().submitted, 2);
}

#[test]
fn the_in_flight_bytes_are_bounded_and_refused_explicitly() {
    let (fixture, items, tools) = small_fixture();
    let queue = AssemblyQueue::new(test_config(), thread_executor());

    // Fill the budget with small jobs whose results are not taken yet.
    let mut tickets = Vec::new();
    for _ in 0..3 {
        tickets.push(
            queue
                .submit(job(&fixture, &items, &tools, "fill", 300))
                .expect("admitted"),
        );
    }
    assert_eq!(queue.inflight_bytes(), 900);
    assert_eq!(queue.inflight_jobs(), 3);

    let refused = queue.submit(job(&fixture, &items, &tools, "one too many", 300));
    assert_eq!(
        refused.unwrap_err(),
        QueueError::BytesExhausted {
            bytes: 300,
            inflight: 900,
            limit: 1000,
            lane: Lane::Small
        }
    );

    // Taking a result charges its bytes back and makes room again.
    let taken = tickets.pop().expect("a ticket").try_take().expect("ready");
    assert!(taken.is_ok());
    assert_eq!(queue.inflight_bytes(), 600);
    tickets.push(
        queue
            .submit(job(&fixture, &items, &tools, "now it fits", 300))
            .expect("admitted after the bytes came back"),
    );
    assert_eq!(queue.inflight_bytes(), 900);

    // Dropping a ticket abandons the job and charges its bytes back.
    let taken = tickets.pop().expect("a ticket").try_take().expect("ready");
    assert!(taken.is_ok());
    assert_eq!(queue.inflight_bytes(), 600);
    let abandoned = queue
        .submit(job(&fixture, &items, &tools, "abandoned", 300))
        .expect("admitted");
    assert_eq!(queue.inflight_bytes(), 900);
    drop(abandoned);
    assert_eq!(queue.inflight_bytes(), 600);
    assert_eq!(queue.stats().abandoned, 1);
}

#[test]
fn a_cancelled_job_charges_its_bytes_back_when_the_worker_finishes() {
    let (fixture, items, tools) = small_fixture();
    let gate = Gate::default();
    let queue = AssemblyQueue::new(test_config(), thread_executor());
    let ticket = queue
        .submit(blocked_job(&fixture, &items, &tools, &gate, "late", 700))
        .expect("admitted");
    assert!(!ticket.cancel(), "the result had not arrived");
    assert_eq!(
        queue.inflight_bytes(),
        700,
        "a cancelled job is still running"
    );

    gate.release();
    // The worker charges the bytes back when it finishes.
    for _ in 0..400 {
        if queue.inflight_bytes() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(queue.inflight_bytes(), 0);
    assert_eq!(queue.stats().finished, 1);
}

#[test]
fn a_large_job_never_runs_on_the_submitting_thread() {
    let (_fixture, _items, _tools) = small_fixture();
    let queue = AssemblyQueue::new(test_config(), thread_executor());
    let ran_on: Arc<Mutex<Vec<std::thread::ThreadId>>> = Arc::new(Mutex::new(Vec::new()));

    let recorded = ran_on.clone();
    let large = AssemblyJob::new(700, move || {
        recorded
            .lock()
            .expect("not poisoned")
            .push(std::thread::current().id());
        Err(AssemblyError::Empty)
    });
    let ticket = queue.submit(large).expect("admitted");
    assert!(ticket.wait_ready(Duration::from_secs(10)));

    let recorded = ran_on.clone();
    let small = AssemblyJob::new(300, move || {
        recorded
            .lock()
            .expect("not poisoned")
            .push(std::thread::current().id());
        Err(AssemblyError::Empty)
    });
    let small_ticket = queue.submit(small).expect("admitted");
    assert!(small_ticket.is_ready());

    let ids = ran_on.lock().expect("not poisoned").clone();
    assert_eq!(ids.len(), 2);
    assert_ne!(
        ids[0],
        std::thread::current().id(),
        "a large job runs off the host thread"
    );
    assert_eq!(
        ids[1],
        std::thread::current().id(),
        "a small job is assembled inline"
    );
}

/// The assembled request of one scenario, for a caller that only wants the
/// bytes.
fn body_of(assembled: &AssembledRequest) -> &str {
    assembled.body_str()
}

#[test]
fn a_queue_with_every_job_on_the_executor_keeps_the_host_thread_free() {
    let (fixture, items, tools) = small_fixture();
    let config = QueueConfig {
        inline_small: false,
        ..test_config()
    };
    let queue = AssemblyQueue::new(config, thread_executor());
    let ticket = queue
        .submit(job(&fixture, &items, &tools, "off-thread", 300))
        .expect("admitted");
    assert_eq!(ticket.lane(), Lane::Small);
    assert!(ticket.wait_ready(Duration::from_secs(10)));
    let assembled = ticket.try_take().expect("ready").expect("assembled");
    assert!(body_of(&assembled).contains("off-thread"));
    assert_eq!(queue.inflight_bytes(), 0);
}

#[test]
fn queue_config_defaults_match_the_documented_budgets() {
    let defaults = QueueConfig::default();
    assert_eq!(defaults.max_inflight_bytes, 8 * 1024 * 1024);
    assert_eq!(defaults.reserved_small_bytes, 1024 * 1024);
    assert_eq!(defaults.small_bytes, 64 * 1024);
    assert_eq!(defaults.max_large_inflight, 1);
    assert_eq!(defaults.max_small_inflight, 64);
    assert!(defaults.inline_small);
    let queue = AssemblyQueue::new(defaults, thread_executor());
    assert_eq!(queue.config(), defaults, "valid defaults are not altered");
    assert_eq!(queue.inflight_bytes(), 0);
    assert_eq!(queue.inflight_jobs(), 0);
}

#[test]
fn small_lane_job_cap_refuses_lane_busy_and_releases_on_take_or_drop() {
    let (fixture, items, tools) = small_fixture();
    let config = test_config();
    let queue = AssemblyQueue::new(config, thread_executor());
    let mut tickets = Vec::new();
    for _ in 0..config.max_small_inflight {
        tickets.push(
            queue
                .submit(job(&fixture, &items, &tools, "small", 20))
                .expect("a small job under the byte budget and job cap is admitted"),
        );
    }
    assert_eq!(queue.inflight_jobs(), 8);
    assert_eq!(queue.inflight_bytes(), 160);
    assert_eq!(queue.stats().small_inflight, 8);
    assert_eq!(queue.stats().large_inflight, 0);
    assert_eq!(queue.stats().submitted, 8);

    let refused = queue.submit(job(&fixture, &items, &tools, "ninth", 20));
    assert_eq!(
        refused.unwrap_err(),
        QueueError::LaneBusy {
            lane: Lane::Small,
            inflight: 8,
            limit: 8
        }
    );
    assert_eq!(queue.inflight_jobs(), 8);
    assert_eq!(queue.inflight_bytes(), 160);
    assert_eq!(queue.stats().rejected, 1);
    assert_eq!(queue.stats().submitted, 8);

    // Taking one ready result frees precisely one small-lane slot and its bytes.
    let taken = tickets
        .pop()
        .expect("a small ticket")
        .try_take()
        .expect("ready")
        .expect("assembled");
    assert!(taken.body_str().contains("small"));
    assert_eq!(queue.inflight_jobs(), 7);
    assert_eq!(queue.inflight_bytes(), 140);
    let replacement = queue
        .submit(job(&fixture, &items, &tools, "replacement", 20))
        .expect("a freed slot admits the next small job");
    assert!(replacement.is_ready());
    assert_eq!(queue.inflight_jobs(), 8);
    assert_eq!(queue.inflight_bytes(), 160);

    // Dropping a small ticket also releases its slot and bytes.
    drop(replacement);
    assert_eq!(queue.inflight_jobs(), 7);
    assert_eq!(queue.inflight_bytes(), 140);
    assert_eq!(queue.stats().abandoned, 1);
    drop(tickets);
    assert_eq!(queue.inflight_jobs(), 0);
    assert_eq!(queue.inflight_bytes(), 0);
}

/// The body `transport::build_body` writes for an equivalent request.
fn transport_body(request: &ModelRequest, provider: &ProviderConfig) -> Vec<u8> {
    let body = build_body(provider, request).expect("the transport accepts the request");
    serde_json::to_vec(&body).expect("the body serializes")
}

#[test]
fn an_empty_segment_never_breaks_the_body() {
    let limits = limits();
    let scope = Readable::of(READER);
    let mut cache = AssemblyCache::new();
    let system = cache.segment(
        SegmentKind::System,
        1,
        scope,
        &[text_item("system", "sys")],
        &limits,
    );
    // The shape of the root prefix of a fresh instance: a checkpoint delta
    // that holds no item at all.
    let empty = cache.segment(SegmentKind::History, 2, scope, &[], &limits);
    let delta = cache.segment(
        SegmentKind::History,
        3,
        scope,
        &[text_item("user", "hello")],
        &limits,
    );
    let tools = cache.segment(SegmentKind::Tools, 1, scope, &[tool("click")], &limits);
    let empty_tools = cache.segment(SegmentKind::Tools, 2, scope, &[], &limits);
    let suffix = vec![SuffixBlock::Text {
        text: "go",
        pinned: false,
    }];

    // An empty delta between two non-empty ones: valid JSON, no stray comma.
    let items = vec![system.clone(), empty.clone(), delta.clone()];
    let parts = Parts::new("deepseek-flash", &limits, READER)
        .with_items(&items)
        .with_tools(&tools);
    let assembled = assemble(&parts, &suffix).expect("assembles");
    let parsed: Value = serde_json::from_slice(&assembled.bytes).expect("valid JSON");
    assert_eq!(parsed["input"].as_array().expect("an array").len(), 3);
    assert_eq!(assembled.item_segments, 2);
    assert_eq!(assembled.empty_segments, 1);
    assert_bytes_eq(
        &assembled.bytes,
        &transport_body(
            &ModelRequest {
                model: "deepseek-flash".to_owned(),
                provider: "deepseek-official".to_owned(),
                input: vec![
                    text_item("system", "sys"),
                    text_item("user", "hello"),
                    json!({"role": "user", "content": [{"type": "input_text", "text": "go"}]}),
                ],
                tools: Some(vec![tool("click")]),
                tool_choice: None,
                instructions: None,
                effort: None,
                max_output: None,
                stream: true,
            },
            &ProviderConfig::deepseek_official(),
        ),
        "an empty delta between two items",
    );

    // The naive path writes the same bytes.
    let system_values = [text_item("system", "sys")];
    let no_values: [Value; 0] = [];
    let delta_values = [text_item("user", "hello")];
    let tool_values = [tool("click")];
    let naive_list = vec![
        NaiveSegment {
            kind: SegmentKind::System,
            version: 1,
            readers: scope,
            values: &system_values,
        },
        NaiveSegment {
            kind: SegmentKind::History,
            version: 2,
            readers: scope,
            values: &no_values,
        },
        NaiveSegment {
            kind: SegmentKind::History,
            version: 3,
            readers: scope,
            values: &delta_values,
        },
        NaiveSegment {
            kind: SegmentKind::Tools,
            version: 1,
            readers: scope,
            values: &tool_values,
        },
    ];
    let naive = assemble_naive(&NaiveParts::from_parts(&parts, &naive_list), &suffix)
        .expect("the naive path assembles");
    assert_bytes_eq(&assembled.bytes, &naive.bytes, "empty delta, naive path");
    assert_eq!(assembled.budget, naive.budget);
    assert_eq!(assembled.empty_segments, naive.empty_segments);

    // Only empty segments and a suffix: the suffix is the whole input.
    let only_empty = vec![empty.clone()];
    let parts = Parts::new("deepseek-flash", &limits, READER)
        .with_items(&only_empty)
        .with_tools(&empty_tools);
    let assembled = assemble(&parts, &suffix).expect("assembles");
    let parsed: Value = serde_json::from_slice(&assembled.bytes).expect("valid JSON");
    assert_eq!(parsed["input"].as_array().expect("an array").len(), 1);
    assert_eq!(parsed["tools"].as_array().expect("an array").len(), 0);
    assert_eq!(assembled.item_segments, 0);
    assert_eq!(assembled.empty_segments, 1);
    assert_bytes_eq(
        &assembled.bytes,
        &transport_body(
            &ModelRequest {
                model: "deepseek-flash".to_owned(),
                provider: "deepseek-official".to_owned(),
                input: vec![json!({
                    "role": "user",
                    "content": [{"type": "input_text", "text": "go"}]
                })],
                tools: Some(Vec::new()),
                tool_choice: None,
                instructions: None,
                effort: None,
                max_output: None,
                stream: true,
            },
            &ProviderConfig::deepseek_official(),
        ),
        "only empty segments and a suffix",
    );

    // An empty suffix with real items: no trailing user message at all.
    let two_items = vec![system.clone(), delta.clone()];
    let parts = Parts::new("deepseek-flash", &limits, READER)
        .with_items(&two_items)
        .with_tools(&tools);
    let assembled = assemble(&parts, &[]).expect("assembles");
    assert_eq!(assembled.suffix_blocks, 0);
    assert_eq!(assembled.suffix_bytes, 0);
    assert_bytes_eq(
        &assembled.bytes,
        &transport_body(
            &ModelRequest {
                model: "deepseek-flash".to_owned(),
                provider: "deepseek-official".to_owned(),
                input: vec![text_item("system", "sys"), text_item("user", "hello")],
                tools: Some(vec![tool("click")]),
                tool_choice: None,
                instructions: None,
                effort: None,
                max_output: None,
                stream: true,
            },
            &ProviderConfig::deepseek_official(),
        ),
        "an empty suffix",
    );

    // Nothing at all is refused, with its own reason: an empty segment is not
    // an input.
    assert_eq!(
        assemble(&parts, &[]).map(|_| ()),
        Ok(()),
        "the same parts still assemble"
    );
    let nothing = Parts::new("deepseek-flash", &limits, READER)
        .with_items(&only_empty)
        .with_tools(&empty_tools);
    assert_eq!(
        assemble(&nothing, &[]).unwrap_err(),
        AssemblyError::Empty,
        "empty segments and no suffix"
    );
    let no_items = Parts::new("deepseek-flash", &limits, READER);
    assert_eq!(assemble(&no_items, &[]).unwrap_err(), AssemblyError::Empty);
}

#[test]
fn the_body_is_byte_identical_with_unicode_escapes_and_tool_calls() {
    let limits = limits();
    let scope = Readable::of(READER);
    let mut cache = AssemblyCache::new();
    let history = vec![
        text_item("user", "中文 \"quoted\" \\ back\n newline \u{1} end"),
        json!({
            "type": "function_call",
            "call_id": "c1",
            "name": "click",
            "arguments": "{\"x\":1,\"y\":2}"
        }),
        json!({"type": "function_call_output", "call_id": "c1", "output": "ok \u{7}"}),
        json!({
            "type": "tool_search_output",
            "tools": [tool("found")]
        }),
        json!({
            "role": "assistant",
            "content": [
                {"type": "input_text", "text": "tab\there"},
                {"type": "input_image", "image_url": "https://example.invalid/a.png"}
            ]
        }),
    ];
    let items = vec![cache.segment(SegmentKind::History, 1, scope, &history, &limits)];
    let tool_values = vec![tool("click"), tool("speak")];
    let tools = cache.segment(SegmentKind::Tools, 1, scope, &tool_values, &limits);
    let parts = Parts::new("deepseek-flash", &limits, READER)
        .with_items(&items)
        .with_tools(&tools)
        .with_effort("high")
        .with_tool_choice("auto")
        .with_max_output(512);
    let text = "后缀 \"quoted\" \u{2}";
    let url = "data:image/jpeg;base64,AA\"BB";
    let suffix = vec![
        SuffixBlock::Text {
            text,
            pinned: false,
        },
        SuffixBlock::Image {
            url,
            width: 640,
            height: 480,
            pinned: true,
        },
    ];

    let cached = assemble(&parts, &suffix).expect("assembles");
    let parsed: Value = serde_json::from_slice(&cached.bytes).expect("valid JSON");
    assert_eq!(parsed["input"].as_array().expect("an array").len(), 6);

    let naive_list = vec![
        NaiveSegment {
            kind: SegmentKind::History,
            version: 1,
            readers: scope,
            values: &history,
        },
        NaiveSegment {
            kind: SegmentKind::Tools,
            version: 1,
            readers: scope,
            values: &tool_values,
        },
    ];
    let naive = assemble_naive(&NaiveParts::from_parts(&parts, &naive_list), &suffix)
        .expect("the naive path assembles");
    assert_bytes_eq(&cached.bytes, &naive.bytes, "unicode and tool calls");
    assert_eq!(cached.budget, naive.budget);

    let mut input = history.clone();
    input.push(json!({
        "role": "user",
        "content": [
            {"type": "input_text", "text": text},
            {"type": "input_image", "image_url": url}
        ]
    }));
    assert_bytes_eq(
        &cached.bytes,
        &transport_body(
            &ModelRequest {
                model: "deepseek-flash".to_owned(),
                provider: "deepseek-official".to_owned(),
                input,
                tools: Some(vec![tool("click"), tool("speak")]),
                tool_choice: Some("auto".to_owned()),
                instructions: None,
                effort: Some("high".to_owned()),
                max_output: Some(512),
                stream: true,
            },
            &ProviderConfig::deepseek_official(),
        ),
        "unicode and tool calls against the transport",
    );

    // The incremental budget still equals the full recomputation here.
    let full = recompute_full(&parts, &suffix);
    assert!(
        cached
            .budget
            .differences(&BudgetSummary::from_report(&full.report))
            .is_empty()
    );
}

#[test]
fn a_provider_that_does_not_send_tools_gets_no_tools() {
    let limits = limits();
    let scope = Readable::of(READER);
    let mut cache = AssemblyCache::new();
    let items = vec![cache.segment(
        SegmentKind::History,
        1,
        scope,
        &[text_item("user", "hello")],
        &limits,
    )];
    let tool_values = vec![tool("click"), tool("speak")];
    let tools = cache.segment(SegmentKind::Tools, 1, scope, &tool_values, &limits);
    let suffix = vec![SuffixBlock::Text {
        text: "go",
        pinned: false,
    }];

    // `opendesign_amr` carries no tools: the body must not carry them either,
    // and they must not be charged.
    let parts = Parts::new("minimax-m4", &limits, READER)
        .with_items(&items)
        .with_tools(&tools)
        .with_tool_choice("auto")
        .with_send_tools(false);
    let assembled = assemble(&parts, &suffix).expect("assembles");
    assert_eq!(assembled.tools, 0);
    assert_eq!(assembled.budget.tool_tokens, 0);
    assert!(!assembled.body_str().contains("\"tools\""));
    assert!(!assembled.body_str().contains("\"tool_choice\""));
    assert_bytes_eq(
        &assembled.bytes,
        &transport_body(
            &ModelRequest {
                model: "minimax-m4".to_owned(),
                provider: "opendesign-amr".to_owned(),
                input: vec![
                    text_item("user", "hello"),
                    json!({"role": "user", "content": [{"type": "input_text", "text": "go"}]}),
                ],
                tools: Some(tool_values.clone()),
                tool_choice: Some("auto".to_owned()),
                instructions: None,
                effort: None,
                max_output: None,
                stream: true,
            },
            &ProviderConfig::opendesign_amr(),
        ),
        "a provider that sends no tools",
    );

    // With the default the same request carries them, as the official endpoint
    // would write it.
    let parts = Parts::new("deepseek-flash", &limits, READER)
        .with_items(&items)
        .with_tools(&tools)
        .with_tool_choice("auto");
    let assembled = assemble(&parts, &suffix).expect("assembles");
    assert_eq!(assembled.tools, 2);
    assert!(assembled.budget.tool_tokens > 0);
    assert_bytes_eq(
        &assembled.bytes,
        &transport_body(
            &ModelRequest {
                model: "deepseek-flash".to_owned(),
                provider: "deepseek-official".to_owned(),
                input: vec![
                    text_item("user", "hello"),
                    json!({"role": "user", "content": [{"type": "input_text", "text": "go"}]}),
                ],
                tools: Some(tool_values),
                tool_choice: Some("auto".to_owned()),
                instructions: None,
                effort: None,
                max_output: None,
                stream: true,
            },
            &ProviderConfig::deepseek_official(),
        ),
        "a provider that sends tools",
    );
}

#[test]
fn the_byte_estimate_is_an_estimate_and_the_bound_holds() {
    let (fixture, items, tools) = small_fixture();
    let parts = fixture.parts(&items, &tools);
    let text = "\"".repeat(2000);
    let suffix = vec![SuffixBlock::Text {
        text: &text,
        pinned: false,
    }];
    let assembled = assemble(&parts, &suffix).expect("assembles");
    let body = assembled.byte_len() as u64;
    // Every quote is written as `\"`: the estimate does not know that.
    assert!(parts.estimated_bytes(&suffix) < body);
    assert!(parts.max_bytes(&suffix) >= body);
    // Plain content is estimated exactly enough to bound the body.
    let plain = vec![SuffixBlock::Text {
        text: "go",
        pinned: false,
    }];
    let assembled = assemble(&parts, &plain).expect("assembles");
    assert!(parts.estimated_bytes(&plain) >= assembled.byte_len() as u64);
    assert!(parts.max_bytes(&plain) >= assembled.byte_len() as u64);
}

#[test]
fn a_version_reused_for_other_content_is_caught_by_the_verified_lookup() {
    let limits = limits();
    let scope = Readable::of(READER);
    let mut cache = AssemblyCache::new();
    let first = cache.segment(
        SegmentKind::History,
        7,
        scope,
        &[text_item("user", "one")],
        &limits,
    );

    // The plain lookup trusts the version: other content under the same key
    // hands back the old bytes and says nothing.
    let again = cache.segment(
        SegmentKind::History,
        7,
        scope,
        &[text_item("user", "two")],
        &limits,
    );
    assert!(Arc::ptr_eq(&first, &again));
    assert!(again.fragment().contains("one"));
    assert_eq!(cache.stats().collisions, 0);
    assert_eq!(cache.stats().hits, 1);

    // The verified lookup serializes, notices and replaces.
    let fixed = cache.segment_verified(
        SegmentKind::History,
        7,
        scope,
        &[text_item("user", "two")],
        &limits,
    );
    assert_eq!(cache.stats().collisions, 1);
    assert!(fixed.fragment().contains("two"));
    assert!(!Arc::ptr_eq(&first, &fixed));

    // The same content again is a hit, and no second collision.
    let hit = cache.segment_verified(
        SegmentKind::History,
        7,
        scope,
        &[text_item("user", "two")],
        &limits,
    );
    assert!(Arc::ptr_eq(&fixed, &hit));
    assert_eq!(cache.stats().collisions, 1);
}

#[test]
fn a_job_that_never_runs_or_panics_is_charged_back() {
    // An executor that drops the job without running it.
    let queue = AssemblyQueue::new(test_config(), |_job: Box<dyn FnOnce() + Send + 'static>| {});
    let ticket = queue
        .submit(AssemblyJob::new(700, || Err(AssemblyError::Empty)))
        .expect("admitted");
    assert!(ticket.wait_ready(Duration::from_secs(10)));
    match ticket.try_take().expect("ready") {
        Err(AssemblyError::WorkerFailed { reason }) => {
            assert!(reason.contains("dropped the job"), "{reason}");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(queue.inflight_bytes(), 0, "the bytes came back");
    assert_eq!(queue.stats().finished, 1);

    // A work closure that panics on a worker.
    let queue = AssemblyQueue::new(test_config(), thread_executor());
    let ticket = queue
        .submit(AssemblyJob::new(700, || panic!("the work blew up")))
        .expect("admitted");
    assert!(ticket.wait_ready(Duration::from_secs(10)));
    match ticket.try_take().expect("ready") {
        Err(AssemblyError::WorkerFailed { reason }) => {
            assert!(reason.contains("panicked"), "{reason}");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(queue.inflight_bytes(), 0);

    // The same on the submitting thread: the host does not take the panic, and
    // the ledger is clean.
    let queue = AssemblyQueue::new(test_config(), thread_executor());
    let ticket = queue
        .submit(AssemblyJob::new(300, || panic!("inline blew up")))
        .expect("admitted");
    assert!(ticket.is_ready());
    assert!(matches!(
        ticket.try_take(),
        Some(Err(AssemblyError::WorkerFailed { .. }))
    ));
    assert_eq!(queue.inflight_bytes(), 0);

    // A ticket dropped while its job never ran charges back as well.
    let queue = AssemblyQueue::new(test_config(), |_job: Box<dyn FnOnce() + Send + 'static>| {});
    let ticket = queue
        .submit(AssemblyJob::new(700, || Err(AssemblyError::Empty)))
        .expect("admitted");
    drop(ticket);
    assert_eq!(queue.inflight_bytes(), 0);
}

#[test]
fn a_result_is_taken_once() {
    let (fixture, items, tools) = small_fixture();
    let queue = AssemblyQueue::new(test_config(), thread_executor());
    let ticket = queue
        .submit(job(&fixture, &items, &tools, "once", 300))
        .expect("admitted");
    assert!(ticket.try_take().is_some());
    assert!(ticket.try_take().is_none(), "the second take finds nothing");
    assert_eq!(queue.inflight_bytes(), 0);
    assert_eq!(queue.stats().finished, 1);
    assert_eq!(queue.stats().abandoned, 0, "a taken ticket abandons nothing");
}

#[test]
fn with_the_executor_alone_a_small_job_waits_for_a_free_worker() {
    // One worker, held by a large job. The small job is admitted — the bytes
    // reserved for it are never taken by the large one — but it completes only
    // when the worker is free. This is the documented limit of the fairness
    // guarantee when `inline_small` is off.
    let (sender, receiver) =
        std::sync::mpsc::channel::<Box<dyn FnOnce() + Send + 'static>>();
    let worker = std::thread::spawn(move || {
        while let Ok(job) = receiver.recv() {
            job();
        }
    });
    let config = QueueConfig {
        inline_small: false,
        ..test_config()
    };
    let queue = AssemblyQueue::new(config, move |job: Box<dyn FnOnce() + Send + 'static>| {
        sender.send(job).expect("the worker is alive");
    });
    let gate = Gate::default();
    let held = gate.clone();
    let large = queue
        .submit(AssemblyJob::new(700, move || {
            held.wait();
            Err(AssemblyError::Empty)
        }))
        .expect("admitted");
    let small = queue
        .submit(AssemblyJob::new(300, || Err(AssemblyError::Empty)))
        .expect("admitted while the large lane is busy");
    assert_eq!(queue.inflight_bytes(), 1000);
    assert!(!small.is_ready(), "the only worker is busy");

    gate.release();
    assert!(large.wait_ready(Duration::from_secs(10)));
    assert!(small.wait_ready(Duration::from_secs(10)));
    assert!(large.try_take().is_some());
    assert!(small.try_take().is_some());
    assert_eq!(queue.inflight_bytes(), 0);
    // The tickets keep the queue — and with it the executor and its sender —
    // alive, so they have to go before the worker can end.
    drop(large);
    drop(small);
    drop(queue);
    worker.join().expect("the worker ends");
}

#[test]
fn whole_item_string_content_is_counted_in_incremental_and_full_budgets() {
    let limits = limits();
    let scope = Readable::of(READER);
    let body = "a whole-item replacement string that history::edit_as produces";
    let history = vec![json!({ "role": "user", "content": body })];
    let tool_values = vec![tool("click")];
    let mut cache = AssemblyCache::new();
    let items = vec![cache.segment(SegmentKind::History, 1, scope, &history, &limits)];
    let tools = cache.segment(SegmentKind::Tools, 1, scope, &tool_values, &limits);
    let suffix = vec![SuffixBlock::Text { text: "go", pinned: false }];
    let parts = Parts::new("deepseek-flash", &limits, READER)
        .with_items(&items)
        .with_tools(&tools)
        .with_anchor(items.len() - 1);

    let text_tokens = limits.text.text_tokens(body);
    assert!(text_tokens > 0);
    let estimate = items[0].estimate();
    assert_eq!(estimate.text_tokens, text_tokens, "whole-item string content is text");
    assert_eq!(estimate.envelope_tokens, limits.text.per_item + limits.text.per_block, "one text part");
    assert_eq!(estimate.tokens, text_tokens + limits.text.per_item + limits.text.per_block);

    let assembled = assemble(&parts, &suffix).expect("the cached path assembles");
    let full = recompute_full(&parts, &suffix);
    let differences = assembled.budget.differences(&BudgetSummary::from_report(&full.report));
    assert!(differences.is_empty(), "incremental and full budgets agree: {differences:?}");
    assert_eq!(
        assembled.budget.text_tokens,
        text_tokens + limits.text.text_tokens("go"),
        "the history string and the suffix text both count"
    );

    let naive_list = [
        NaiveSegment { kind: SegmentKind::History, version: 1, readers: scope, values: &history },
        NaiveSegment { kind: SegmentKind::Tools, version: 1, readers: scope, values: &tool_values },
    ];
    let naive = assemble_naive(&NaiveParts::from_parts(&parts, &naive_list), &suffix)
        .expect("the naive path assembles");
    assert_bytes_eq(&assembled.bytes, &naive.bytes, "whole-item string history");
    assert_eq!(assembled.budget, naive.budget, "the naive path counts the string too");
}

#[cfg(feature = "sqlite")]
#[test]
fn history_edit_as_string_content_assembles_with_full_budget_parity() {
    use hyperreactor_kernel::{
        history::{Archive, Op::{Edit, Keep}, Principal},
        inference::Protocol,
        prompt::CachePoint,
    };
    let limits = limits();
    let mut archive = Archive::open(":memory:").expect("in-memory archive");
    let original = CachePoint::committed(
        vec![text_item("system", "stable policy"), text_item("user", "original body")],
        vec![tool("click")],
        Protocol::Functions,
    )
    .expect("the original point commits");
    let id = archive.save(&original).expect("the point is saved");
    let edited = archive
        .edit_as(
            &Principal::host(),
            id,
            None,
            &[Keep(1), Edit(1, "edited whole-item body".to_owned())],
        )
        .expect("edit_as replaces the whole second item");
    let point = archive.load(edited).expect("the edited point loads");
    let history: Vec<Value> = point.items().cloned().collect();
    assert_eq!(
        history[1],
        json!({ "role": "user", "content": "edited whole-item body" }),
        "edit_as really produces a whole-item string content"
    );

    let mut cache = AssemblyCache::new();
    let items = vec![cache.segment(SegmentKind::History, 1, Readable::of(READER), &history, &limits)];
    let suffix = vec![SuffixBlock::Text { text: "go", pinned: false }];
    let parts = Parts::new("deepseek-flash", &limits, READER)
        .with_items(&items)
        .with_anchor(items.len() - 1);
    let assembled = assemble(&parts, &suffix).expect("the edited history assembles");
    let full = recompute_full(&parts, &suffix);
    let differences = assembled.budget.differences(&BudgetSummary::from_report(&full.report));
    assert!(differences.is_empty(), "incremental and full budgets agree: {differences:?}");
    assert_eq!(
        items[0].estimate().text_tokens,
        limits.text.text_tokens("stable policy") + limits.text.text_tokens("edited whole-item body"),
        "both the array-content system item and the edited string item count"
    );
}
