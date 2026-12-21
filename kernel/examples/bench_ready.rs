//! Latency of the ready-block store: `get` on a hit, `insert` on a miss, and
//! the memory the store accounts for.
//!
//! ```text
//! cargo run --offline --release --all-features --example bench_ready
//! ```
//!
//! The store never encodes, so the payloads here are synthetic fields as
//! large as the data URL of a 640 x 480 JPEG at quality 80, built outside
//! the timed region. Every sample times one call of the store and nothing
//! else; keys, blocks and the correctness checks are outside it too.
//!
//! The insert rows run against a full store, so every insert evicts the
//! block that was read longest ago and frees its payload, as it does in
//! steady state. The last row inserts into an empty store, for comparison.
//! Percentiles are nearest-rank over the samples of one run, in microseconds.
use std::{
    hint::black_box,
    sync::Arc,
    time::Instant,
};

use hyperreactor_kernel::{
    Handle, Kernel, Rights,
    media::{
        ready::{Dpr, FrameKind, Geometry, Invalidation, Payload, ReadyBlock, ReadyKey, ReadyStore, Region},
        timeline::{Format, Scale},
    },
};

/// Feeds of the scenario.
const FEEDS: usize = 8;
/// Frame generations per feed in the warmed store.
const FRAMES: usize = 8;
/// Bytes of one payload: a 640 x 480 JPEG at quality 80 is about 108 600
/// bytes, a data URL of it about 144 800 characters.
const PAYLOAD_BYTES: usize = 145_000;
/// Lookups measured for `contains`, `get` and `get_latest`.
const LOOKUP_SAMPLES: usize = 200_000;
/// Inserts measured per insert row.
const INSERT_SAMPLES: usize = 20_000;
/// Samples of the timer itself.
const TIMER_SAMPLES: usize = 20_000;
/// Calls before the first recorded sample of every row.
const WARMUP: usize = 2_000;
const ENCODER_VERSION: u32 = 1;

