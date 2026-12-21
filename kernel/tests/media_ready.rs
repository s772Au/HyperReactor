//! Integration tests for the ready-block store (task T-READY, P1-F).
//!
//! The store never encodes. `Producer` below stands in for the pre-roll
//! encode pool and the round that reads what it prepared: it asks the store
//! whether a key is there, encodes only when it is not, and counts the calls
//! of its fake encoder. That is what lets a test prove that a warmed block
//! costs no encoder call at all.
//!
//! Every expectation is computed from the blocks themselves (footprints,
//! lookup counts, eviction order), not from constants copied out of the
//! store.
use std::sync::Arc;

use hyperreactor_kernel::{
    Handle, Kernel, Rights,
    media::{
        frame::{InteractionEvent, InteractionKind},
        ready::{
            BlockError, Dpr, FrameKind, Geometry, Invalidation, InsertError, Payload, ReadyBlock, ReadyKey, ReadyStore,
            Region, frame_generation, interaction_generation,
        },
        timeline::{Format, Scale},
    },
    roi::Roi,
};

const ENCODER_VERSION: u32 = 7;

/// A Trigger handle of a kernel of its own, so handles of different slots
/// never compare equal by accident.
fn handle(slot: usize) -> Handle {
    Kernel::new(slot + 1)
        .register(slot, Rights::ALL)
        .expect("a free slot of a fresh kernel")
}

fn region(x: i32, y: i32, width: u32, height: u32) -> Region {
    Region::new(x, y, width, height).expect("a region inside the coordinate space")
}

/// A device-scale geometry whose image is as large as the region it covers.
fn geometry(x: i32, y: i32, width: u32, height: u32) -> Geometry {
    Geometry::new(
        region(x, y, width, height),
        (x, y),
        Scale::Device,
        Dpr::new(1.0).expect("dpr 1"),
        (width, height),
    )
}

/// The key every test starts from: Trigger 0, version 3, feed `main`, frame
/// 41, a 64 x 48 region at the origin, `raw` at quality 80, scene 5.
fn key(trigger: Handle) -> ReadyKey {
    ReadyKey {
        trigger,
        version: 3,
        feed_id: Arc::from("main"),
        frame_generation: 41,
        geometry: geometry(0, 0, 64, 48),
        format: Format::Raw,
        quality: 80,
        scene: 5,
        interaction: 0,
    }
}

fn jpeg(bytes: &[u8]) -> Payload {
    Payload::Jpeg(Arc::from(bytes))
}

fn field(text: &str) -> Payload {
    Payload::Field(Arc::from(text))
}

/// A planned block captured at 1 000 µs for the deadline 2 000 µs.
fn block(key: &ReadyKey, payload: Payload, readers: &[Handle]) -> ReadyBlock {
    ReadyBlock::new(
        key.clone(),
        FrameKind::Planned,
        payload,
        readers.iter().copied(),
        1_000,
        2_000,
        ENCODER_VERSION,
    )
    .expect("a block with a payload and a reader")
}

/// What the store accounts for one block: its footprint and its slot.
fn cost(block: &ReadyBlock) -> usize {
    block.footprint() + ReadyStore::ENTRY_OVERHEAD
}

/// Counts how often it was asked to encode. What it returns depends on every
/// field of the key, so a test can tell which block it got back.
#[derive(Default)]
struct CountingEncoder {
    calls: usize,
}

impl CountingEncoder {
    fn encode(&mut self, key: &ReadyKey) -> Payload {
        self.calls += 1;
        let region = key.geometry.region();
        field(&format!(
            "jpeg t{} v{} {} f{} {}x{}+{}+{} {} q{} s{}",
            key.trigger.slot(),
            key.version,
            key.feed_id,
            key.frame_generation,
            region.width(),
            region.height(),
            region.x(),
            region.y(),
            key.format.as_str(),
            key.quality,
            key.scene
        ))
    }
}

/// Stands in for the pre-roll encode pool and the round that reads its blocks.
struct Producer {
    store: ReadyStore,
    encoder: CountingEncoder,
    /// Why the store refused a block, in order.
    refused: Vec<InsertError>,
}

impl Producer {
    fn new(capacity_bytes: usize) -> Self {
        Self {
            store: ReadyStore::new(capacity_bytes),
            encoder: CountingEncoder::default(),
            refused: Vec::new(),
        }
    }

    /// What pre-roll does for one deadline: skip the encoder when the store
    /// already holds the block, otherwise encode and store. `None` means the
    /// store refused the block and the round has to sample live.
    fn prepare(&mut self, key: &ReadyKey, reader: Handle) -> Option<Arc<ReadyBlock>> {
        if !self.store.contains(key) {
            let payload = self.encoder.encode(key);
            let block = ReadyBlock::new(
                key.clone(),
                FrameKind::Planned,
                payload,
                [reader],
                1_000,
                2_000,
                ENCODER_VERSION,
            )
            .expect("the encoder returned a payload");
            if let Err(reason) = self.store.insert(block) {
                self.refused.push(reason);
                return None;
            }
        }
        self.store.get(key, reader)
    }
}

// ------------------------------------------------------------- warm blocks

