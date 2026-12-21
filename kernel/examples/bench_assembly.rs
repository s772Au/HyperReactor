//! Module-level benchmark of request assembly: no model, no network, no
//! device.
//!
//! A sample is one call that turns the immutable parts of a round plus its
//! suffix into a request body. The scenario is the one the audit measured: a
//! prefix of about 100K tokens and eight pre-rolled images in the suffix.
//!
//! Three rows:
//!
//! * `cached` — the segments are serialized once; a round copies them into one
//!   contiguous buffer and serializes only the suffix.
//! * `naive` — the reference implementation in `request_cache::naive`: every
//!   value of every segment is cloned and serialized again, and the whole
//!   request is estimated from scratch.
//! * `control` — the cached segments with a full budget recomputation, which
//!   is what `recompute_full` costs when only the numbers are needed.
//!
//! The `naive` row does one full estimate, not one per dropped block, so the
//! comparison does not flatter the cache. Allocations and allocated bytes are
//! counted by a global allocator around the timed section; copied bytes are
//! what the module reports.
//!
//! Run: `cargo run --offline --release --all-features --example bench_assembly`

use hyperreactor_kernel::{
    budget::ModelLimits,
    host::assembly::core_tools,
    request_cache::{
        AssemblyCache, BudgetSummary, DegradeRules, Parts, Readable, SegmentKind, SuffixBlock,
        assemble,
        naive::{NaiveParts, NaiveSegment, assemble_naive},
        recompute_full,
    },
};
use serde_json::{Value, json};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

const WARMUP: usize = 40;
const SAMPLES: usize = 400;
/// Bytes of one history item: ceil(3500 / 3.5) = 1000 tokens each.
const ITEM_BYTES: usize = 3500;
/// Items of the committed history: 100 * 1000 = 100K tokens.
const ITEMS: usize = 100;
/// The prefix is split into this many checkpoint deltas.
const DELTAS: usize = 4;
/// Pre-rolled images in the suffix, each with a data URL of this size.
const IMAGES: usize = 8;
const IMAGE_BYTES: usize = 140_000;
const READER: u32 = 1;

/// Counts every allocation of the process.
struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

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

fn text_item(role: &str, text: &str) -> Value {
    json!({ "role": role, "content": [{ "type": "input_text", "text": text }] })
}

fn image_url(bytes: usize) -> String {
    format!("data:image/jpeg;base64,{}", filler(bytes, bytes as u64))
}

/// One row of the result table.
struct Row {
    label: String,
    samples: Vec<u64>,
    allocations: Vec<u64>,
    allocated_bytes: Vec<u64>,
    copied_bytes: usize,
    body_bytes: usize,
}

impl Row {
    fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            samples: Vec::with_capacity(SAMPLES),
            allocations: Vec::with_capacity(SAMPLES),
            allocated_bytes: Vec::with_capacity(SAMPLES),
            copied_bytes: 0,
            body_bytes: 0,
        }
    }

    /// Nearest-rank percentile, in microseconds.
    fn quantile_us(&self, percent: usize) -> f64 {
        let mut samples = self.samples.clone();
        samples.sort_unstable();
        let count = samples.len();
        samples[(percent * count).div_ceil(100).max(1) - 1] as f64 / 1000.0
    }

    fn max_us(&self) -> f64 {
        self.samples.iter().copied().max().unwrap_or(0) as f64 / 1000.0
    }

    fn mean(values: &[u64]) -> f64 {
        if values.is_empty() {
            return 0.0;
        }
        values.iter().sum::<u64>() as f64 / values.len() as f64
    }

    fn print(&self) {
        println!(
            "{:<10} {:>8} {:>11.1} {:>11.1} {:>11.1} {:>11.1} {:>10.1} {:>13.0} {:>13}",
            self.label,
            self.samples.len(),
            self.quantile_us(50),
            self.quantile_us(95),
            self.quantile_us(99),
            self.max_us(),
            Self::mean(&self.allocations),
            Self::mean(&self.allocated_bytes),
            self.copied_bytes,
        );
    }
}

fn machine() -> String {
    let cpu = std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_else(|_| "unknown cpu".to_owned());
    let cores = std::env::var("NUMBER_OF_PROCESSORS").unwrap_or_else(|_| "?".to_owned());
    format!(
        "{cpu}; {cores} logical processors; {}-{}",
        std::env::consts::ARCH,
        std::env::consts::OS
    )
}

/// The immutable content of the scenario: one system prefix, `DELTAS`
/// checkpoint deltas and the real core tool catalog.
struct Content {
    system: Vec<Value>,
    history: Vec<Vec<Value>>,
    tools: Vec<Value>,
    urls: Vec<String>,
}

fn content() -> Content {
    let mut history = vec![Vec::new(); DELTAS];
    for index in 0..ITEMS {
        let delta = index % DELTAS;
        history[delta].push(text_item(
            if index % 2 == 0 { "user" } else { "assistant" },
            &filler(ITEM_BYTES, index as u64 + 1),
        ));
    }
    Content {
        system: vec![text_item("system", &filler(400, 7))],
        history,
        tools: core_tools(),
        urls: (0..IMAGES).map(|i| image_url(IMAGE_BYTES + i)).collect(),
    }
}

/// The suffix of one round: the pre-rolled images and a text block that
/// changes every round.
fn suffix<'a>(content: &'a Content, text: &'a str) -> Vec<SuffixBlock<'a>> {
    let mut blocks: Vec<SuffixBlock<'a>> = content
        .urls
        .iter()
        .map(|url| SuffixBlock::Image {
            url,
            width: 1280,
            height: 720,
            pinned: false,
        })
        .collect();
    blocks.push(SuffixBlock::Text {
        text,
        pinned: false,
    });
    blocks
}

