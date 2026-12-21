//! Archive expiry planning. Pure: it decides what may be evicted, it evicts
//! nothing and it reads no clock.

use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet, hash_map::Entry},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExpiryPolicy {
    /// Evict nodes older than this many microseconds. `None` disables the age limit.
    pub max_age_us: Option<u64>,
    /// Keep retained bytes at or below this. `None` disables the byte limit.
    pub max_bytes: Option<u64>,
    /// Pinned nodes, and the ancestors they need to stay loadable, are never evicted.
    pub keep_pinned: bool,
}

impl Default for ExpiryPolicy {
    fn default() -> Self {
        Self {
            max_age_us: None,
            max_bytes: None,
            keep_pinned: true,
        }
    }
}

/// What the host knows about one archive node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeMeta {
    pub id: u64,
    /// Parent checkpoint. A parent that is not in the slice makes the node a root.
    pub parent: Option<u64>,
    /// Creation time on the host's monotonic microsecond clock.
    pub created_us: u64,
    /// Bytes the node occupies.
    pub bytes: u64,
    pub pinned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvictReason {
    /// The node was older than the age limit.
    Age { age_us: u64 },
    /// The archive was this many bytes over the byte limit when the node was cut.
    Bytes { over_bytes: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Eviction {
    pub id: u64,
    pub bytes: u64,
    pub reason: EvictReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpiryPlan {
    /// Nodes to evict, in eviction order.
    pub evict: Vec<Eviction>,
    pub retained_bytes: u64,
    pub retained_nodes: usize,
    /// Bytes still above `max_bytes` after eviction, zero when the target was met
    /// or no byte limit applies.
    pub over_bytes: u64,
    /// Pinned nodes that stay. With `keep_pinned` this is every pinned node.
    pub pinned_retained: Vec<u64>,
    /// Nodes whose parent chain never reaches a root: they sit in a parent
    /// cycle, or below one, or are their own parent. They are never evicted.
    pub malformed: Vec<u64>,
}

struct Graph<'a> {
    nodes: Vec<&'a NodeMeta>,
    index: HashMap<u64, usize>,
    parent: Vec<Option<usize>>,
    protected: Vec<bool>,
    evicted: Vec<bool>,
    live_children: Vec<usize>,
    aside: Vec<bool>,
}

impl Graph<'_> {
    /// Oldest first among the nodes that may still be evicted.
    fn candidates(&self) -> BinaryHeap<Reverse<(u64, u64)>> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.protected[*i] && !self.evicted[*i])
            .map(|(_, node)| Reverse((node.created_us, node.id)))
            .collect()
    }

    /// Evict the oldest nodes a predicate accepts, subject to the archive
    /// rule that a node may only go once every descendant has gone. A node
    /// that still has a descendant is set aside and reconsidered when the last
    /// one is evicted, so the order stays oldest first.
    fn evict_oldest(
        &mut self,
        mut heap: BinaryHeap<Reverse<(u64, u64)>>,
        total: &mut u64,
        mut want: impl FnMut(&NodeMeta, u64) -> Option<EvictReason>,
        out: &mut Vec<Eviction>,
    ) {
        while let Some(Reverse((_, id))) = heap.pop() {
            let Some(&i) = self.index.get(&id) else {
                continue;
            };
            if self.evicted[i] || self.protected[i] {
                continue;
            }
            if self.live_children[i] > 0 {
                self.aside[i] = true;
                continue;
            }
            let Some(reason) = want(self.nodes[i], *total) else {
                continue;
            };
            self.evicted[i] = true;
            *total = total.saturating_sub(self.nodes[i].bytes);
            out.push(Eviction {
                id,
                bytes: self.nodes[i].bytes,
                reason,
            });
            if let Some(parent) = self.parent[i] {
                self.live_children[parent] -= 1;
                if self.live_children[parent] == 0
                    && self.aside[parent]
                    && !self.evicted[parent]
                    && !self.protected[parent]
                {
                    self.aside[parent] = false;
                    heap.push(Reverse((self.nodes[parent].created_us, self.nodes[parent].id)));
                }
            }
        }
    }
}