#[test]
fn a_warm_block_costs_no_encoder_call() {
    let trigger = handle(0);
    let key = key(trigger);
    let mut producer = Producer::new(1 << 20);

    let first = producer.prepare(&key, trigger).expect("the first round encodes");
    assert_eq!(producer.encoder.calls, 1);
    assert_eq!(first.payload().field(), Some("jpeg t0 v3 main f41 64x48+0+0 raw q80 s5"));
    assert_eq!(first.captured_us(), 1_000);
    assert_eq!(first.deadline_us(), 2_000);
    assert_eq!(first.encoder_version(), ENCODER_VERSION);

    // The warm-up is over: from here on the encoder has to stay untouched.
    producer.encoder.calls = 0;
    let mut rounds = Vec::new();
    for _ in 0..200 {
        rounds.push(producer.prepare(&key, trigger).expect("a warm block"));
    }
    assert_eq!(producer.encoder.calls, 0);
    assert!(
        rounds.iter().all(|block| Arc::ptr_eq(block, &first)),
        "every round reads the very same block"
    );

    // One miss (`contains` before the first encode), then one hit of
    // `contains` and one of `get` per round.
    let stats = producer.store.stats();
    assert_eq!(stats.blocks, 1);
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 1 + 2 * 200);
    assert_eq!(stats.denied, 0);
    assert_eq!(stats.evictions, 0);
    assert_eq!(stats.rejected, 0);
    assert_eq!(stats.bytes, cost(&first));
    assert_eq!(stats.payload_bytes, first.payload_len());
}

#[test]
fn a_hit_shares_the_payload_instead_of_copying_it() {
    let trigger = handle(0);
    let key = key(trigger);
    let mut store = ReadyStore::new(1 << 20);
    let bytes: Arc<[u8]> = Arc::from(&b"\xff\xd8\xff\xe0 jpeg bytes"[..]);
    store
        .insert(block(&key, Payload::Jpeg(Arc::clone(&bytes)), &[trigger]))
        .expect("the store has room");

    let hit = store.get(&key, trigger).expect("the block is there");
    assert!(
        Arc::ptr_eq(hit.payload().jpeg_arc().expect("jpeg bytes"), &bytes),
        "the reader gets the buffer that was stored, not a copy"
    );
    assert_eq!(hit.payload().jpeg(), Some(&b"\xff\xd8\xff\xe0 jpeg bytes"[..]));
    assert_eq!(hit.payload().field(), None);
    assert_eq!(hit.key(), &key);
    assert_eq!(hit.kind(), FrameKind::Planned);

    // A reader that holds a block keeps it after the store has forgotten it.
    assert_eq!(store.invalidate(Invalidation::All), 1);
    assert_eq!(store.stats().blocks, 0);
    assert_eq!(hit.payload().jpeg(), Some(&b"\xff\xd8\xff\xe0 jpeg bytes"[..]));
    assert!(store.get(&key, trigger).is_none());
}

#[test]
fn a_second_block_under_the_same_key_is_refused() {
    let trigger = handle(0);
    let key = key(trigger);
    let mut store = ReadyStore::new(1 << 20);
    let first = block(&key, field("first"), &[trigger]);
    let stored = cost(&first);
    store.insert(first).expect("the store has room");

    let error = store
        .insert(block(&key, field("second"), &[trigger]))
        .expect_err("one key never maps to two payloads");
    assert_eq!(error, InsertError::DuplicateKey);
    assert_eq!(error.to_string(), "the key is already in the store");

    let hit = store.get(&key, trigger).expect("the first block stays");
    assert_eq!(hit.payload().field(), Some("first"));
    let stats = store.stats();
    assert_eq!(stats.blocks, 1);
    assert_eq!(stats.rejected, 1);
    assert_eq!(stats.bytes, stored);

    // The other pool is another place: the same key may live in both.
    let latest = ReadyBlock::new(key.clone(), FrameKind::Latest, field("latest"), [trigger], 1_000, 2_000, 1)
        .expect("a block with a payload and a reader");
    store.insert(latest).expect("the private pool has room");
    assert_eq!(store.stats().blocks, 2);
}

// ---------------------------------------------------------------- the key

#[test]
fn no_key_field_is_shared_with_another_block() {
    let trigger = handle(0);
    let other = handle(1);
    let base = key(trigger);
    let mut store = ReadyStore::new(1 << 20);
    store.insert(block(&base, field("base"), &[trigger])).expect("the store has room");

    let variants: Vec<(&str, ReadyKey)> = vec![
        ("trigger", ReadyKey { trigger: other, ..base.clone() }),
        ("version", ReadyKey { version: 4, ..base.clone() }),
        ("feed id", ReadyKey { feed_id: Arc::from("side"), ..base.clone() }),
        ("frame generation", ReadyKey { frame_generation: 42, ..base.clone() }),
        ("roi", ReadyKey { geometry: geometry(0, 0, 32, 24), ..base.clone() }),
        ("roi origin", ReadyKey { geometry: geometry(8, 8, 64, 48), ..base.clone() }),
        ("format", ReadyKey { format: Format::Grid, ..base.clone() }),
        ("quality", ReadyKey { quality: 60, ..base.clone() }),
        ("scene", ReadyKey { scene: 6, ..base.clone() }),
    ];
    for (name, variant) in &variants {
        assert!(!store.contains(variant), "{name} must not share the block");
        assert!(store.get(variant, trigger).is_none(), "{name} must not be read");
    }
    assert!(store.contains(&base));
    assert!(store.get(&base, trigger).is_some());

    let stats = store.stats();
    assert_eq!(stats.blocks, 1);
    assert_eq!(stats.hits, 2);
    assert_eq!(stats.misses, 2 * variants.len() as u64);
    assert_eq!(stats.denied, 0);
}

