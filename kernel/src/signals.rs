//! A tool call is a signal with arguments and a one-shot return address.
use crate::{Handle, Kernel, Rights, Turn};
use crate::{
    frames::{Frame, FramePool},
    host::round::ManagedInputEvidence,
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
    /// Scene generation in which the pixels were issued. Delegated and
    /// relayed references keep the original generation; they never inherit
    /// the scene current at dispatch time.
    generation: Option<u64>,
    /// Absolute evidence/action deadline copied from the issuing turn. The
    /// kernel rechecks it before mapping or decrementing a frame capability.
    deadline_us: Option<u64>,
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

// A device failure is a terminal non-answer. Keep it out of the value
// namespace: a program may legitimately return any JSON, including "status".
#[derive(Debug)]
pub(crate) enum DeviceFailure {
    Rejected,
    Uncertain,
}

type Answer = Result<Value, DeviceFailure>;

// The sender is dropped before the wake guard, so a woken caller can always
// observe either a value or disconnection. Bare kernel calls have no waiter.
struct ReplySender {
    tx: SyncSender<Answer>,
    wake: Option<WakeCaller>,
}

impl std::fmt::Debug for ReplySender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.tx.fmt(f)
    }
}

struct WakeCaller(crate::wait::DeadlineWait);

impl Drop for WakeCaller {
    fn drop(&mut self) {
        self.0.wake();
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
    tx: Option<ReplySender>,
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
    /// A host may poll the caller before it drives the callee. Arrange one
    /// more pass when the one-shot reply is sent or abandoned, even if the
    /// caller has no timeout and both rounds have no other work.
    pub(crate) fn wake_on_reply(&mut self, wait: &crate::wait::DeadlineWait) {
        if let Some(port) = self.signal.as_mut().and_then(|m| m.tx.as_mut()) {
            port.wake.get_or_insert_with(|| WakeCaller(wait.clone()));
        }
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

/// Whether `value` serializes as JSON within `limit` bytes.
pub(crate) fn json_within_limit(value: &Value, limit: usize) -> bool {
    struct LimitCounter {
        written: usize,
        limit: usize,
    }
    impl std::io::Write for LimitCounter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            match self.written.checked_add(buf.len()) {
                Some(total) if total <= self.limit => {
                    self.written = total;
                    Ok(buf.len())
                }
                _ => Err(std::io::Error::from(std::io::ErrorKind::WriteZero)),
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = LimitCounter { written: 0, limit };
    serde_json::to_writer(&mut counter, value).is_ok()
}

/// The contract's limits on one JSON payload: at most 256 KiB serialized, at
/// most 64 KiB per string, at most 16 levels of nesting. The outermost
/// container is the first level, as in the grammar's own depth count.
pub(crate) fn payload_within_limits(value: &Value) -> bool {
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
    if !walk(value, 1) {
        return false;
    }
    json_within_limit(value, crate::contract::MAX_PATCH_BYTES)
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
    rx: Receiver<Answer>,
}
#[derive(Debug, PartialEq)]
pub enum Poll {
    Pending,
    Returned(Value),
    Cancelled,
}
impl Reply {
    pub fn poll(&self, k: &Kernel, caller: &Turn) -> Poll {
        self.poll_with_failure(k, caller).unwrap_or(Poll::Cancelled)
    }

    pub(crate) fn poll_with_failure(&self, k: &Kernel, caller: &Turn) -> Result<Poll, DeviceFailure> {
        if self.grant.as_ref().is_some_and(|g| g.cancelled())
            || caller.source != self.caller
            || caller.sequence != self.sequence
            || !k.can_execute(caller)
            || !k.permits(self.caller, Rights::SIGNAL)
            || self.cancelled.as_ref().is_some_and(|c| c.cancelled())
        {
            return Ok(Poll::Cancelled);
        }
        match self.rx.try_recv() {
            Ok(answer) => answer.map(Poll::Returned),
            Err(TryRecvError::Empty) => Ok(Poll::Pending),
            Err(TryRecvError::Disconnected) => Ok(Poll::Cancelled),
        }
    }
}

/// Carry a caller's earliest frame observation, absolute action deadline and
/// issuance generation onto a Program child. Every value only tightens: a
/// child that already holds earlier evidence keeps it, and a later read can
/// never re-arm or upgrade the inherited provenance.
pub(crate) fn propagate_caller_evidence(
    caller: &Turn,
    child: &mut Turn,
    issued_generation: Option<u64>,
) {
    if let Some(deadline) = caller.action_deadline_us() {
        let at = caller.evidence_us().unwrap_or(caller.opportunity_us());
        let oldest = child.evidence_us().map_or(at, |old| old.min(at));
        let until = child
            .evidence_deadline_us()
            .map_or(deadline, |old| old.min(deadline));
        child.set_evidence(Some(oldest), Some(until));
    } else if let Some(at) = caller.evidence_us() {
        let oldest = child.evidence_us().map_or(at, |old| old.min(at));
        let until = child.evidence_deadline_us();
        child.set_evidence(Some(oldest), until);
    }
    if let Some(generation) = issued_generation {
        let held = child
            .evidence_generation()
            .map_or(generation, |old| old.min(generation));
        child.set_evidence_generation(Some(held));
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
            generation: caller.evidence_generation(),
            deadline_us: caller.action_deadline_us(),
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
            generation: caller.evidence_generation(),
            deadline_us: caller.action_deadline_us(),
        })
    }

    #[cfg(windows)]
    pub(crate) fn attach_managed_input(
        &mut self,
        turn: &mut Turn,
        store: &crate::host::program::FrameStore,
        scene_epoch: u64,
        scene_generation: u64,
        now: u64,
    ) -> Option<ManagedInputEvidence> {
        let frame = store.latest_in_scene(scene_epoch, scene_generation)?;
        if !self.can_execute(turn) || !self.permits(turn.source, Rights::VIEW)
            || turn.has_frame_argument() || frame.scene != scene_epoch
            || frame.geometry.dimensions() != (frame.width, frame.height)
        {
            return None;
        }
        let [feed] = turn.config()?.capture.feeds.as_slice() else { return None };
        let latest = feed.window.latest.as_ref()?;
        let validity = turn.config()?.validity.max_age_ms;
        let max_age_ms = latest.max_age_ms.min(validity.unwrap_or(u64::MAX));
        let max_age = max_age_ms.saturating_mul(1_000);
        let b = feed.roi?;
        let region = Roi::new(b.x, b.y, b.w, b.h)?;
        let age = now.checked_sub(frame.captured_us)?;
        // Half-open interval: a frame is fresh only while age < max_age.
        if age >= max_age || !frame.geometry.contains(region) {
            return None;
        }
        let until = frame.captured_us.saturating_add(max_age);
        let frame = store.managed_pixels(frame, region)?;
        let root = self.slots[turn.source.slot].frame_authority.get_or_insert_default().clone();
        turn.cancellation = Some(Cancellation::linked(
            turn.cancellation.take().into_iter().chain([root]),
        ));
        // Auto-attached managed input is evidence too. Bind the capture time,
        // effective age and issuance generation to the turn so later actions
        // cannot outlive it and delegation cannot launder it.
        let oldest = turn.evidence_us().map_or(frame.captured_us, |old| old.min(frame.captured_us));
        let deadline = turn.evidence_deadline_us().map_or(until, |old| old.min(until));
        let generation = turn.evidence_generation().map_or(scene_generation, |old| old.min(scene_generation));
        turn.set_evidence(Some(oldest), Some(deadline));
        turn.set_evidence_generation(Some(generation));
        let adopted = ManagedInputEvidence { oldest_us: oldest, deadline_us: deadline, generation };
        let deadline_us = turn.action_deadline_us();
        let message = turn.signal.get_or_insert_with(|| Box::new(Message {
            from: None, args: Value::Null, resource: None, tiles: Vec::new(), tx: None,
        }));
        message.resource = Some(ResourceRef {
            issuer: turn.source,
            sequence: turn.sequence,
            frame: FrameBody::Program(frame),
            region: Some(region),
            origin: ResourceOrigin::Pinned,
            // The adopted generation is already the minimum against prior
            // evidence. Tag the resource with it, not the newer scene into
            // which a tainted invocation happens to have attached.
            generation: Some(generation),
            deadline_us,
        });
        Some(adopted)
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
            generation: caller.evidence_generation(),
            deadline_us: caller.action_deadline_us(),
        })
    }

