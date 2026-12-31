use crate::{
    Handle, Ring,
    history::{self, ContentClass, Principal, Writer},
    host::intent::EditOp as HostEditOp,
    prompt::CachePoint,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
};

/// One context edit operation, as the host parser seals it: counts are
/// positive original units of the source node and share one zero-based
/// cursor; the tail after the last operation is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditOp {
    /// Keep `n` units unchanged (an unspecified tail is retained).
    Keep(u64),
    /// Delete `n` units.
    Delete(u64),
    /// Replace `n` units with one user message carrying this text.
    Edit(u64, String),
}

impl EditOp {
    pub(super) fn to_history(&self) -> Result<history::Op, super::Error> {
        let count = |n: u64| {
            usize::try_from(n)
                .map_err(|_| super::Error::Rejected("edit count does not fit this platform".into()))
        };
        Ok(match self {
            Self::Keep(n) => history::Op::Keep(count(*n)?),
            Self::Delete(n) => history::Op::Delete(count(*n)?),
            Self::Edit(n, text) => history::Op::Edit(count(*n)?, text.clone()),
        })
    }
}

impl From<&HostEditOp> for EditOp {
    fn from(op: &HostEditOp) -> Self {
        match op {
            HostEditOp::Keep(n) => Self::Keep(*n),
            HostEditOp::Delete(n) => Self::Delete(*n),
            HostEditOp::Edit(n, text) => Self::Edit(*n, text.clone()),
        }
    }
}

impl From<HostEditOp> for EditOp {
    fn from(op: HostEditOp) -> Self {
        Self::from(&op)
    }
}

/// The round on whose behalf an archive operation runs.
///
/// `trigger: None` is the trusted host root (`Principal::host()`, not subject
/// to grants). `trigger: Some(handle)` derives the principal from the handle
/// (`harness::id`), its Ring and its configured clearance.
///
/// `node` is the checkpoint the round's context is anchored at. `None` asks
/// the host for the checkpoint currently mapped to `trigger` (see
/// [`super::ArchiveHost::head`]). `into` optionally files a cross-branch edit into
/// the branch of that node; it needs a `write` grant on that branch for a
/// non-host caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundRef {
    pub trigger: Option<Handle>,
    pub ring: Ring,
    pub node: Option<i64>,
    pub into: Option<i64>,
}

impl RoundRef {
    /// An unrestricted host-root operation on an explicit node.
    pub fn host(node: i64) -> Self {
        Self {
            trigger: None,
            ring: Ring::System,
            node: Some(node),
            into: None,
        }
    }

    /// A Trigger round on an explicit node.
    pub fn trigger(handle: Handle, ring: Ring, node: i64) -> Self {
        Self {
            trigger: Some(handle),
            ring,
            node: Some(node),
            into: None,
        }
    }

    /// A Trigger round on whatever checkpoint is mapped to `handle`.
    pub fn mapped(handle: Handle, ring: Ring) -> Self {
        Self {
            trigger: Some(handle),
            ring,
            node: None,
            into: None,
        }
    }

    /// File the result into the branch of `target` instead of the source
    /// branch.
    pub fn into_branch(mut self, target: i64) -> Self {
        self.into = Some(target);
        self
    }

    /// The trusted host root on the mapped host checkpoint.
    pub fn host_mapped() -> Self {
        Self {
            trigger: None,
            ring: Ring::System,
            node: None,
            into: None,
        }
    }
}

/// What a successful [`super::ArchiveHost::edit`] produced.
///
/// `node` is the new immutable edit node, `branch` the branch root it is
/// filed into (the `edited_into` of the new node), `previous_branch` the
/// branch root the source belonged to. `prefix` is the complete prefix the
/// next round should run from (`load(node)`); it carries the archive stamp of
/// `node`, so later commits saved from it attach under this node.
#[derive(Debug, Clone)]
pub struct EditOutcome {
    /// Id of the newly published edit node.
    pub node: i64,
    /// Branch root the new node belongs to.
    pub branch: i64,
    /// Branch root the source node belonged to before the edit.
    pub previous_branch: i64,
    /// Source node the edit was derived from.
    pub source: i64,
    /// Actor id recorded on the node and the edit index (`host` for the root).
    pub actor: String,
    /// Complete self-contained prefix for the next round.
    pub prefix: Arc<CachePoint>,
    /// Number of items in `prefix` (the length of the next-round prefix).
    pub prefix_items: usize,
    /// Number of items in the source node.
    pub source_items: usize,
}

impl EditOutcome {
    /// Whether the edit moved the result into a different branch.
    pub fn rebranched(&self) -> bool {
        self.branch != self.previous_branch
    }
}

/// One observable archive fact. Only successful edits emit an event; a
/// refused edit changes neither the archive nor the event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveEvent {
    Edited {
        trigger: Option<Handle>,
        node: i64,
        branch: i64,
        source: i64,
        actor: String,
        prefix_items: usize,
    },
}

