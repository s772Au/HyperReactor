//! A tool call is a signal with arguments and a one-shot return address.
use crate::{Handle, Kernel, Rights, Turn};
use crate::{
    frames::{Frame, FramePool},
    programs::Cancellation,
    roi::Roi,
    triggers::Target,
};
use serde_json::Value;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};

/// Where a frame reference got its authority. A reference pinned directly
/// from VIEW needs VIEW again at the call; a reference attenuated from a
/// received delegation carries the original lineage through the turn's
/// cancellation chain and must not require VIEW on the receiving program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceOrigin {
    Pinned,
    Delegated,
}

// Pool snapshots are BGRA. Program snapshots are immutable RGBA and
// must never be exposed through the BGRA row or mapping APIs.
enum FrameBody {
    Pool(Frame),
    #[cfg(windows)]
    Detached(Roi, Vec<Frame>),
    Program(std::sync::Arc<crate::media::frame::StoredFrame>),
}

impl FrameBody {
    fn bounds(&self) -> Roi {
        match self {
            Self::Pool(frame) => frame.bounds(),
            #[cfg(windows)]
            Self::Detached(region, _) => *region,
            Self::Program(frame) => frame.geometry,
        }
    }

    fn pool(&self) -> Option<&Frame> {
        match self {
            Self::Pool(frame) => Some(frame),
            #[cfg(windows)]
            Self::Detached(_, _) => None,
            Self::Program(_) => None,
        }
    }
}

impl std::fmt::Debug for FrameBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FrameBody").field(&self.bounds()).finish()
    }
}

/// Host-only, move-only argument. No integer or JSON representation grants access.
#[derive(Debug)]
pub struct ResourceRef {
    issuer: Handle,
    sequence: u64,
    frame: FrameBody,
    region: Option<Roi>,
    origin: ResourceOrigin,
}
impl ResourceRef {
    /// Attenuate once. A restricted reference never yields its parent frame.
    pub fn restrict(mut self, region: Roi) -> Option<Self> {
        if self.region.is_some() {
            return None;
        }
        self.frame.bounds().contains(region).then_some(())?;
        self.region = Some(region);
        Some(self)
    }
}
pub struct CallArgs(Value, Option<ResourceRef>);
impl From<Value> for CallArgs {
    fn from(value: Value) -> Self {
        Self(value, None)
    }
}
impl From<(Value, ResourceRef)> for CallArgs {
    fn from((value, resource): (Value, ResourceRef)) -> Self {
        Self(value, Some(resource))
    }
}

#[derive(Debug)]
pub(crate) struct Message {
    /// The sender the kernel authenticated. `None` when the host broadcast the
    /// signal: there is no Trigger behind it.
    from: Option<Handle>,
    args: Value,
    resource: Option<ResourceRef>,
    tiles: Vec<Frame>,
    tx: Option<SyncSender<Value>>,
}
impl Turn {
    #[cfg(windows)]
    pub(crate) fn pool_argument(&self) -> Option<(&[Frame], Roi)> {
        let resource = self.signal.as_ref()?.resource.as_ref()?;
        let parts = match &resource.frame {
            FrameBody::Pool(frame) => std::slice::from_ref(frame),
            FrameBody::Detached(_, parts) => parts.as_slice(),
            FrameBody::Program(_) => return None,
        };
        Some((parts, resource.region?))
    }

    #[cfg(windows)]
    pub(crate) fn detach_pool_argument(&mut self, frames: Vec<Frame>) {
        let resource = self.signal.as_mut().and_then(|m| m.resource.as_mut())
            .expect("checked frame argument");
        resource.frame = FrameBody::Detached(resource.region.expect("checked region"), frames);
    }

    pub(crate) fn has_frame_argument(&self) -> bool {
        self.signal
            .as_ref()
            .is_some_and(|message| message.resource.is_some())
    }

    pub fn arguments(&self) -> Option<&Value> {
        self.signal.as_ref().map(|m| &m.args)
    }
    pub fn sender(&self) -> Option<Handle> {
        self.signal.as_ref().and_then(|m| m.from)
    }
    /// Whether this round was started by a call and has a reply channel. A
    /// signal carries arguments and maybe a sender, but never a reply: a host
    /// that only answers calls tells the two apart with this.
    pub fn expects_reply(&self) -> bool {
        self.signal.as_ref().is_some_and(|m| m.tx.is_some())
    }
    /// The payload a signal or a call carried into this round, as the kernel
    /// received it. `None` for a round that carried none. The payload is
    /// opaque data: it never decides a permission.
    pub fn signal_payload(&self) -> Option<&Value> {
        self.signal.as_ref().map(|m| &m.args)
    }
    /// The payload for the host to re-validate against the current
    /// authorization before it is rendered into a model request: a queued
    /// signal may wait several steps before its turn is assembled, and a
    /// derived receipt must not outlive the read grant that justified it.
    pub fn signal_payload_mut(&mut self) -> Option<&mut Value> {
        self.signal.as_mut().map(|m| &mut m.args)
    }
}