#[test]
fn every_geometry_field_separates_blocks() {
    let trigger = handle(0);
    let base = key(trigger);
    let region = region(0, 0, 64, 48);
    let dpr = Dpr::new(1.0).expect("dpr 1");
    let mut store = ReadyStore::new(1 << 20);
    store.insert(block(&base, field("base"), &[trigger])).expect("the store has room");

    let variants = [
        ("origin_dev", Geometry::new(region, (1, 0), Scale::Device, dpr, (64, 48))),
        ("scale", Geometry::new(region, (0, 0), Scale::Css, dpr, (64, 48))),
        ("dpr", Geometry::new(region, (0, 0), Scale::Device, Dpr::new(1.5).expect("dpr 1.5"), (64, 48))),
        ("size", Geometry::new(region, (0, 0), Scale::Device, dpr, (32, 24))),
    ];
    for (name, geometry) in variants {
        let variant = ReadyKey { geometry, ..base.clone() };
        assert!(!store.contains(&variant), "{name} must not share the block");
    }
    assert!(store.contains(&base));
    assert_eq!(store.stats().blocks, 1);
}

#[test]
fn two_triggers_with_one_feed_id_never_share_a_region() {
    let wide = handle(0);
    let narrow = handle(1);
    let wide_key = key(wide);
    let narrow_key = ReadyKey {
        trigger: narrow,
        geometry: geometry(16, 12, 32, 24),
        ..key(narrow)
    };
    let mut store = ReadyStore::new(1 << 20);
    store
        .insert(block(&wide_key, field("wide"), &[wide]))
        .expect("the store has room");
    store
        .insert(block(&narrow_key, field("narrow"), &[narrow]))
        .expect("the store has room");

    // The reader of the small region asks with its own key, and asks for the
    // block of the large region under the large region's key: neither exists
    // for it.
    assert!(store.get(&wide_key, narrow).is_none());
    assert!(store.get(&narrow_key, wide).is_none());
    assert_eq!(store.get(&wide_key, wide).expect("its own block").payload().field(), Some("wide"));
    assert_eq!(store.get(&narrow_key, narrow).expect("its own block").payload().field(), Some("narrow"));

    let stats = store.stats();
    assert_eq!(stats.blocks, 2);
    assert_eq!(stats.hits, 2);
    assert_eq!(stats.misses, 2);
    assert_eq!(stats.denied, 2, "each Trigger was refused the block of the other");
}

#[test]
fn a_frame_set_has_one_generation() {
    assert_eq!(frame_generation(&[41]), 41, "one frame is its own id");
    assert_eq!(frame_generation(&[7, 9]), frame_generation(&[7, 9]));
    assert_ne!(frame_generation(&[7, 9]), frame_generation(&[9, 7]));
    assert_ne!(frame_generation(&[7, 9]), frame_generation(&[7, 10]));
    assert_ne!(frame_generation(&[7, 9]), frame_generation(&[7, 9, 11]));
    assert_ne!(frame_generation(&[7]), frame_generation(&[7, 7]));
}

// ------------------------------------------------------------- the readers

#[test]
fn a_reader_outside_the_block_cannot_get_it() {
    let owner = handle(0);
    let guest = handle(1);
    let stranger = handle(2);
    let key = key(owner);
    let mut store = ReadyStore::new(1 << 20);
    store
        .insert(block(&key, field("secret"), &[owner, guest, guest]))
        .expect("the store has room");

    assert!(store.get(&key, stranger).is_none());
    let stats = store.stats();
    assert_eq!(stats.denied, 1);
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 0);
    assert_eq!(stats.blocks, 1, "a refused read leaves the block where it is");

    let hit = store.get(&key, guest).expect("a reader on the list");
    assert_eq!(hit.readers(), &[owner, guest], "the list has no duplicates");
    assert!(hit.is_readable_by(guest));
    assert!(!hit.is_readable_by(stranger));
    let stats = store.stats();
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.denied, 1);
    assert_eq!(stats.blocks, 1);
}

#[test]
fn revocation_drops_the_blocks_of_the_reader() {
    let owner = handle(0);
    let guest = handle(1);
    let stranger = handle(2);
    let own = key(owner);
    let shared = ReadyKey { frame_generation: 42, ..key(owner) };
    let foreign = key(stranger);
    let mut store = ReadyStore::new(1 << 20);
    store.insert(block(&own, field("own"), &[owner])).expect("the store has room");
    store
        .insert(block(&shared, field("shared"), &[owner, guest]))
        .expect("the store has room");
    store
        .insert(block(&foreign, field("foreign"), &[stranger]))
        .expect("the store has room");

    // The guest loses its right to view: the one block that lists it goes,
    // the blocks of the others stay.
    assert_eq!(store.invalidate(Invalidation::Revoked { reader: guest }), 1);
    assert!(store.get(&shared, owner).is_none());
    assert!(store.get(&shared, guest).is_none());
    assert!(store.get(&own, owner).is_some());
    assert!(store.get(&foreign, stranger).is_some());

    assert_eq!(store.invalidate(Invalidation::Revoked { reader: owner }), 1);
    assert!(store.get(&own, owner).is_none());
    assert!(store.get(&foreign, stranger).is_some());

    assert_eq!(store.invalidate(Invalidation::Revoked { reader: guest }), 0);
    let stats = store.stats();
    assert_eq!(stats.blocks, 1);
    assert_eq!(stats.invalidated, 2);
    assert_eq!(stats.evictions, 0);
}

