use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    sync::Arc,
};

use super::{BlockError, FrameKind, Geometry, Payload, ReadyKey};
use crate::{Handle, media::timeline::Format};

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
        self.payload.len()
            + size_of::<Self>()
            + self.key.feed_id.len()
            + self.readers.len() * size_of::<Handle>()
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
                write!(
                    f,
                    "the block needs {needed} bytes, the store holds {capacity}"
                )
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
        if matches!(reason, Invalidation::All) {
            let dropped = self.planned.len() + self.latest.len();
            self.planned.clear();
            self.latest.clear();
            self.order.clear();
            self.bytes = 0;
            self.payload_bytes = 0;
            self.invalidated += dropped as u64;
            return dropped;
        }
        let mut dropped = 0usize;
        let Self {
            planned,
            latest,
            order,
            bytes,
            payload_bytes,
            ..
        } = self;
        for pool in [planned, latest] {
            if pool.is_empty() {
                continue;
            }
            pool.retain(|_, slot| {
                if Self::is_stale(slot, &reason) {
                    order.remove(&slot.tick);
                    *bytes -= slot.block.footprint() + Self::ENTRY_OVERHEAD;
                    *payload_bytes -= slot.block.payload_len();
                    dropped += 1;
                    false
                } else {
                    true
                }
            });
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
            Invalidation::Version { trigger, version } => {
                key.trigger == *trigger && key.version != *version
            }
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

    fn lookup(
        &mut self,
        kind: FrameKind,
        key: &ReadyKey,
        reader: Handle,
    ) -> Option<Arc<ReadyBlock>> {
        let Self {
            planned,
            latest,
            order,
            tick,
            hits,
            misses,
            denied,
            ..
        } = self;
        let pool = match kind {
            FrameKind::Planned => planned,
            FrameKind::Latest => latest,
        };
        let Some(slot) = pool.get_mut(key) else {
            *misses += 1;
            return None;
        };
        // A latest block never leaves its own Trigger, whoever its readers are.
        let readable = slot.block.is_readable_by(reader)
            && (kind == FrameKind::Planned || reader == key.trigger);
        if !readable {
            *denied += 1;
            *misses += 1;
            return None;
        }
        let previous = slot.tick;
        *tick += 1;
        let next_tick = *tick;
        slot.tick = next_tick;
        let block = Arc::clone(&slot.block);
        let reused_key = order
            .remove(&previous)
            .map_or_else(|| key.clone(), |(_, old_key)| old_key);
        order.insert(next_tick, (kind, reused_key));
        *hits += 1;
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
        let (kind, key) = self
            .order
            .remove(&tick)
            .expect("the oldest entry was just read");
        if let Some(slot) = self.pool_mut(kind).remove(&key) {
            self.forget(&slot.block);
            self.evictions += 1;
        }
        true
    }

    fn forget(&mut self, block: &ReadyBlock) {
        self.bytes -= block.footprint() + Self::ENTRY_OVERHEAD;
        self.payload_bytes -= block.payload_len();
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Dpr, Geometry, Region};
    use super::*;
    use crate::media::timeline::Scale;

    fn mk_key(trigger: Handle, seq: u64) -> ReadyKey {
        ReadyKey {
            trigger,
            version: 1,
            scene: seq,
            feed_id: Arc::from("main"),
            geometry: Geometry::new(
                Region::new(0, 0, 10, 10).unwrap(),
                (0, 0),
                Scale::Device,
                Dpr::new(1.0).unwrap(),
                (10, 10),
            ),
            format: Format::Raw,
            quality: 80,
            frame_generation: seq,
            interaction: 0,
        }
    }

    #[test]
    fn lookup_updates_lru_and_invalidate_handles_partial_and_all() {
        let h = Handle {
            kernel: 1,
            slot: 0,
            generation: 1,
        };
        let k1 = mk_key(h, 1);
        let k2 = mk_key(h, 2);
        let b1 = ReadyBlock::new(
            k1.clone(),
            FrameKind::Planned,
            Payload::Jpeg(Arc::from(&b"abcd"[..])),
            [h],
            10,
            100,
            1,
        )
        .unwrap();
        let b2 = ReadyBlock::new(
            k2.clone(),
            FrameKind::Latest,
            Payload::Jpeg(Arc::from(&b"efgh"[..])),
            [h],
            20,
            200,
            1,
        )
        .unwrap();
        let mut store = ReadyStore::new(1024 * 1024);
        store.insert(b1).unwrap();
        store.insert(b2).unwrap();
        assert!(store.get(&k1, h).is_some());
        assert_eq!(store.order.values().next().map(|(_, k)| k.scene), Some(2));
        assert_eq!(store.invalidate(Invalidation::Expired { now_us: 150 }), 1);
        assert_eq!(store.stats().blocks, 1);
        assert_eq!(store.invalidate(Invalidation::All), 1);
        assert_eq!(store.stats().blocks, 0);
        assert_eq!(store.stats().bytes, 0);
    }
}