/// Capacity of the archive event log kept for a caller that does not drain it.
/// Edit events are small, but a long-running Trigger may edit its history every
/// round; an undrained log must not grow without bound. Older events are
/// evicted from the front and counted in [`super::ArchiveHost::dropped_events`] so a
/// loss is observable rather than silent.
pub const EVENT_LOG_CAPACITY: usize = 256;

/// Bounded archive event log. `dropped` is cumulative and survives a drain
/// (draining only empties `entries`).
#[derive(Default)]
pub(super) struct EventLog {
    entries: VecDeque<ArchiveEvent>,
    pub(super) dropped: u64,
}

impl EventLog {
    pub(super) fn push(&mut self, event: ArchiveEvent) {
        while self.entries.len() >= EVENT_LOG_CAPACITY {
            self.entries.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.entries.push_back(event);
    }
    pub(super) fn take(&mut self) -> Vec<ArchiveEvent> {
        self.entries.drain(..).collect()
    }
}

/// One SQL read this host answered (or refused), with the write watermark it
/// was required to observe and the version that was actually visible when the
/// result was decided. Recorded for `ArchiveHost::query` (a configured
/// `sql:` context block) and `ArchiveHost::sql_query` (the model's `sql`
/// tool).
///
/// * `required` — v: the writer's `queued` ticket count when the query
///   started (every point enqueued through this host's writer up to then).
/// * `visible_tickets` — the writer's `done` ticket count when the result
///   was decided; `visible_version` is the highest node id of those commits.
/// * `pending` / `covered` — the `SqlSource` bookkeeping: commits enqueued
///   through it and commits a completed barrier recorded as visible.
///   A deferred context read reports its own prefix, excluding later writes.
///
/// A record whose `state` is `Rows` or `Empty` always satisfies
/// `visible_tickets >= required` and `covered >= pending`. A result decided
/// before that watermark is `NotYetVisible` (never a successful answer with
/// older value); waiting with a budget either reaches the watermark or ends as
/// that explicit failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryWatermark {
    /// `"context"` for a `sql:` input block, `"tool"` for `sql_query`.
    pub kind: &'static str,
    /// `Rows`, `Empty`, `NotYetVisible`, `NotAuthorized`, `NotWired`,
    /// `QueryFailed`, `Rejected`, or `NoArchive`.
    pub state: String,
    pub required: u64,
    pub visible_tickets: u64,
    pub covered: u64,
    pub pending: u64,
    pub visible_version: i64,
    /// How long a budgeted `query` waited for visibility, microseconds.
    pub waited_us: u64,
}

/// Visibility requirement of an already started input query. Ticket numbers
/// are local to one writer, even when a restart reopens the same database.
#[derive(Debug)]
pub(crate) struct ContextRead {
    pub(super) writer: std::sync::Weak<Writer>,
    pub(super) required: u64,
    pub(super) pending: u64,
}

impl QueryWatermark {
    /// Whether the record reports a successful read: only then must the
    /// required watermark have been visible.
    pub fn succeeded(&self) -> bool {
        matches!(self.state.as_str(), "Rows" | "Empty")
    }
    /// Whether the required watermark v was visible when the answer was
    /// decided (`done >= required` and `covered >= pending`).
    pub fn reached(&self) -> bool {
        self.visible_tickets >= self.required && self.covered >= self.pending
    }
}

pub(super) const QUERY_WATERMARKS: usize = 256;

/// Identity table shared with the `SqlSource` closure. A Trigger is resolved
/// from its handle: the kernel handle is its identity, its Ring is an audit
/// label and its clearance defaults to zero. The host may override either.
#[derive(Default)]
pub(super) struct Identities {
    pub(super) principals: Mutex<HashMap<Handle, Principal>>,
    pub(super) clearances: Mutex<HashMap<Handle, u8>>,
    pub(super) classes: Mutex<HashMap<Handle, ContentClass>>,
}

impl Identities {
    pub(super) fn resolve(&self, handle: Handle, ring: Ring) -> Option<Principal> {
        if let Some(principal) = self
            .principals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle)
        {
            return Some(principal.clone());
        }
        let clearance = self
            .clearances
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle)
            .copied()
            .unwrap_or(0);
        let allowed_classes = self
            .classes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle)
            .copied()
            .unwrap_or_default();
        Principal::new(crate::harness::id(handle), ring, clearance)
            .map(|principal| principal.with_allowed_classes(allowed_classes))
    }
}

/// The checkpoint a Trigger (or the host root) currently edits against.
#[derive(Clone)]
pub(super) enum Head {
    /// A node known to be in the archive.
    Node(i64),
    /// A committed point handed to the asynchronous writer; its node id
    /// becomes known only once the batch commits.
    Pending(Arc<CachePoint>),
}