#[test]
fn a_refused_read_changes_nothing() {
    let owner = handle(0);
    let stranger = handle(1);
    let first = key(owner);
    let second = ReadyKey { frame_generation: 42, ..key(owner) };
    let one = block(&first, field("0123456789"), &[owner]);
    let two = block(&second, field("0123456789"), &[owner]);
    let each = cost(&one);
    let mut store = ReadyStore::new(2 * each);
    store.insert(one).expect("room for two");
    store.insert(two).expect("room for two");

    assert!(store.get(&first, stranger).is_none());
    assert!(store.get(&second, stranger).is_none());
    let stats = store.stats();
    assert_eq!(stats.denied, 2);
    assert_eq!(stats.blocks, 2);

    // The first block is still the one read longest ago.
    let third = ReadyKey { frame_generation: 43, ..key(owner) };
    store
        .insert(block(&third, field("0123456789"), &[owner]))
        .expect("one block makes room");
    assert!(store.get(&first, owner).is_none());
    assert!(store.get(&second, owner).is_some());
    assert!(store.get(&third, owner).is_some());
}

// --------------------------------------------------------- memory and LRU

#[test]
fn the_store_evicts_the_least_recently_read_block_first() {
    let trigger = handle(0);
    let keys: Vec<ReadyKey> = (41..44)
        .map(|frame_generation| ReadyKey { frame_generation, ..key(trigger) })
        .collect();
    let blocks: Vec<ReadyBlock> = keys.iter().map(|key| block(key, field("0123456789"), &[trigger])).collect();
    let each = cost(&blocks[0]);
    let mut store = ReadyStore::new(3 * each);
    for block in blocks {
        store.insert(block).expect("room for three blocks");
    }
    assert_eq!(store.stats().bytes, 3 * each);

    // Reading the oldest block makes the second one the least recently read.
    assert!(store.get(&keys[0], trigger).is_some());
    let fourth = ReadyKey { frame_generation: 44, ..key(trigger) };
    store
        .insert(block(&fourth, field("0123456789"), &[trigger]))
        .expect("one block is evicted");
    let stats = store.stats();
    assert_eq!(stats.evictions, 1);
    assert_eq!(stats.blocks, 3);
    assert_eq!(stats.bytes, 3 * each);
    assert_eq!(stats.payload_bytes, 3 * "0123456789".len());
    assert!(store.get(&keys[1], trigger).is_none(), "the block read longest ago went first");
    assert!(store.get(&keys[0], trigger).is_some());
    assert!(store.get(&keys[2], trigger).is_some());
    assert!(store.get(&fourth, trigger).is_some());
}

#[test]
fn only_a_read_keeps_a_block_alive() {
    let trigger = handle(0);
    let keys: Vec<ReadyKey> = (41..44)
        .map(|frame_generation| ReadyKey { frame_generation, ..key(trigger) })
        .collect();
    let blocks: Vec<ReadyBlock> = keys.iter().map(|key| block(key, field("0123456789"), &[trigger])).collect();
    let each = cost(&blocks[0]);
    let mut store = ReadyStore::new(3 * each);
    for block in blocks {
        store.insert(block).expect("room for three blocks");
    }

    // `contains` answers the question of the encoder; it is not a read and
    // does not move the block in the eviction order.
    assert!(store.contains(&keys[0]));
    let fourth = ReadyKey { frame_generation: 44, ..key(trigger) };
    store
        .insert(block(&fourth, field("0123456789"), &[trigger]))
        .expect("one block is evicted");
    assert!(store.get(&keys[0], trigger).is_none());

    // A read does: the second block is read, so the third one goes next.
    assert!(store.get(&keys[1], trigger).is_some());
    let fifth = ReadyKey { frame_generation: 45, ..key(trigger) };
    store
        .insert(block(&fifth, field("0123456789"), &[trigger]))
        .expect("one block is evicted");
    assert!(store.get(&keys[2], trigger).is_none());
    assert!(store.get(&keys[1], trigger).is_some());
    assert_eq!(store.stats().evictions, 2);
}

#[test]
fn a_block_that_needs_more_room_evicts_in_order() {
    let trigger = handle(0);
    let keys: Vec<ReadyKey> = (41..45)
        .map(|frame_generation| ReadyKey { frame_generation, ..key(trigger) })
        .collect();
    let small: Vec<ReadyBlock> = keys.iter().map(|key| block(key, field("0123456789"), &[trigger])).collect();
    let each = cost(&small[0]);
    let mut store = ReadyStore::new(4 * each);
    for block in small {
        store.insert(block).expect("room for four blocks");
    }
    assert!(store.get(&keys[3], trigger).is_some());

    // A payload that is a little larger than one small block: two evictions
    // are not enough, three are, so the three read longest ago go and the
    // one just read stays.
    let large = ReadyKey { frame_generation: 45, ..key(trigger) };
    let big_len = each + 20;
    let big = block(&large, field(&"x".repeat(big_len)), &[trigger]);
    let big_cost = cost(&big);
    store.insert(big).expect("three blocks make room");

    let stats = store.stats();
    assert_eq!(stats.evictions, 3);
    assert_eq!(stats.blocks, 2);
    assert_eq!(stats.bytes, each + big_cost);
    assert_eq!(stats.payload_bytes, "0123456789".len() + big_len);
    for gone in &keys[..3] {
        assert!(store.get(gone, trigger).is_none());
    }
    assert!(store.get(&keys[3], trigger).is_some());
    assert!(store.get(&large, trigger).is_some());
}

