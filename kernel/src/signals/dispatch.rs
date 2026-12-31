use super::{
    Answer, CallArgs, FrameBody, Message, Reply, ReplySender, ResourceOrigin, ResourceRef,
    propagate_caller_evidence,
};
use crate::{
    Handle, Kernel, Rights, Turn,
    frames::{Frame, FramePool},
    host::round::ManagedInputEvidence,
    programs::Cancellation,
    roi::Roi,
    triggers::Target,
};
use serde_json::Value;
use std::sync::mpsc::sync_channel;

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
    pub fn frame_ref_roi(
        &self,
        caller: &Turn,
        pool: &FramePool,
        region: Roi,
    ) -> Option<ResourceRef> {
        if !self.can_execute(caller)
            || !self.permits(
                caller.source,
                Rights::VIEW | Rights::DELEGATE_FRAME | Rights::SIGNAL,
            )
            || caller
                .config()
                .is_some_and(|c| !crate::frames::covers(&c.capture.feeds, region))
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
        if !self.can_execute(turn)
            || !self.permits(turn.source, Rights::VIEW)
            || turn.has_frame_argument()
            || frame.scene != scene_epoch
            || frame.geometry.dimensions() != (frame.width, frame.height)
        {
            return None;
        }
        let [feed] = turn.config()?.capture.feeds.as_slice() else {
            return None;
        };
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
        let root = self.slots[turn.source.slot]
            .frame_authority
            .get_or_insert_default()
            .clone();
        turn.cancellation = Some(Cancellation::linked(
            turn.cancellation.take().into_iter().chain([root]),
        ));
        // Auto-attached managed input is evidence too. Bind the capture time,
        // effective age and issuance generation to the turn so later actions
        // cannot outlive it and delegation cannot launder it.
        let oldest = turn
            .evidence_us()
            .map_or(frame.captured_us, |old| old.min(frame.captured_us));
        let deadline = turn
            .evidence_deadline_us()
            .map_or(until, |old| old.min(until));
        let generation = turn
            .evidence_generation()
            .map_or(scene_generation, |old| old.min(scene_generation));
        turn.set_evidence(Some(oldest), Some(deadline));
        turn.set_evidence_generation(Some(generation));
        let adopted = ManagedInputEvidence {
            oldest_us: oldest,
            deadline_us: deadline,
            generation,
        };
        let deadline_us = turn.action_deadline_us();
        let message = turn.signal.get_or_insert_with(|| {
            Box::new(Message {
                from: None,
                args: Value::Null,
                resource: None,
                tiles: Vec::new(),
                tx: None,
            })
        });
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
            || !self.permits(
                caller.source,
                Rights::VIEW | Rights::DELEGATE_FRAME | Rights::SIGNAL,
            )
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
        if turn
            .action_deadline_us()
            .is_some_and(|deadline| now >= deadline)
        {
            return false;
        }
        let Some(resource) = turn
            .signal
            .as_ref()
            .and_then(|message| message.resource.as_ref())
        else {
            return false;
        };
        if resource.deadline_us.is_some_and(|deadline| now >= deadline) {
            return false;
        }
        if let Some(generation) = scene_generation {
            if resource
                .generation
                .is_some_and(|issued| issued != generation)
                || turn
                    .evidence_generation()
                    .is_some_and(|held| held != generation)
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
            && (resource.generation.is_none() || turn.evidence_generation() != resource.generation)
        {
            return false;
        }
        true
    }

    pub(crate) fn program_frame(
        &self,
        turn: &Turn,
        now: u64,
    ) -> Option<(
        std::sync::Arc<crate::media::frame::StoredFrame>,
        Option<Roi>,
    )> {
        if !self.frame_argument_live(turn, now, None) {
            return None;
        }
        let resource = turn.signal.as_ref()?.resource.as_ref()?;
        let FrameBody::Program(frame) = &resource.frame else {
            return None;
        };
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
        let isolated = r
            .frame
            .pool()
            .ok_or(PermissionDenied)?
            .isolated_roi(r.region.ok_or(PermissionDenied)?)?;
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
                caller,
                to,
                now,
                crate::triggers::Delivery::HostRoute(None),
                |_, _| true,
                || model,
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
        msg.from
            .is_some_and(|from| self.permits(from, Rights::SIGNAL))
            && port.tx.try_send(answer).is_ok()
    }
}