    /// Kernel-level gate for a frame-bearing argument. `scene_generation` is
    /// the host scene current at the moment of use; `None` is only for callers
    /// that have no host scene (still checked against its own issuance fields).
    pub(crate) fn frame_argument_live(
        &self,
        turn: &Turn,
        now: u64,
        scene_generation: Option<u64>,
    ) -> bool {
        if !self.can_execute(turn) {
            return false;
        }
        if turn.action_deadline_us().is_some_and(|deadline| now >= deadline) {
            return false;
        }
        let Some(resource) = turn.signal.as_ref().and_then(|message| message.resource.as_ref()) else {
            return false;
        };
        if resource.deadline_us.is_some_and(|deadline| now >= deadline) {
            return false;
        }
        if let Some(generation) = scene_generation {
            if resource.generation.is_some_and(|issued| issued != generation)
                || turn.evidence_generation().is_some_and(|held| held != generation)
            {
                return false;
            }
            if matches!(resource.frame, FrameBody::Program(_))
                && turn.evidence_generation() != Some(generation)
            {
                return false;
            }
        }
        if matches!(resource.frame, FrameBody::Program(_))
            && (resource.generation.is_none()
                || turn.evidence_generation() != resource.generation)
        {
            return false;
        }
        true
    }

    pub(crate) fn program_frame(
        &self,
        turn: &Turn,
        now: u64,
    ) -> Option<(std::sync::Arc<crate::media::frame::StoredFrame>, Option<Roi>)> {
        if !self.frame_argument_live(turn, now, None) {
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
        let generation = resource.generation;
        let deadline_us = resource.deadline_us;
        Some(ResourceRef {
            issuer: callee.source,
            sequence: callee.sequence,
            frame: resource.frame,
            region: narrowed,
            origin: ResourceOrigin::Delegated,
            generation,
            deadline_us,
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
        self.call_inner(caller, to, args.into(), now, |kernel| {
            kernel.deliver_signal(caller, to, now, allow, admit)
        })
    }

    /// One host-authorized JSON call. Frame delegation and worker calls
    /// continue to require the ordinary entry grant.
    pub(crate) fn call_via_host(
        &mut self,
        caller: &Turn,
        to: Handle,
        args: Value,
        now: u64,
        model: bool,
    ) -> Option<(Turn, Reply)> {
        self.call_inner(caller, to, args.into(), now, |kernel| {
            kernel.deliver_checked(
                caller, to, now, crate::triggers::Delivery::HostRoute(None), |_, _| true, || model,
            )
        })
    }

    fn call_inner(
        &mut self,
        caller: &Turn,
        to: Handle,
        args: CallArgs,
        now: u64,
        deliver: impl FnOnce(&mut Self) -> Option<Turn>,
    ) -> Option<(Turn, Reply)> {
        if self.self_wait(caller, to) || caller.executor_only() {
            return None;
        }
        let CallArgs(args, mut resource) = args;
        // Frame-carrying calls inherit the caller's absolute action gate, not
        // just its capture-age deadline: validity and inherited deadlines from
        // an upstream call are both already folded into action_deadline_us.
        let effective_deadline = caller.action_deadline_us();
        // Any invocation that carries frame evidence is tainted, whichever
        // target kind owns its current turn (Program, Function, Kernel, Macro
        // or LLM). It cannot evade the inherited hard deadline by issuing a
        // plain call with no frame resource. Evidence-free RPC/model paths do
        // not enter this branch.
        let tainted_caller = caller.has_frame_evidence();
        if (resource.is_some() || tainted_caller)
            && effective_deadline.is_some_and(|deadline| now >= deadline)
        {
            return None;
        }
        let issued_generation = resource
            .as_ref()
            .and_then(|resource| resource.generation)
            .or_else(|| caller.evidence_generation());
        if let Some(resource) = &resource
            && let (Some(caller_generation), Some(resource_generation)) =
                (caller.evidence_generation(), resource.generation)
            && caller_generation != resource_generation
        {
            return None;
        }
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
        let mut child = deliver(self)?;
        // A delegated frame carries the caller's evidence. So does any plain
        // call issued by a tainted invocation, including Macro/LLM turns that
        // relay an inherited Program capability: the child inherits the
        // earliest capture anchor, absolute action deadline and issuance
        // generation, never a later or weaker value. Evidence-free callers do
        // not enter this propagation path.
        if resource.is_some() || tainted_caller {
            propagate_caller_evidence(caller, &mut child, issued_generation);
        }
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
            tx: Some(ReplySender { tx, wake: None }),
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
        self.answer(callee, Ok(value))
    }

    pub(crate) fn answer(&self, callee: &mut Turn, answer: Answer) -> bool {
        if !self.can_execute(callee) {
            return false;
        }
        let Some(msg) = callee.signal.as_mut() else {
            return false;
        };
        let Some(port) = msg.tx.take() else {
            return false;
        };
        msg.from.is_some_and(|from| self.permits(from, Rights::SIGNAL))
            && port.tx.try_send(answer).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Ring;
    use crate::contract::config::{FeedSpec, FeedWindow, LatestWindow, TriggerConfig};
    use crate::media::frame::StoredFrame;
    use std::sync::Arc;

    const T: u64 = 10_000_000;
    const MS: u64 = 1_000;

    fn frame() -> Arc<StoredFrame> {
        Arc::new(StoredFrame {
            id: 1,
            width: 2,
            height: 2,
            pixels: (0..16).collect(),
            encoded: false,
            captured_us: T,
            sequence: 7,
            scene: 1,
            geometry: Roi::new(0, 0, 2, 2).unwrap(),
        })
    }

    fn resource(
        source: Handle,
        frame: Arc<StoredFrame>,
        generation: Option<u64>,
        deadline_us: Option<u64>,
    ) -> ResourceRef {
        ResourceRef {
            issuer: source,
            sequence: 3,
            frame: FrameBody::Program(frame),
            region: Some(Roi::new(0, 0, 2, 2).unwrap()),
            origin: ResourceOrigin::Pinned,
            generation,
            deadline_us,
        }
    }

    fn turn(
        source: Handle,
        config: Option<Arc<TriggerConfig>>,
        opportunity_us: u64,
        evidence_us: Option<u64>,
        evidence_deadline_us: Option<u64>,
        evidence_generation: Option<u64>,
        resource: Option<ResourceRef>,
    ) -> Turn {
        Turn {
            fired_us: opportunity_us,
            opportunity_us,
            evidence_us,
            evidence_deadline_us,
            evidence_generation,
            recipe: None,
            renew_requested: false,
            collected: false,
            staged: false,
            macro_sent: false,
            source,
            ring: Ring::Reactor,
            sequence: 3,
            grace: false,
            target: Target::Llm,
            depth: 0,
            grant: None,
            signal: resource.map(|resource| {
                Box::new(Message {
                    from: None,
                    args: Value::Null,
                    resource: Some(resource),
                    tiles: Vec::new(),
                    tx: None,
                })
            }),
            cancellation: None,
            carried: Arc::new(crate::Carried {
                inference: Default::default(),
                config,
                caller: None,
            }),
        }
    }

    fn feed_config(max_age_ms: u64) -> TriggerConfig {
        let mut config = TriggerConfig::default();
        config.capture.feeds.push(FeedSpec {
            roi: Some(crate::contract::config::Roi { x: 0, y: 0, w: 2, h: 2 }),
            window: FeedWindow {
                latest: Some(LatestWindow {
                    count: 1,
                    max_age_ms,
                }),
                ..FeedWindow::default()
            },
            ..FeedSpec::default()
        });
        config
    }

    #[test]
    fn frame_argument_gate_checks_issuance_generation_and_deadline_boundaries() {
        let mut kernel = Kernel::new(1);
        let source = kernel.register(0, Rights::ALL).unwrap();
        let frame = frame();
        let held = turn(
            source,
            None,
            T,
            Some(T),
            Some(T + 1_000 * MS),
            Some(1),
            Some(resource(
                source,
                frame.clone(),
                Some(1),
                Some(T + 1_000 * MS),
            )),
        );
        assert!(kernel.frame_argument_live(&held, T + 999 * MS, Some(1)));
        // Without a host scene the resource must still match its issuance.
        assert!(kernel.frame_argument_live(&held, T + 999 * MS, None));
        assert!(
            !kernel.frame_argument_live(&held, T + 1_000 * MS, Some(1)),
            "the exact deadline is already expired"
        );
        assert!(!kernel.frame_argument_live(&held, T + 999 * MS, Some(2)));

        let forged = turn(
            source,
            None,
            T,
            Some(T),
            Some(T + 1_000 * MS),
            Some(1),
            Some(resource(
                source,
                frame.clone(),
                Some(2),
                Some(T + 1_000 * MS),
            )),
        );
        assert!(
            !kernel.frame_argument_live(&forged, T + 999 * MS, None),
            "a Program resource issued in G2 must not run in a G1-tagged turn"
        );
        let unsigned = turn(
            source,
            None,
            T,
            Some(T),
            Some(T + 1_000 * MS),
            None,
            Some(resource(
                source,
                frame.clone(),
                None,
                Some(T + 1_000 * MS),
            )),
        );
        assert!(
            !kernel.frame_argument_live(&unsigned, T + 999 * MS, None),
            "Program resources require an issued generation"
        );

        let mut config = TriggerConfig::default();
        config.validity.max_age_ms = Some(100);
        let valid = turn(
            source,
            Some(Arc::new(config)),
            T,
            Some(T + 50 * MS),
            Some(T + 150 * MS),
            Some(1),
            Some(resource(
                source,
                frame.clone(),
                Some(1),
                Some(T + 150 * MS),
            )),
        );
        assert!(kernel.frame_argument_live(&valid, T + 100 * MS - 1, Some(1)));
        assert!(
            !kernel.frame_argument_live(&valid, T + 100 * MS, Some(1)),
            "validity anchored at the earlier opportunity truncates the later capture deadline"
        );
    }

    #[cfg(windows)]
    #[test]
    fn managed_attach_rejects_stale_or_expired_frames_and_keeps_the_earliest_generation() {
        let mut kernel = Kernel::new(1);
        let source = kernel.register(0, Rights::ALL).unwrap();
        let store = crate::host::program::FrameStore::new();
        let frame = frame();
        store.publish_in_scene(frame.clone(), 1);

        let mut stale = turn(source, Some(Arc::new(feed_config(400))), T, None, None, None, None);
        assert!(
            kernel
                .attach_managed_input(&mut stale, &store, 1, 2, T)
                .is_none(),
            "a frame published in G1 cannot attach as a G2 input"
        );
        assert!(stale.evidence_us().is_none());
        assert!(stale.evidence_generation().is_none());

        let mut exact = turn(source, Some(Arc::new(feed_config(400))), T, None, None, None, None);
        assert!(
            kernel
                .attach_managed_input(&mut exact, &store, 1, 1, T + 400 * MS)
                .is_none(),
            "age == max_age is stale (half-open interval)"
        );
        assert!(exact.evidence_us().is_none());
        assert!(exact.evidence_generation().is_none());

        let mut fresh = turn(source, Some(Arc::new(feed_config(400))), T, None, None, None, None);
        let fresh_evidence = kernel
            .attach_managed_input(&mut fresh, &store, 1, 1, T + 400 * MS - 1)
            .expect("fresh auto-attach");
        assert_eq!(
            fresh_evidence,
            ManagedInputEvidence { oldest_us: T, deadline_us: T + 400 * MS, generation: 1 }
        );
        assert_eq!(fresh.evidence_generation(), Some(1));
        assert_eq!(fresh.evidence_deadline_us(), Some(T + 400 * MS));
        assert_eq!(fresh.action_deadline_us(), Some(T + 400 * MS));
        assert!(kernel.frame_argument_live(&fresh, T + 400 * MS - 1, Some(1)));
        assert!(!kernel.frame_argument_live(&fresh, T + 400 * MS, Some(1)));
        assert!(!kernel.frame_argument_live(&fresh, T + 399 * MS, Some(2)));
        let attached = fresh.signal.as_ref().unwrap().resource.as_ref().unwrap();
        assert_eq!(attached.generation, Some(1));
        assert_eq!(attached.deadline_us, Some(T + 400 * MS));

        let mut validity = feed_config(400);
        validity.validity.max_age_ms = Some(100);
        let validity = Arc::new(validity);
        let mut at_limit = turn(source, Some(validity.clone()), T, None, None, None, None);
        assert!(
            kernel
                .attach_managed_input(&mut at_limit, &store, 1, 1, T + 100 * MS)
                .is_none(),
            "validity tightens the attach limit even while the feed window is still fresh"
        );
        let mut valid = turn(source, Some(validity), T, None, None, None, None);
        assert!(
            kernel
                .attach_managed_input(&mut valid, &store, 1, 1, T + 100 * MS - 1)
                .is_some()
        );
        assert_eq!(valid.action_deadline_us(), Some(T + 100 * MS));
        assert!(!kernel.frame_argument_live(&valid, T + 100 * MS, Some(1)));

        let next = Arc::new(StoredFrame {
            id: 2,
            sequence: 8,
            ..(*frame).clone()
        });
        store.publish_in_scene(next, 2);
        let mut old = turn(source, Some(Arc::new(feed_config(400))), T, None, None, None, None);
        assert!(
            kernel
                .attach_managed_input(&mut old, &store, 1, 1, T)
                .is_none(),
            "the fresh G2 publication is not an old-scene G1 input"
        );
        assert!(old.evidence_generation().is_none());

        let mut current = turn(source, Some(Arc::new(feed_config(400))), T, None, None, None, None);
        assert!(
            kernel
                .attach_managed_input(&mut current, &store, 1, 2, T)
                .is_some()
        );
        assert_eq!(current.evidence_generation(), Some(2));

        // A round that already held G1 evidence (but had no frame argument)
        // receives G2 pixels from a fresh attach yet keeps the earliest tag.
        let mut tainted = turn(
            source,
            Some(Arc::new(feed_config(400))),
            T,
            Some(T),
            Some(T + 400 * MS),
            Some(1),
            None,
        );
        let tainted_evidence = kernel
            .attach_managed_input(&mut tainted, &store, 1, 2, T)
            .expect("tainted auto-attach");
        assert_eq!(
            tainted_evidence.generation, 1,
            "the returned adopted generation is the earliest, never the current scene's G2"
        );
        assert_eq!(tainted.evidence_generation(), Some(1), "the earliest issuance generation must not be overwritten upward");
        let attached = tainted.signal.as_ref().unwrap().resource.as_ref().unwrap();
        assert_eq!(
            attached.generation,
            Some(1),
            "the resource carries the adopted generation rather than re-signing as G2"
        );
        assert!(!kernel.frame_argument_live(&tainted, T, Some(2)), "fresh attach cannot re-arm a round tainted by old-scene evidence");

        // Generation zero is a real valid generation, not an absent marker.
        let mut zero = turn(source, Some(Arc::new(feed_config(400))), T, None, None, Some(0), None);
        let zero_evidence = kernel
            .attach_managed_input(&mut zero, &store, 1, 2, T)
            .expect("generation zero remains valid evidence");
        assert_eq!(zero_evidence.generation, 0);
        assert_eq!(zero.evidence_generation(), Some(0));
        let attached = zero.signal.as_ref().unwrap().resource.as_ref().unwrap();
        assert_eq!(attached.generation, Some(0));
    }

    #[test]
    fn inherited_evidence_uses_minima_and_never_clears_a_childs_earlier_evidence() {
        let mut kernel = Kernel::new(1);
        let source = kernel.register(0, Rights::ALL).unwrap();
        let parent = turn(
            source,
            None,
            T + 20 * MS,
            Some(T + 20 * MS),
            Some(T + 900 * MS),
            Some(2),
            None,
        );
        let mut fresh = turn(source, None, T + 20 * MS, None, None, None, None);
        propagate_caller_evidence(&parent, &mut fresh, parent.evidence_generation());
        assert_eq!(fresh.evidence_us(), Some(T + 20 * MS));
        assert_eq!(fresh.evidence_deadline_us(), Some(T + 900 * MS));
        assert_eq!(fresh.evidence_generation(), Some(2));

        let mut earlier = turn(
            source,
            None,
            T,
            Some(T),
            Some(T + 400 * MS),
            Some(1),
            None,
        );
        let parent_late = turn(
            source,
            None,
            T + 20 * MS,
            Some(T + 20 * MS),
            Some(T + 900 * MS),
            Some(2),
            None,
        );
        propagate_caller_evidence(&parent_late, &mut earlier, parent_late.evidence_generation());
        assert_eq!(earlier.evidence_us(), Some(T), "a later parent never replaces an earlier anchor");
        assert_eq!(earlier.evidence_deadline_us(), Some(T + 400 * MS), "a later parent never extends the child deadline");
        assert_eq!(earlier.evidence_generation(), Some(1), "a later parent never raises an earlier generation");

        let mut child_only = turn(
            source,
            None,
            T + 20 * MS,
            Some(T + 10 * MS),
            Some(T + 300 * MS),
            Some(1),
            None,
        );
        propagate_caller_evidence(&parent_late, &mut child_only, parent_late.evidence_generation());
        assert_eq!(child_only.evidence_deadline_us(), Some(T + 300 * MS));
        assert_eq!(child_only.evidence_generation(), Some(1));
    }

    #[test]
    fn payload_within_limits_enforces_string_depth_and_total_wire_bounds() {
        assert!(payload_within_limits(&serde_json::json!({"ok": [1, "hello"]})));

        let too_long_str = Value::String("x".repeat(crate::contract::validate::MAX_TEXT + 1));
        assert!(!payload_within_limits(&too_long_str));

        // 16 levels is within MAX_JSON_DEPTH (16); 17 exceeds it.
        let mut nested = Value::Null;
        for _ in 0..crate::contract::tg::MAX_JSON_DEPTH {
            nested = Value::Array(vec![nested]);
        }
        assert!(payload_within_limits(&nested));
        assert!(!payload_within_limits(&Value::Array(vec![nested])));

        // Multiple 32 KiB strings can stay under MAX_TEXT per element yet exceed MAX_PATCH_BYTES.
        let chunk = "a".repeat(32 * 1024);
        let at_limit = Value::Array(vec![Value::String(chunk.clone()); 8]);
        assert!(!payload_within_limits(&at_limit)); // quotes + brackets exceed 256 KiB
        let under_limit = Value::Array(vec![Value::String(chunk); 7]);
        assert!(payload_within_limits(&under_limit));
    }
}