#[test]
fn a_block_larger_than_the_store_is_refused_with_a_reason() {
    let trigger = handle(0);
    let kept = block(&key(trigger), field("0123456789"), &[trigger]);
    let each = cost(&kept);
    let mut store = ReadyStore::new(2 * each);
    store.insert(kept).expect("the store has room");

    let huge = block(
        &ReadyKey { frame_generation: 42, ..key(trigger) },
        field(&"x".repeat(3 * each)),
        &[trigger],
    );
    let needed = cost(&huge);
    let error = store.insert(huge).expect_err("the store refuses the block");
    assert_eq!(
        error,
        InsertError::OverCapacity {
            needed,
            capacity: 2 * each
        }
    );
    assert_eq!(
        error.to_string(),
        format!("the block needs {needed} bytes, the store holds {}", 2 * each)
    );

    // Nothing was evicted for a block that can never fit.
    let stats = store.stats();
    assert_eq!(stats.blocks, 1);
    assert_eq!(stats.evictions, 0);
    assert_eq!(stats.rejected, 1);
    assert_eq!(stats.bytes, each);
    assert!(store.get(&key(trigger), trigger).is_some());
}

#[test]
fn an_overloaded_store_degrades_explicitly() {
    let trigger = handle(0);
    let key = key(trigger);
    let mut producer = Producer::new(0);

    // The store holds nothing: the producer is told why, and the round has
    // to sample live.
    assert!(producer.prepare(&key, trigger).is_none());
    let needed = cost(&block(&key, field("jpeg t0 v3 main f41 64x48+0+0 raw q80 s5"), &[trigger]));
    assert_eq!(
        producer.refused,
        vec![InsertError::OverCapacity {
            needed,
            capacity: 0
        }]
    );
    assert_eq!(producer.encoder.calls, 1);

    let stats = producer.store.stats();
    assert_eq!(stats.blocks, 0);
    assert_eq!(stats.bytes, 0);
    assert_eq!(stats.rejected, 1);
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 0);
    assert_eq!(stats.evictions, 0);
}

// ----------------------------------------------------------- invalidation

/// The keys of the blocks the invalidation test works with.
struct Fixture {
    store: ReadyStore,
    keys: Vec<(&'static str, ReadyKey)>,
    costs: Vec<usize>,
    /// The Trigger the blocks named `a ...` belong to.
    a: Handle,
    /// The Trigger the blocks named `b ...` belong to.
    b: Handle,
}

impl Fixture {
    /// Nine planned blocks that differ in exactly the fields under test.
    fn new() -> Self {
        let a = handle(0);
        let b = handle(1);
        let base = key(a);
        let g2 = geometry(16, 12, 32, 24);
        let specs: Vec<(&'static str, ReadyKey, u64)> = vec![
            ("a v3 raw g1 s5", base.clone(), 1_000),
            ("a v4 raw g1 s5", ReadyKey { version: 4, ..base.clone() }, 2_000),
            ("a v3 grid g1 s5", ReadyKey { format: Format::Grid, ..base.clone() }, 1_000),
            ("a v3 raw q60 s5", ReadyKey { quality: 60, ..base.clone() }, 1_000),
            ("a v3 raw g2 s5", ReadyKey { geometry: g2, ..base.clone() }, 1_000),
            ("b v3 raw g1 s5", key(b), 1_000),
            ("a v3 raw g1 s6", ReadyKey { scene: 6, ..base.clone() }, 1_000),
            ("a v3 raw g1 s5 late", ReadyKey { frame_generation: 42, ..base }, 5_000),
            ("b v4 raw g1 s6", ReadyKey { version: 4, scene: 6, ..key(b) }, 1_000),
        ];
        let mut store = ReadyStore::new(1 << 20);
        let mut keys = Vec::new();
        let mut costs = Vec::new();
        for (name, key, deadline_us) in specs {
            let block = ReadyBlock::new(
                key.clone(),
                FrameKind::Planned,
                field(name),
                [key.trigger],
                900,
                deadline_us,
                ENCODER_VERSION,
            )
            .expect("a block with a payload and a reader");
            costs.push(cost(&block));
            store.insert(block).expect("the store has room");
            keys.push((name, key));
        }
        assert_eq!(store.stats().blocks, keys.len());
        Self { store, keys, costs, a, b }
    }

    /// The blocks that are still in the store, by name.
    fn present(&mut self) -> Vec<&'static str> {
        self.keys
            .iter()
            .filter(|(_, key)| self.store.contains(key))
            .map(|(name, _)| *name)
            .collect()
    }

    fn bytes(&self) -> usize {
        self.costs.iter().sum()
    }
}