/// The contract's limits on one JSON payload: at most 256 KiB serialized, at
/// most 64 KiB per string, at most 16 levels of nesting. The outermost
/// container is the first level, as in the grammar's own depth count.
pub(crate) fn payload_within_limits(value: &Value) -> bool {
    if serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
        > crate::contract::MAX_PATCH_BYTES
    {
        return false;
    }
    fn walk(value: &Value, level: usize) -> bool {
        match value {
            Value::String(text) => text.len() <= crate::contract::validate::MAX_TEXT,
            Value::Array(items) => {
                level <= crate::contract::tg::MAX_JSON_DEPTH
                    && items.iter().all(|item| walk(item, level + 1))
            }
            Value::Object(map) => {
                level <= crate::contract::tg::MAX_JSON_DEPTH
                    && map.values().all(|item| walk(item, level + 1))
            }
            _ => true,
        }
    }
    walk(value, 1)
}

/// Give a round the payload of a signal and the sender the kernel
/// authenticated. A signal has no reply channel.
pub(crate) fn attach_payload(turn: &mut Turn, from: Option<Handle>, payload: Value) {
    turn.signal = Some(Box::new(Message {
        from,
        args: payload,
        resource: None,
        tiles: Vec::new(),
        tx: None,
    }));
}
#[derive(Debug)]
pub struct Reply {
    caller: Handle,
    sequence: u64,
    cancelled: Option<crate::programs::Cancellation>,
    grant: Option<crate::programs::Cancellation>,
    rx: Receiver<Value>,
}
#[derive(Debug, PartialEq)]
pub enum Poll {
    Pending,
    Returned(Value),
    Cancelled,
}
impl Reply {
    pub fn poll(&self, k: &Kernel, caller: &Turn) -> Poll {
        if self.grant.as_ref().is_some_and(|g| g.cancelled())
            || caller.source != self.caller
            || caller.sequence != self.sequence
            || !k.can_execute(caller)
            || !k.permits(self.caller, Rights::SIGNAL)
            || self.cancelled.as_ref().is_some_and(|c| c.cancelled())
        {
            return Poll::Cancelled;
        }
        match self.rx.try_recv() {
            Ok(v) => Poll::Returned(v),
            Err(TryRecvError::Empty) => Poll::Pending,
            Err(TryRecvError::Disconnected) => Poll::Cancelled,
        }
    }
}
impl Kernel {
    /// Pin the exact snapshot now. Caller authority is rechecked at send time.
    pub fn frame_ref(&self, caller: &Turn, pool: &FramePool) -> Option<ResourceRef> {
        if !self.permits(caller.source, Rights::DELEGATE_FRAME | Rights::SIGNAL) {
            return None;
        }
        Some(ResourceRef {
            issuer: caller.source,
            sequence: caller.sequence,
            frame: FrameBody::Pool(self.view_latest(caller, pool)?),
            region: None,
            origin: ResourceOrigin::Pinned,
        })
    }

    /// Pin one authorized rectangle without first obtaining a whole-frame
    /// view. This also supports a caller with several independent feeds.
    pub fn frame_ref_roi(&self, caller: &Turn, pool: &FramePool, region: Roi) -> Option<ResourceRef> {
        if !self.can_execute(caller)
            || !self.permits(caller.source, Rights::VIEW | Rights::DELEGATE_FRAME | Rights::SIGNAL)
            || caller.config().is_some_and(|c| !crate::frames::covers(&c.capture.feeds, region))
        {
            return None;
        }
        let frame = pool.latest()?;
        frame.bounds().contains(region).then_some(())?;
        Some(ResourceRef {
            issuer: caller.source,
            sequence: caller.sequence,
            frame: FrameBody::Pool(frame),
            region: Some(region),
            origin: ResourceOrigin::Pinned,
        })
    }