struct Row {
    name: &'static str,
    samples: usize,
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

impl Row {
    fn of(name: &'static str, mut nanos: Vec<u64>) -> Self {
        nanos.sort_unstable();
        Self {
            name,
            samples: nanos.len(),
            p50: percentile(&nanos, 0.50),
            p95: percentile(&nanos, 0.95),
            p99: percentile(&nanos, 0.99),
            max: percentile(&nanos, 1.00),
        }
    }
}

/// Nearest-rank percentile of sorted nanosecond samples, in microseconds:
/// the `ceil(p * n)`-th smallest sample, counted from one.
fn percentile(sorted: &[u64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = (p * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted[rank.min(sorted.len()) - 1] as f64 / 1e3
}

fn region() -> Region {
    Region::new(0, 0, 640, 480).expect("a region inside the coordinate space")
}

fn base_key(trigger: Handle, feed: usize) -> ReadyKey {
    ReadyKey {
        trigger,
        version: 3,
        feed_id: Arc::from(format!("feed-{feed}")),
        frame_generation: 0,
        geometry: Geometry::new(
            region(),
            (0, 0),
            Scale::Device,
            Dpr::new(1.0).expect("dpr 1"),
            (640, 480),
        ),
        format: Format::Raw,
        quality: 80,
        scene: 5,
        interaction: 0,
    }
}

fn payload(text: &str) -> Payload {
    Payload::Field(Arc::from(text))
}

fn block(key: ReadyKey, kind: FrameKind, text: &str, trigger: Handle, captured_us: u64) -> ReadyBlock {
    ReadyBlock::new(
        key,
        kind,
        payload(text),
        [trigger],
        captured_us,
        captured_us + 1_000,
        ENCODER_VERSION,
    )
    .expect("a block with a payload and a reader")
}

/// The single Trigger of the scenario: the reader of every block.
fn scenario_trigger() -> Handle {
    Kernel::new(1)
        .register(0, Rights::ALL)
        .expect("a free slot of a fresh kernel")
}

fn timer_row() -> Row {
    let mut nanos = Vec::with_capacity(TIMER_SAMPLES);
    for i in 0..(WARMUP + TIMER_SAMPLES) {
        let start = Instant::now();
        let elapsed = start.elapsed().as_nanos() as u64;
        black_box(elapsed);
        if i >= WARMUP {
            nanos.push(elapsed);
        }
    }
    Row::of("timer/empty", nanos)
}

/// A store warmed with `FEEDS * FRAMES` blocks of one pool.
fn warmed(trigger: Handle, text: &str, kind: FrameKind) -> (ReadyStore, Vec<ReadyKey>) {
    let mut keys = Vec::with_capacity(FEEDS * FRAMES);
    let mut blocks = Vec::with_capacity(FEEDS * FRAMES);
    for feed in 0..FEEDS {
        for frame in 0..FRAMES {
            let key = ReadyKey {
                frame_generation: frame as u64 + 1,
                ..base_key(trigger, feed)
            };
            blocks.push(block(key.clone(), kind, text, trigger, 1_000 + frame as u64));
            keys.push(key);
        }
    }
    // Room for exactly the warmed blocks: the next insert evicts one.
    let capacity = blocks.len() * (blocks[0].footprint() + ReadyStore::ENTRY_OVERHEAD);
    let mut store = ReadyStore::new(capacity);
    for block in blocks {
        store.insert(block).expect("room for the warmed blocks");
    }
    let stats = store.stats();
    assert_eq!(stats.blocks, FEEDS * FRAMES);
    assert_eq!(stats.bytes, capacity);
    (store, keys)
}

fn contains_row(store: &mut ReadyStore, keys: &[ReadyKey]) -> Row {
    let mut nanos = Vec::with_capacity(LOOKUP_SAMPLES);
    for i in 0..(WARMUP + LOOKUP_SAMPLES) {
        let key = &keys[i % keys.len()];
        let start = Instant::now();
        let found = store.contains(black_box(key));
        let elapsed = start.elapsed().as_nanos() as u64;
        assert!(found, "the warmed store holds every key");
        if i >= WARMUP {
            nanos.push(elapsed);
        }
    }
    Row::of("contains/hit", nanos)
}

fn get_row(store: &mut ReadyStore, keys: &[ReadyKey], trigger: Handle) -> Row {
    let mut nanos = Vec::with_capacity(LOOKUP_SAMPLES);
    for i in 0..(WARMUP + LOOKUP_SAMPLES) {
        let key = &keys[i % keys.len()];
        let start = Instant::now();
        let hit = store.get(black_box(key), trigger);
        let elapsed = start.elapsed().as_nanos() as u64;
        assert!(hit.is_some(), "the warmed store holds every key");
        if i >= WARMUP {
            nanos.push(elapsed);
        }
    }
    Row::of("get/hit", nanos)
}

fn get_latest_row(store: &mut ReadyStore, keys: &[ReadyKey], trigger: Handle) -> Row {
    let mut nanos = Vec::with_capacity(LOOKUP_SAMPLES);
    for i in 0..(WARMUP + LOOKUP_SAMPLES) {
        let key = &keys[i % keys.len()];
        let start = Instant::now();
        let hit = store.get_latest(black_box(key), trigger);
        let elapsed = start.elapsed().as_nanos() as u64;
        assert!(hit.is_some(), "the private pool holds every key");
        if i >= WARMUP {
            nanos.push(elapsed);
        }
    }
    Row::of("get_latest/hit", nanos)
}

/// Inserts into a full store: every insert evicts the block read longest
/// ago and frees its payload.
fn insert_full_row(store: &mut ReadyStore, trigger: Handle, text: &str) -> Row {
    let mut nanos = Vec::with_capacity(INSERT_SAMPLES);
    let before = store.stats();
    for i in 0..(WARMUP + INSERT_SAMPLES) {
        let key = ReadyKey {
            frame_generation: 10_000 + i as u64,
            ..base_key(trigger, i % FEEDS)
        };
        let block = block(key, FrameKind::Planned, text, trigger, 100_000 + i as u64);
        let start = Instant::now();
        let outcome = store.insert(block);
        let elapsed = start.elapsed().as_nanos() as u64;
        assert!(outcome.is_ok(), "a full store evicts: {outcome:?}");
        if i >= WARMUP {
            nanos.push(elapsed);
        }
    }
    let after = store.stats();
    assert_eq!(after.blocks, before.blocks, "the store stays full");
    assert_eq!(after.bytes, before.bytes, "the store stays at its bound");
    assert_eq!(after.evictions - before.evictions, (WARMUP + INSERT_SAMPLES) as u64);
    assert_eq!(after.rejected, before.rejected);
    Row::of("insert/miss-full", nanos)
}

/// Inserts into an empty store: nothing is evicted and nothing is freed.
fn insert_empty_row(trigger: Handle, text: &str) -> Row {
    let mut store = ReadyStore::new(1 << 30);
    let mut nanos = Vec::with_capacity(INSERT_SAMPLES);
    for i in 0..(WARMUP + INSERT_SAMPLES) {
        let key = ReadyKey {
            frame_generation: 10_000 + i as u64,
            ..base_key(trigger, i % FEEDS)
        };
        let block = block(key, FrameKind::Planned, text, trigger, 100_000 + i as u64);
        let start = Instant::now();
        let outcome = store.insert(block);
        let elapsed = start.elapsed().as_nanos() as u64;
        assert!(outcome.is_ok(), "the store is empty: {outcome:?}");
        // Emptying the store is not part of the measured call.
        assert_eq!(store.invalidate(Invalidation::All), 1);
        if i >= WARMUP {
            nanos.push(elapsed);
        }
    }
    assert_eq!(store.stats().evictions, 0);
    Row::of("insert/miss-empty", nanos)
}

fn main() {
    let trigger = scenario_trigger();
    let text = "A".repeat(PAYLOAD_BYTES);
    let (mut store, keys) = warmed(trigger, &text, FrameKind::Planned);
    let (mut latest, latest_keys) = warmed(trigger, &text, FrameKind::Latest);
    let warmed_stats = store.stats();

    let rows = vec![
        timer_row(),
        contains_row(&mut store, &keys),
        get_row(&mut store, &keys, trigger),
        get_latest_row(&mut latest, &latest_keys, trigger),
        insert_full_row(&mut store, trigger, &text),
        insert_empty_row(trigger, &text),
    ];

    println!(
        "bench_ready: {} feeds x {} frames, {} payload bytes per block, {} blocks",
        FEEDS,
        FRAMES,
        PAYLOAD_BYTES,
        keys.len()
    );
    println!("platform: {} {}", std::env::consts::ARCH, std::env::consts::OS);
    println!();
    println!("{:<20} {:>9} {:>10} {:>10} {:>10} {:>10}", "row", "samples", "p50 us", "p95 us", "p99 us", "max us");
    for row in &rows {
        println!(
            "{:<20} {:>9} {:>10.3} {:>10.3} {:>10.3} {:>10.3}",
            row.name, row.samples, row.p50, row.p95, row.p99, row.max
        );
    }
    println!();
    let per_block = warmed_stats.bytes - warmed_stats.payload_bytes;
    println!("memory of the warmed store ({} blocks):", warmed_stats.blocks);
    println!("  payload bytes      {}", warmed_stats.payload_bytes);
    println!("  accounted bytes    {}", warmed_stats.bytes);
    println!("  capacity bytes     {}", warmed_stats.capacity_bytes);
    println!(
        "  overhead per block {} bytes (block, feed id, readers, map key and slot, eviction index, Arc headers)",
        per_block / warmed_stats.blocks.max(1)
    );
    let stats = store.stats();
    println!();
    println!(
        "after the rows: blocks {}, payload bytes {}, accounted bytes {}, hits {}, misses {}, evictions {}, rejected {}",
        stats.blocks, stats.payload_bytes, stats.bytes, stats.hits, stats.misses, stats.evictions, stats.rejected
    );
}