fn main() {
    let profile = if cfg!(debug_assertions) {
        "dev (unoptimized)"
    } else {
        "release"
    };
    let content = content();
    let limits = ModelLimits::deepseek();
    let scope = Readable::of(READER);
    let mut cache = AssemblyCache::new();

    let mut items = vec![cache.segment(SegmentKind::System, 1, scope, &content.system, &limits)];
    for (index, delta) in content.history.iter().enumerate() {
        items.push(cache.segment(
            SegmentKind::History,
            10 + index as u64,
            scope,
            delta,
            &limits,
        ));
    }
    let tools = cache.segment(SegmentKind::Tools, 1, scope, &content.tools, &limits);
    let parts = Parts::new("deepseek-flash", &limits, READER)
        .with_items(&items)
        .with_tools(&tools)
        .with_anchor(items.len() - 1)
        .with_rules(DegradeRules::strict());

    let mut naive_segments = vec![NaiveSegment {
        kind: SegmentKind::System,
        version: 1,
        readers: scope,
        values: &content.system,
    }];
    for (index, delta) in content.history.iter().enumerate() {
        naive_segments.push(NaiveSegment {
            kind: SegmentKind::History,
            version: 10 + index as u64,
            readers: scope,
            values: delta,
        });
    }
    naive_segments.push(NaiveSegment {
        kind: SegmentKind::Tools,
        version: 1,
        readers: scope,
        values: &content.tools,
    });
    let naive_parts = NaiveParts::from_parts(&parts, &naive_segments);

    let prefix_tokens: u64 = items.iter().map(|s| s.estimate().tokens).sum();
    let prefix_bytes: usize = items.iter().map(|s| s.byte_len()).sum::<usize>() + tools.byte_len();
    println!("bench_assembly: synthetic rounds, no model, no network, no device");
    println!("machine: {}", machine());
    println!(
        "profile {profile}; {SAMPLES} samples per row after {WARMUP} warmup rounds; \
         nearest-rank percentiles"
    );
    println!(
        "prefix: {ITEMS} items of {ITEM_BYTES} ASCII bytes in {DELTAS} deltas \
         ({prefix_tokens} tokens, {prefix_bytes} bytes) plus {} tool definitions",
        content.tools.len()
    );
    println!(
        "suffix: {IMAGES} image data URLs of about {IMAGE_BYTES} bytes and one text block \
         that changes every round"
    );

    // Byte identity is the correctness gate of the comparison.
    let text = String::from("round 0");
    let blocks = suffix(&content, &text);
    let cached = assemble(&parts, &blocks).expect("the cached path assembles");
    let naive = assemble_naive(&naive_parts, &blocks).expect("the naive path assembles");
    println!(
        "byte-identical bodies: {} ({} bytes; copied {}, suffix serialized {})",
        cached.bytes == naive.bytes,
        cached.byte_len(),
        cached.copied_bytes,
        cached.suffix_bytes
    );
    assert_eq!(cached.bytes, naive.bytes, "the two paths must agree");
    let full = recompute_full(&parts, &blocks);
    assert_eq!(
        cached
            .budget
            .differences(&BudgetSummary::from_report(&full.report)),
        Vec::<&'static str>::new(),
        "the incremental budget must equal the full recomputation"
    );

    let mut rows = Vec::new();
    for which in ["cached", "naive", "control"] {
        let mut row = Row::new(which);
        for round in 0..WARMUP + SAMPLES {
            let text = format!("round {round}");
            let blocks = suffix(&content, &text);
            let before = (
                ALLOCATIONS.load(Ordering::Relaxed),
                ALLOCATED_BYTES.load(Ordering::Relaxed),
            );
            let start = Instant::now();
            let copied = match which {
                "cached" => {
                    let assembled = assemble(&parts, &blocks).expect("assembles");
                    black_box(&assembled);
                    (assembled.copied_bytes, assembled.byte_len())
                }
                "naive" => {
                    let assembled = assemble_naive(&naive_parts, &blocks).expect("assembles");
                    black_box(&assembled);
                    (assembled.copied_bytes, assembled.byte_len())
                }
                _ => {
                    let full = recompute_full(&parts, &blocks);
                    black_box(&full);
                    (0, 0)
                }
            };
            let elapsed = start.elapsed().as_nanos() as u64;
            let after = (
                ALLOCATIONS.load(Ordering::Relaxed),
                ALLOCATED_BYTES.load(Ordering::Relaxed),
            );
            if round >= WARMUP {
                row.samples.push(elapsed);
                row.allocations.push(after.0 - before.0);
                row.allocated_bytes.push(after.1 - before.1);
                row.copied_bytes = copied.0;
                row.body_bytes = copied.1;
            }
        }
        rows.push(row);
    }

    println!(
        "{:<10} {:>8} {:>11} {:>11} {:>11} {:>11} {:>10} {:>13} {:>13}",
        "scenario", "samples", "p50_us", "p95_us", "p99_us", "max_us", "allocs", "alloc_bytes",
        "copied_bytes"
    );
    for row in &rows {
        row.print();
    }

    let cached = &rows[0];
    let naive = &rows[1];
    println!(
        "cached vs naive: p50 {:.2}x, p95 {:.2}x, p99 {:.2}x; body {} bytes",
        naive.quantile_us(50) / cached.quantile_us(50).max(f64::MIN_POSITIVE),
        naive.quantile_us(95) / cached.quantile_us(95).max(f64::MIN_POSITIVE),
        naive.quantile_us(99) / cached.quantile_us(99).max(f64::MIN_POSITIVE),
        cached.body_bytes
    );
}