    #[cfg(windows)]
    pub(crate) fn attach_managed_input(
        &mut self,
        turn: &mut Turn,
        store: &crate::host::program::FrameStore,
        scene: u64,
        now: u64,
    ) -> Option<()> {
        let frame = store.latest()?;
        if !self.can_execute(turn) || !self.permits(turn.source, Rights::VIEW)
            || turn.has_frame_argument() || frame.scene != scene
            || frame.geometry.dimensions() != (frame.width, frame.height)
        {
            return None;
        }
        let [feed] = turn.config()?.capture.feeds.as_slice() else { return None };
        let max_age = feed.window.latest.as_ref()?.max_age_ms.saturating_mul(1000);
        let b = feed.roi?;
        let region = Roi::new(b.x, b.y, b.w, b.h)?;
        if now.checked_sub(frame.captured_us)? > max_age || !frame.geometry.contains(region) {
            return None;
        }
        let frame = store.managed_pixels(frame, region)?;
        let root = self.slots[turn.source.slot].frame_authority.get_or_insert_default().clone();
        turn.cancellation = Some(Cancellation::linked(
            turn.cancellation.take().into_iter().chain([root]),
        ));
        let message = turn.signal.get_or_insert_with(|| Box::new(Message {
            from: None, args: Value::Null, resource: None, tiles: Vec::new(), tx: None,
        }));
        message.resource = Some(ResourceRef {
            issuer: turn.source,
            sequence: turn.sequence,
            frame: FrameBody::Program(frame),
            region: Some(region),
            origin: ResourceOrigin::Pinned,
        });
        Some(())
    }

    /// The program runner verifies that this immutable snapshot was
    /// returned by the current invocation's authorized read. call() checks
    /// live rights, route, generation and delegation ancestry as usual.
    pub(crate) fn program_frame_ref(
        &self,
        caller: &Turn,
        frame: std::sync::Arc<crate::media::frame::StoredFrame>,
    ) -> Option<ResourceRef> {
        if !self.can_execute(caller)
            || !self.permits(caller.source, Rights::VIEW | Rights::DELEGATE_FRAME | Rights::SIGNAL)
        {
            return None;
        }
        Some(ResourceRef {
            issuer: caller.source,
            sequence: caller.sequence,
            frame: FrameBody::Program(frame),
            region: None,
            origin: ResourceOrigin::Pinned,
        })
    }

    pub(crate) fn program_frame(
        &self,
        turn: &Turn,
    ) -> Option<(std::sync::Arc<crate::media::frame::StoredFrame>, Option<Roi>)> {
        if !self.can_execute(turn) {
            return None;
        }
        let resource = turn.signal.as_ref()?.resource.as_ref()?;
        let FrameBody::Program(frame) = &resource.frame else { return None };
        Some((frame.clone(), resource.region))
    }

    /// Attenuate a frame this running invocation received through `call` and
    /// pass it on to another program or function. The received reference is
    /// consumed: one delegation can be re-delegated once, never cloned or
    /// fanned out. `region` can narrow an already restricted reference, or
    /// choose a region inside an unrestricted one; it can never widen it.
    /// The caller needs DELEGATE_FRAME and SIGNAL but not VIEW, and the new
    /// child turn stays linked to the upstream revocation token.
    pub fn delegate_received(&self, callee: &mut Turn, region: Option<Roi>) -> Option<ResourceRef> {
        if !self.can_execute(callee)
            || !self.permits(callee.source, Rights::DELEGATE_FRAME | Rights::SIGNAL)
        {
            return None;
        }
        let msg = callee.signal.as_mut()?;
        let received = msg.resource.as_ref()?;
        let narrowed = match (received.region, region) {
            (Some(current), None) => Some(current),
            (Some(current), Some(next)) if current.contains(next) => Some(next),
            (Some(_), Some(_)) => return None,
            (None, Some(next)) => {
                received.frame.bounds().contains(next).then_some(())?;
                Some(next)
            }
            (None, None) => None,
        };
        let resource = msg.resource.take()?;
        Some(ResourceRef {
            issuer: callee.source,
            sequence: callee.sequence,
            frame: resource.frame,
            region: narrowed,
            origin: ResourceOrigin::Delegated,
        })
    }