#[test]
fn invalidation_drops_what_is_stale_and_keeps_what_is_current() {
    let mut fixture = Fixture::new();
    let (a, b) = (fixture.a, fixture.b);
    let g1 = geometry(0, 0, 64, 48);
    let g2 = geometry(16, 12, 32, 24);

    // The scene moved on to generation 6: every block of generation 5 goes,
    // whatever its Trigger, version, format, quality or region.
    assert_eq!(fixture.store.invalidate(Invalidation::Scene { scene: 6 }), 7);
    assert_eq!(fixture.present(), vec!["a v3 raw g1 s6", "b v4 raw g1 s6"]);
    assert_eq!(
        fixture.store.stats().bytes,
        fixture.costs[6] + fixture.costs[8],
        "the bytes of the dropped blocks were given back"
    );

    // The configuration of Trigger `a` is now at version 4: its block of
    // version 3 goes, the block of Trigger `b` stays.
    assert_eq!(fixture.store.invalidate(Invalidation::Version { trigger: a, version: 4 }), 1);
    assert_eq!(fixture.present(), vec!["b v4 raw g1 s6"]);

    // The same version, the same scene: nothing is stale.
    assert_eq!(fixture.store.invalidate(Invalidation::Version { trigger: a, version: 4 }), 0);

    // Trigger `a` now captures region g1: it has no block left, and the
    // block of Trigger `b` is not its business.
    assert_eq!(
        fixture.store.invalidate(Invalidation::Roi {
            trigger: a,
            feed_id: Arc::from("main"),
            geometry: g1
        }),
        0
    );
    assert_eq!(fixture.present(), vec!["b v4 raw g1 s6"]);

    // Trigger `a` now asks for `grid` at quality 80: still nothing of its.
    assert_eq!(
        fixture.store.invalidate(Invalidation::Format {
            trigger: a,
            feed_id: Arc::from("main"),
            formats: vec![Format::Grid],
            quality: 80
        }),
        0
    );

    // The block of Trigger `b` is of region g1, not of g2.
    assert_eq!(
        fixture.store.invalidate(Invalidation::Roi {
            trigger: a,
            feed_id: Arc::from("main"),
            geometry: g2
        }),
        0
    );
    assert_eq!(
        fixture.store.invalidate(Invalidation::Roi {
            trigger: b,
            feed_id: Arc::from("main"),
            geometry: g2
        }),
        1
    );
    assert!(fixture.present().is_empty());

    // A new store: expiry by deadline, then everything.
    let mut fixture = Fixture::new();
    assert_eq!(fixture.store.invalidate(Invalidation::Expired { now_us: 1_000 }), 0);
    assert_eq!(fixture.present().len(), 9);
    assert_eq!(fixture.store.invalidate(Invalidation::Expired { now_us: 1_001 }), 7);
    assert_eq!(
        fixture.present(),
        vec!["a v4 raw g1 s5", "a v3 raw g1 s5 late"],
        "a block whose deadline is `now` is not expired yet"
    );
    assert_eq!(fixture.store.stats().bytes, fixture.costs[1] + fixture.costs[7]);
    assert_eq!(fixture.store.invalidate(Invalidation::Expired { now_us: 5_001 }), 2);
    assert!(fixture.present().is_empty());

    let mut fixture = Fixture::new();
    let total = fixture.bytes();
    assert_eq!(fixture.store.stats().bytes, total);
    assert_eq!(fixture.store.invalidate(Invalidation::All), 9);
    let stats = fixture.store.stats();
    assert_eq!(stats.blocks, 0);
    assert_eq!(stats.bytes, 0);
    assert_eq!(stats.payload_bytes, 0);
    assert_eq!(stats.evictions, 0, "an invalidation is not an eviction");
    assert_eq!(stats.invalidated, 9);
}

#[test]
fn a_version_change_leaves_the_blocks_of_other_triggers_alone() {
    let a = handle(0);
    let b = handle(1);
    let a_v3 = key(a);
    let a_v4 = ReadyKey { version: 4, ..key(a) };
    let b_v3 = key(b);
    let mut store = ReadyStore::new(1 << 20);
    store.insert(block(&a_v3, field("a v3"), &[a])).expect("the store has room");
    store.insert(block(&a_v4, field("a v4"), &[a])).expect("the store has room");
    store.insert(block(&b_v3, field("b v3"), &[b])).expect("the store has room");

    // Trigger `a` is now at version 4. Its block of version 3 goes; its
    // block of version 4 stays, and so does every block of Trigger `b`,
    // whatever version it is.
    assert_eq!(store.invalidate(Invalidation::Version { trigger: a, version: 4 }), 1);
    assert!(store.get(&a_v3, a).is_none());
    assert!(store.get(&a_v4, a).is_some());
    assert!(store.get(&b_v3, b).is_some());
    let stats = store.stats();
    assert_eq!(stats.blocks, 2);
    assert_eq!(stats.invalidated, 1);
}

