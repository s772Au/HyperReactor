//! A tool call is a signal with arguments and a one-shot return address.
use crate::{Handle, Kernel, Rights, Turn};
use crate::{frames::Frame, roi::Roi};
#[cfg(test)]
use crate::{host::round::ManagedInputEvidence, triggers::Target};
use serde_json::Value;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError};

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

mod dispatch;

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