    /// Host access for this running invocation only. No access to the pool.
    pub fn received_frame<'a>(&self, callee: &'a Turn) -> Option<&'a Frame> {
        if !self.can_execute(callee) {
            return None;
        }
        let r = callee.signal.as_ref()?.resource.as_ref()?;
        r.region.is_none().then_some(r.frame.pool()?)
    }
    /// Trusted local processing can borrow the rows without an allocation.
    pub fn received_rows<'a>(&self, callee: &'a Turn) -> Option<impl Iterator<Item = &'a [u8]>> {
        if !self.can_execute(callee) {
            return None;
        }
        let r = callee.signal.as_ref()?.resource.as_ref()?;
        r.frame.pool()?.rows(r.region?)
    }
    /// Resolve only after route admission and dequeue. Never disclose the source.
    pub fn received_roi(&self, callee: &mut Turn) -> std::io::Result<Frame> {
        use std::io::ErrorKind::PermissionDenied;
        if !self.can_execute(callee) {
            return Err(PermissionDenied.into());
        }
        let r = callee
            .signal
            .as_mut()
            .and_then(|m| m.resource.as_mut())
            .ok_or(PermissionDenied)?;
        let isolated = r.frame.pool().ok_or(PermissionDenied)?.isolated_roi(r.region.ok_or(PermissionDenied)?)?;
        r.frame = FrameBody::Pool(isolated.clone());
        Ok(isolated)
    }

    /// Pick either contiguous or tiled delivery per invocation. Never transfer
    /// the parent or a bounding rectangle to a tile consumer.
    pub fn received_tiles<'a>(
        &self,
        callee: &'a mut Turn,
        plan: &crate::roi::RoiPlan,
    ) -> std::io::Result<&'a [Frame]> {
        use std::io::ErrorKind::PermissionDenied;
        if !self.can_execute(callee) {
            return Err(PermissionDenied.into());
        }
        let msg = callee.signal.as_mut().ok_or(PermissionDenied)?;
        if msg.tiles.is_empty() {
            let r = msg.resource.as_ref().ok_or(PermissionDenied)?;
            let region = r.region.ok_or(PermissionDenied)?;
            let mut tiles = Vec::new();
            for part in plan.parts(region).ok_or(PermissionDenied)? {
                if !region.contains(part) {
                    return Err(PermissionDenied.into());
                }
                tiles.push(r.frame.pool().ok_or(PermissionDenied)?.isolated_roi(part)?);
            }
            msg.tiles = tiles;
            msg.resource = None;
        }
        Ok(&msg.tiles)
    }
    #[cfg(windows)]
    pub(crate) fn authorized_tile<'a>(&self, callee: &'a Turn, i: usize) -> Option<&'a Frame> {
        if !self.can_execute(callee) {
            return None;
        }
        callee.signal.as_ref()?.tiles.get(i)
    }

    /// Keep the caller alive until its reply arrives. The kernel never waits.
    pub fn call(
        &mut self,
        caller: &Turn,
        to: Handle,
        args: impl Into<CallArgs>,
        now: u64,
        allow: impl FnOnce(Handle, Handle) -> bool,
        admit: impl FnOnce() -> bool,
    ) -> Option<(Turn, Reply)> {
        if self.self_wait(caller, to) {
            return None;
        }
        let CallArgs(args, mut resource) = args.into();
        if let Some(region) = self.lookup(to).and_then(|s| s.schedule.as_ref()?.region) {
            let r = resource.as_mut()?;
            if !r.region.unwrap_or(r.frame.bounds()).contains(region) {
                return None;
            }
            r.region = Some(region);
        }
        // The same receiving contract applies to program pins, pool
        // frames and detached tiles, before charging or dispatching a turn.
        if let Some(r) = &resource {
            let feeds = match self.config(to) {
                Some(config) => config.capture.feeds.as_slice(),
                None if matches!(r.frame, FrameBody::Program(_)) => return None,
                None => &[],
            };
            if !crate::frames::covers(feeds, r.region.unwrap_or_else(|| r.frame.bounds())) {
                return None;
            }
        }
        if let Some(r) = &resource
            && (r.issuer != caller.source
                || r.sequence != caller.sequence
                || match r.origin {
                    ResourceOrigin::Pinned => {
                        !self.permits(caller.source, Rights::VIEW | Rights::DELEGATE_FRAME)
                    }
                    ResourceOrigin::Delegated => {
                        !self.permits(caller.source, Rights::DELEGATE_FRAME)
                    }
                }
                || !matches!(self.target(to)?, Target::Program(_) | Target::Function(_))
                || !self.programs.contains_key(&self.target(to)?.program_id()?))
        {
            return None;
        }
        let mut child = self.signal_checked(caller, to, now, allow, admit)?;
        if resource.is_some() {
            // One root per source generation. Revocation sets a flag without
            // walking queues. The child keeps its own trigger and route guards.
            let root = self.slots[caller.source.slot]
                .frame_authority
                .get_or_insert_default()
                .clone();
            child.cancellation = Some(Cancellation::linked(
                [
                    Some(root),
                    child.cancellation.take(),
                    child.grant.take(),
                    caller.cancellation(),
                    caller.grant.clone(),
                ]
                .into_iter()
                .flatten(),
            ));
        }
        let (tx, rx) = sync_channel(1);
        child.signal = Some(Box::new(Message {
            from: Some(caller.source),
            args,
            resource,
            tiles: Vec::new(),
            tx: Some(tx),
        }));
        let cancelled = child.cancellation();
        let grant = child.grant.clone();
        Some((
            child,
            Reply {
                caller: caller.source,
                sequence: caller.sequence,
                cancelled,
                grant,
                rx,
            },
        ))
    }

    /// Return only on the authenticated call's own reply channel.
    pub fn reply(&self, callee: &mut Turn, value: Value) -> bool {
        if !self.can_execute(callee) {
            return false;
        }
        let Some(msg) = callee.signal.as_mut() else {
            return false;
        };
        let Some(tx) = msg.tx.take() else {
            return false;
        };
        msg.from.is_some_and(|from| self.permits(from, Rights::SIGNAL)) && tx.try_send(value).is_ok()
    }
}