#[test]
fn a_geometry_or_format_change_reaches_one_feed_only() {
    let trigger = handle(0);
    let other = handle(1);
    let g1 = geometry(0, 0, 64, 48);
    let g2 = geometry(16, 12, 32, 24);
    let main_g2 = ReadyKey { geometry: g2, ..key(trigger) };
    let side_g2 = ReadyKey {
        feed_id: Arc::from("side"),
        geometry: g2,
        ..key(trigger)
    };
    let other_main_g2 = ReadyKey {
        trigger: other,
        geometry: g2,
        ..key(other)
    };
    let mut store = ReadyStore::new(1 << 20);
    for (key, name) in [(&main_g2, "main"), (&side_g2, "side"), (&other_main_g2, "other main")] {
        store.insert(block(key, field(name), &[key.trigger])).expect("the store has room");
    }

    // The feed `main` of this Trigger now captures g1: its block of g2
    // goes. The feed `side` of the same Trigger and the feed `main` of
    // another Trigger keep theirs.
    assert_eq!(
        store.invalidate(Invalidation::Roi {
            trigger,
            feed_id: Arc::from("main"),
            geometry: g1
        }),
        1
    );
    assert!(store.get(&main_g2, trigger).is_none());
    assert!(store.get(&side_g2, trigger).is_some());
    assert!(store.get(&other_main_g2, other).is_some());

    // The feed `side` now asks for `grid`: its `raw` block goes, and
    // nothing else does.
    assert_eq!(
        store.invalidate(Invalidation::Format {
            trigger,
            feed_id: Arc::from("side"),
            formats: vec![Format::Grid],
            quality: 80
        }),
        1
    );
    assert!(store.get(&side_g2, trigger).is_none());
    assert!(store.get(&other_main_g2, other).is_some());

    // The same feed id under another Trigger is another feed.
    assert_eq!(
        store.invalidate(Invalidation::Format {
            trigger,
            feed_id: Arc::from("main"),
            formats: vec![Format::Grid],
            quality: 80
        }),
        0
    );
    assert!(store.get(&other_main_g2, other).is_some());
    assert_eq!(store.stats().blocks, 1);
    assert_eq!(store.stats().invalidated, 2);
}

// ------------------------------------------------------- the two pools

#[test]
fn planned_and_latest_blocks_live_in_separate_pools() {
    let owner = handle(0);
    let other = handle(1);
    let key = key(owner);
    let mut store = ReadyStore::new(1 << 20);
    let planned = block(&key, field("planned"), &[owner, other]);
    let planned_cost = cost(&planned);
    let latest = ReadyBlock::new(
        key.clone(),
        FrameKind::Latest,
        field("latest"),
        [owner, other],
        1_000,
        2_000,
        ENCODER_VERSION,
    )
    .expect("a block with a payload and a reader");
    let latest_cost = cost(&latest);
    store.insert(planned).expect("the shared pool has room");
    store.insert(latest).expect("the private pool has room");

    assert!(store.contains(&key));
    assert!(store.contains_latest(&key));
    assert_eq!(store.get(&key, owner).expect("the planned block").payload().field(), Some("planned"));
    assert_eq!(
        store.get_latest(&key, owner).expect("the latest block").payload().field(),
        Some("latest")
    );

    // The planned block is shared with a reader on its list. The latest
    // block is not, whoever its list names: it belongs to its Trigger.
    assert!(store.get(&key, other).is_some());
    assert!(store.get_latest(&key, other).is_none());
    let stats = store.stats();
    assert_eq!((stats.planned_blocks, stats.latest_blocks, stats.blocks), (1, 1, 2));
    assert_eq!(stats.denied, 1);
    assert_eq!(stats.misses, 1);

    // A latest block does not answer the question of the shared pool.
    let newest = ReadyKey { frame_generation: 42, ..key.clone() };
    let alone = ReadyBlock::new(
        newest.clone(),
        FrameKind::Latest,
        field("newest"),
        [owner],
        3_000,
        4_000,
        ENCODER_VERSION,
    )
    .expect("a block with a payload and a reader");
    let alone_cost = cost(&alone);
    store.insert(alone).expect("the private pool has room");
    assert!(!store.contains(&newest));
    assert!(store.get(&newest, owner).is_none());
    assert!(store.contains_latest(&newest));
    assert_eq!(store.get_latest(&newest, owner).expect("the newest frame").payload().field(), Some("newest"));

    let stats = store.stats();
    assert_eq!((stats.planned_blocks, stats.latest_blocks), (1, 2));
    assert_eq!(stats.bytes, planned_cost + latest_cost + alone_cost);
}

#[test]
fn both_pools_are_bounded_and_evicted_by_the_same_order() {
    let trigger = handle(0);
    let planned_key = key(trigger);
    let latest_key = ReadyKey { frame_generation: 42, ..key(trigger) };
    let planned = block(&planned_key, field("0123456789"), &[trigger]);
    let latest = ReadyBlock::new(
        latest_key.clone(),
        FrameKind::Latest,
        field("0123456789"),
        [trigger],
        1_000,
        2_000,
        ENCODER_VERSION,
    )
    .expect("a block with a payload and a reader");
    let each = cost(&planned);
    let mut store = ReadyStore::new(2 * each);
    store.insert(planned).expect("room for two");
    store.insert(latest).expect("room for two");

    // The latest block is read, so the planned one is the one read longest
    // ago: the next block evicts it from the shared pool.
    assert!(store.get_latest(&latest_key, trigger).is_some());
    let third = ReadyKey { frame_generation: 43, ..key(trigger) };
    store
        .insert(block(&third, field("0123456789"), &[trigger]))
        .expect("one block is evicted");
    let stats = store.stats();
    assert_eq!(stats.planned_blocks, 1);
    assert_eq!(stats.latest_blocks, 1);
    assert_eq!(stats.evictions, 1);
    assert_eq!(stats.bytes, 2 * each);
    assert!(store.get(&planned_key, trigger).is_none());
    assert!(store.get_latest(&latest_key, trigger).is_some());
    assert!(store.get(&third, trigger).is_some());

    // One invalidation reaches both pools.
    assert_eq!(store.invalidate(Invalidation::All), 2);
    assert_eq!(store.stats().blocks, 0);
    assert_eq!(store.stats().bytes, 0);
}