/// Decide which archive nodes may be evicted.
///
/// Age runs first: a node goes when `now - created` is strictly greater than
/// `max_age_us`. The byte limit runs second: while the retained bytes are
/// strictly greater than `max_bytes`, the oldest evictable node goes. A node
/// is evictable only when every descendant of it is evicted too, because a
/// checkpoint is loaded by walking its parent chain. With `keep_pinned`, a
/// pinned node and all of its ancestors are never evicted. A node in a parent
/// cycle, below one, or its own parent can never be evicted either; the plan
/// lists such nodes under `malformed`.
///
/// `now_us` comes from the host; nothing here reads a clock.
pub fn plan_expiry(nodes: &[NodeMeta], policy: &ExpiryPolicy, now_us: u64) -> ExpiryPlan {
    // A duplicate id makes the slice ambiguous; the first entry wins.
    let mut index: HashMap<u64, usize> = HashMap::new();
    let mut unique: Vec<&NodeMeta> = Vec::with_capacity(nodes.len());
    for node in nodes {
        if let Entry::Vacant(slot) = index.entry(node.id) {
            slot.insert(unique.len());
            unique.push(node);
        }
    }
    let count = unique.len();
    let mut parent = vec![None; count];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (i, node) in unique.iter().enumerate() {
        if let Some(&p) = node.parent.and_then(|id| index.get(&id)) {
            parent[i] = Some(p);
            children[p].push(i);
        }
    }

    // A node is rooted when its parent chain ends at a node without a parent.
    // Everything else is in a cycle, below one, or its own parent.
    let mut rooted = vec![false; count];
    let mut queue: Vec<usize> = (0..count).filter(|&i| parent[i].is_none()).collect();
    for &i in &queue {
        rooted[i] = true;
    }
    let mut head = 0;
    while head < queue.len() {
        let i = queue[head];
        head += 1;
        for &child in &children[i] {
            if !rooted[child] {
                rooted[child] = true;
                queue.push(child);
            }
        }
    }

    let mut protected: Vec<bool> = rooted.iter().map(|ok| !ok).collect();
    if policy.keep_pinned {
        for (i, node) in unique.iter().enumerate() {
            if !node.pinned {
                continue;
            }
            let mut seen = HashSet::new();
            let mut cursor = Some(i);
            while let Some(current) = cursor {
                if !seen.insert(current) {
                    break;
                }
                protected[current] = true;
                cursor = parent[current];
            }
        }
    }

    let mut graph = Graph {
        nodes: unique.clone(),
        index,
        parent,
        protected,
        evicted: vec![false; count],
        live_children: children.iter().map(Vec::len).collect(),
        aside: vec![false; count],
    };
    let mut total = unique
        .iter()
        .fold(0u64, |acc, node| acc.saturating_add(node.bytes));
    let mut evict = Vec::new();

    if let Some(max_age_us) = policy.max_age_us {
        let heap = graph.candidates();
        graph.evict_oldest(
            heap,
            &mut total,
            |node, _| {
                let age_us = now_us.saturating_sub(node.created_us);
                (age_us > max_age_us).then_some(EvictReason::Age { age_us })
            },
            &mut evict,
        );
    }
    if let Some(max_bytes) = policy.max_bytes {
        let heap = graph.candidates();
        graph.evict_oldest(
            heap,
            &mut total,
            |_, retained| {
                if retained > max_bytes {
                    Some(EvictReason::Bytes {
                        over_bytes: retained - max_bytes,
                    })
                } else {
                    None
                }
            },
            &mut evict,
        );
    }

    let mut pinned_retained: Vec<u64> = unique
        .iter()
        .enumerate()
        .filter(|(i, node)| node.pinned && !graph.evicted[*i])
        .map(|(_, node)| node.id)
        .collect();
    pinned_retained.sort_unstable();
    let mut malformed: Vec<u64> = unique
        .iter()
        .enumerate()
        .filter(|(i, _)| !rooted[*i])
        .map(|(_, node)| node.id)
        .collect();
    malformed.sort_unstable();
    ExpiryPlan {
        evict,
        retained_bytes: total,
        retained_nodes: graph.evicted.iter().filter(|gone| !**gone).count(),
        over_bytes: policy.max_bytes.map_or(0, |max| total.saturating_sub(max)),
        pinned_retained,
        malformed,
    }
}