// ------------------------------------------------------------- validation

#[test]
fn a_block_needs_a_payload_and_a_reader() {
    let trigger = handle(0);
    let key = key(trigger);
    let empty_field = ReadyBlock::new(key.clone(), FrameKind::Planned, field(""), [trigger], 1, 2, 1);
    assert_eq!(empty_field.err(), Some(BlockError::EmptyPayload));
    let empty_jpeg = ReadyBlock::new(key.clone(), FrameKind::Planned, jpeg(&[]), [trigger], 1, 2, 1);
    assert_eq!(empty_jpeg.err(), Some(BlockError::EmptyPayload));
    let no_reader = ReadyBlock::new(key, FrameKind::Planned, field("x"), [], 1, 2, 1);
    assert_eq!(no_reader.err(), Some(BlockError::NoReaders));
    assert_eq!(BlockError::NoReaders.to_string(), "a ready block needs at least one reader");
}

#[test]
fn regions_and_ratios_are_validated() {
    assert!(Region::new(0, 0, 0, 4).is_none());
    assert!(Region::new(0, 0, 4, 0).is_none());
    assert!(Region::new(i32::MAX, 0, 2, 4).is_none());
    assert_eq!(region(-4, 8, 64, 48).to_roi(), Roi::new(-4, 8, 64, 48));
    assert_eq!(Region::from(Roi::new(-4, 8, 64, 48).expect("a region")), region(-4, 8, 64, 48));

    assert!(Dpr::new(0.0).is_none());
    assert!(Dpr::new(-1.0).is_none());
    assert!(Dpr::new(f64::NAN).is_none());
    assert!(Dpr::new(f64::INFINITY).is_none());
    assert_eq!(Dpr::new(1.5).expect("dpr 1.5").get(), 1.5);

    let base = geometry(0, 0, 64, 48);
    assert_eq!(base.region(), region(0, 0, 64, 48));
    assert_eq!(base.origin_dev(), (0, 0));
    assert_eq!(base.scale(), Scale::Device);
    assert_eq!(base.dpr(), Dpr::new(1.0).expect("dpr 1"));
    assert_eq!(base.size(), (64, 48));
}

#[test]
fn a_fresh_store_is_empty() {
    let store = ReadyStore::new(1_024);
    let stats = store.stats();
    assert_eq!(stats.blocks, 0);
    assert_eq!(stats.bytes, 0);
    assert_eq!(stats.payload_bytes, 0);
    assert_eq!(stats.capacity_bytes, 1_024);
    assert_eq!(stats.hits + stats.misses, 0);
}

#[test]
fn ready_keys_separate_glyph_interaction_overlays_of_the_same_frames() {
    let owner = handle(0);
    let click = InteractionEvent {
        kind: InteractionKind::Click,
        at_us: 900,
        x: 40,
        y: 20,
        text: None,
        until_us: None,
    };
    let key_event = InteractionEvent {
        kind: InteractionKind::Key,
        at_us: 910,
        x: 40,
        y: 20,
        text: Some("Enter".to_owned()),
        until_us: None,
    };
    let none = interaction_generation(&[]);
    assert_eq!(none, 0, "an empty visible interaction set uses the documented 0 sentinel");
    let clicked = interaction_generation(&[click.clone()]);
    let clicked_and_key = interaction_generation(&[click.clone(), key_event.clone()]);
    assert_ne!(none, clicked);
    assert_ne!(clicked, clicked_and_key, "a text event changes the glyph overlay");
    let moved = InteractionEvent { x: 41, ..click.clone() };
    assert_ne!(clicked, interaction_generation(&[moved]), "a coordinate changes the glyph overlay");
    let later = InteractionEvent { at_us: 901, ..click.clone() };
    assert_ne!(clicked, interaction_generation(&[later]), "a time changes the glyph overlay");

    let mut overlay_key = key(owner);
    overlay_key.format = Format::Glyph;
    overlay_key.interaction = clicked;
    let mut other_key = overlay_key.clone();
    other_key.interaction = clicked_and_key;
    let overlay = ReadyBlock::new(
        overlay_key.clone(),
        FrameKind::Planned,
        field("overlay-one"),
        [owner],
        1_000,
        2_000,
        ENCODER_VERSION,
    )
    .expect("one overlay block");
    let other = ReadyBlock::new(
        other_key.clone(),
        FrameKind::Planned,
        field("overlay-two"),
        [owner],
        1_000,
        2_000,
        ENCODER_VERSION,
    )
    .expect("another overlay of the same frames");
    let mut store = ReadyStore::new(1_000_000);
    store.insert(overlay).expect("room for the first overlay");
    store.insert(other).expect("room for the second overlay");
    assert_eq!(store.get(&overlay_key, owner).expect("first hit").payload().field(), Some("overlay-one"));
    assert_eq!(store.get(&other_key, owner).expect("second hit").payload().field(), Some("overlay-two"));
    let mut eventless_key = overlay_key.clone();
    eventless_key.interaction = none;
    assert!(store.get(&eventless_key, owner).is_none(), "an eventless glyph never reuses an event-baked URL");
}
