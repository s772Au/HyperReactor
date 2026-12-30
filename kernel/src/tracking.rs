//! One worker per selected target. Only confirmed observations reach the device.
use crate::{
    Handle,
    frames::Frame,
    host::tracking::TrackAlgorithmId,
    roi::Roi,
    vision::{Detection, Icon},
};
use std::sync::{Arc, Mutex, Weak, atomic::{AtomicBool, Ordering}};

mod forecast;
pub use forecast::{Forecast, MotionSensor};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Visible,
    Occluded,
    /// Terminal. A new selection requires a new reference.
    Ambiguous,
    /// Terminal. Includes a broken source or continuity contract.
    Lost,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Identity {
    pub namespace: u64,
    pub object: u64,
    pub generation: u64,
}
/// Trusted, frame-synchronized host metadata only. Never supplied by a predictor.
pub type IdentitySource = Arc<dyn Fn(&Frame, Roi) -> Option<Identity> + Send + Sync>;

/// A host binding can require a second, independently refreshed observation.
/// Check the measured center immediately before submission and return the
/// inclusive deadline through which that evidence remains valid.
pub(crate) type ClickEvidence =
    Arc<dyn Fn(&crate::Kernel, u64, (i32, i32)) -> Option<u64> + Send + Sync>;

#[derive(Clone, Copy)]
pub struct Policy {
    /// Physical upper bound per axis, including measurement uncertainty.
    pub speed_px_s: u32,
    pub max_gap_us: u64,
    pub max_age_us: u64,
    /// Predictor can veto a match but cannot enlarge the physical bound.
    pub max_error_px: u32,
}

impl Policy {
    /// The same physical bound applies to continuous observations and to
    /// selection of an existing identity under a different predictor.
    pub(crate) fn reaches(self, from: Detection, to: Detection) -> bool {
        let Some(dt) = to.captured_us.checked_sub(from.captured_us) else {
            return false;
        };
        let radius = (u128::from(self.speed_px_s) * u128::from(dt)).div_ceil(1_000_000);
        dt <= self.max_gap_us && u128::from(distance(from.center(), to.center())) <= radius
    }
}

#[derive(Clone, Copy)]
pub struct History {
    pub previous: Option<Detection>,
    pub last: Detection,
    pub now_us: u64,
}
/// Program extension point. Receives observations from the granted region only.
/// A prediction never becomes a click coordinate.
pub trait Predictor: Send {
    fn predict(&mut self, history: History, candidates: &[Detection]) -> Option<(i32, i32)>;
}
/// Factory-provided predictors are kept boxed by the host registry.
impl Predictor for Box<dyn Predictor> {
    fn predict(&mut self, history: History, candidates: &[Detection]) -> Option<(i32, i32)> {
        (**self).predict(history, candidates)
    }
}

#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    LastPosition,
    ConstantVelocity,
}
impl Predictor for Method {
    fn predict(&mut self, h: History, _: &[Detection]) -> Option<(i32, i32)> {
        let (x, y) = h.last.center();
        let (Self::ConstantVelocity, Some(prev)) = (*self, h.previous) else {
            return Some((x, y));
        };
        let dt = i128::from(h.last.captured_us.checked_sub(prev.captured_us)?);
        if dt == 0 {
            return Some((x, y));
        }
        let ahead = i128::from(h.now_us.checked_sub(h.last.captured_us)?);
        let project = |a: i32, b: i32| {
            i32::try_from(i128::from(a) + (i128::from(a) - i128::from(b)) * ahead / dt).ok()
        };
        let (px, py) = prev.center();
        Some((project(x, px)?, project(y, py)?))
    }
}

#[derive(Clone, Copy)]
struct Snapshot {
    state: State,
    last: Detection,
    epoch: u64,
}
#[derive(Clone)]
pub struct TrackRef {
    owner: Handle,
    snapshot: Weak<Mutex<Snapshot>>,
    icon: Arc<Icon>,
    age: u64,
    identity: Option<Identity>,
    /// Physical action pixels per measured image pixel. Kernel and manual
    /// trackers already use physical pixels. CSS views bind their own DPR.
    action_scale: f64,
    click_evidence: Option<ClickEvidence>,
    /// Host-published algorithm chosen for this binding (P04). None is a
    /// legacy/manual reference created before algorithm metadata existed.
    algorithm: Option<TrackAlgorithmId>,
    /// Live registry token: once disabled/removed/replaced this binding can
    /// no longer be observed or submitted; a new binding gets a new token.
    algorithm_live: Option<Arc<AtomicBool>>,
}

impl TrackRef {
    /// Whether the chosen algorithm's live registry token is still valid.
    /// Metadata-free legacy/manual references have no token and return true.
    pub fn algorithm_is_live(&self) -> bool {
        self.algorithm_live.as_ref().is_none_or(|live| live.load(Ordering::SeqCst))
    }
    fn visible(&self, now: u64) -> Option<Snapshot> {
        if !self.algorithm_is_live() {
            return None;
        }
        let s = *self.snapshot.upgrade()?.try_lock().ok()?;
        (s.state == State::Visible && now.checked_sub(s.last.captured_us)? <= self.age).then_some(s)
    }
    /// Host algorithms chosen at binding time (name + exact version). Fixed for
    /// this reference; selecting another algorithm creates a new binding.
    pub fn algorithm(&self) -> Option<TrackAlgorithmId> {
        self.algorithm.clone()
    }
    /// Attach the chosen algorithm and its live registry token. Host producer
    /// code calls this before publishing the reference; the kernel never sets it.
    pub(crate) fn assign_algorithm(&mut self, algorithm: TrackAlgorithmId, live: Arc<AtomicBool>) {
        self.algorithm = Some(algorithm);
        self.algorithm_live = Some(live);
    }
    /// Trusted identity this reference is bound to. It is fixed at selection:
    /// a reference never follows a different namespace, object or generation.
    pub fn identity(&self) -> Option<Identity> {
        self.identity
    }
    /// Last confirmed center in the tracked frame's coordinate system.
    pub fn position(&self, now: u64) -> Option<(i32, i32)> {
        self.visible(now).map(|s| s.last.center())
    }
    pub(crate) fn bind(
        &self,
        owner: Handle,
        now: u64,
        latest: impl Fn() -> Option<Frame> + Send + Sync + 'static,
    ) -> Option<Click> {
        if self.owner != owner {
            return None;
        }
        let s = self.visible(now)?;
        Some(Click {
            target: self.clone(),
            epoch: s.epoch,
            latest: Box::new(latest),
        })
    }
}

pub(crate) struct Click {
    target: TrackRef,
    epoch: u64,
    latest: Box<dyn Fn() -> Option<Frame> + Send + Sync>,
}

/// Keep the original detection for the icon recheck, and use only the
/// physical center for kernel actions, including the final guard evaluation.
#[derive(Clone, Copy)]
pub(crate) struct ResolvedClick {
    measured: Detection,
    pub(crate) physical: (i32, i32),
}

impl Click {
    pub(crate) fn resolve(&self, now: u64) -> Option<ResolvedClick> {
        let s = self.target.visible(now)?;
        let scale = self.target.action_scale;
        if s.epoch != self.epoch || !scale.is_finite() || scale < 1.0 {
            return None;
        }
        let (x, y) = s.last.center();
        let physical = if scale == 1.0 {
            (x, y)
        } else {
            let axis = |value: i32| {
                let scaled = (f64::from(value) * scale).round();
                (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&scaled).then_some(scaled as i32)
            };
            (axis(x)?, axis(y)?)
        };
        Some(ResolvedClick { measured: s.last, physical })
    }
    /// Keep publication serialized with the short inline device submission.
    pub(crate) fn submit(
        &self,
        kernel: &crate::Kernel,
        resolved: ResolvedClick,
        now: u64,
        start: impl FnOnce(u64) -> bool,
    ) -> Option<bool> {
        let hit = resolved.measured;
        if self.target.algorithm_live.as_ref().is_some_and(|live| !live.load(Ordering::SeqCst)) {
            return None;
        }
        let frame = (self.latest)()?;
        let snapshot = self.target.snapshot.upgrade()?;
        let s = snapshot.try_lock().ok()?;
        if s.epoch != self.epoch
            || s.state != State::Visible
            || s.last != hit
            || frame.sequence() != hit.frame
            || frame.captured_us() != hit.captured_us
        {
            return None;
        }
        self.target
            .icon
            .recheck(hit, &frame, now, self.target.age)?;
        let mut until = hit.captured_us.saturating_add(self.target.age);
        if let Some(check) = &self.target.click_evidence {
            until = until.min(check(kernel, now, hit.center())?);
        }
        Some(start(until))
    }
}

pub struct Tracker {
    reference: TrackRef,
    snapshot: Arc<Mutex<Snapshot>>,
    policy: Policy,
    predictor: Box<dyn Predictor>,
    identity: Option<(IdentitySource, Identity)>,
    region: Roi,
    previous: Option<Detection>,
    seen: (u64, u64),
    prior: Vec<Detection>,
    current: Vec<Detection>,
}

fn scan(icon: &Icon, frame: &Frame, region: Roi, hits: &mut Vec<Detection>) -> Option<()> {
    hits.clear();
    icon.scan(frame, region, |hit| {
        hits.push(hit);
        hits.len() <= 64
    })?;
    (hits.len() <= 64).then_some(())
}
fn distance(a: (i32, i32), b: (i32, i32)) -> u32 {
    a.0.abs_diff(b.0).max(a.1.abs_diff(b.1))
}
impl Tracker {
    /// The host supplies a granted frame, selected center and immutable policy.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        owner: Handle,
        icon: Arc<Icon>,
        region: Roi,
        frame: &Frame,
        center: (i32, i32),
        policy: Policy,
        predictor: impl Predictor + 'static,
        source: Option<IdentitySource>,
    ) -> Option<Self> {
        let mut prior = Vec::new();
        scan(&icon, frame, region, &mut prior)?;
        let last = *prior.iter().find(|d| d.center() == center)?;
        let identity = if let Some(source) = source {
            let key = source(frame, last.bounds)?;
            if prior
                .iter()
                .any(|d| *d != last && source(frame, d.bounds) == Some(key))
            {
                return None;
            }
            Some((source, key))
        } else {
            None
        };
        let snapshot = Arc::new(Mutex::new(Snapshot {
            state: State::Visible,
            last,
            epoch: 0,
        }));
        let reference = TrackRef {
            owner,
            snapshot: Arc::downgrade(&snapshot),
            icon,
            age: policy.max_age_us,
            identity: identity.as_ref().map(|(_, key)| *key),
            action_scale: 1.0,
            click_evidence: None,
            algorithm: None,
            algorithm_live: None,
        };
        Some(Self {
            reference,
            snapshot,
            policy,
            predictor: Box::new(predictor),
            identity,
            region,
            previous: None,
            seen: (last.frame, last.captured_us),
            prior,
            current: Vec::new(),
        })
    }
    /// Production binding path: instantiate the tracker and ask the predictor
    /// for an initial prediction on the selected frame. A predictor that
    /// returns None or a center farther than the host's immutable
    /// max_error_px is vetoed before any binding/reference becomes visible.
    /// The host still clicks only the measured candidate center, never the
    /// predicted coordinate. The legacy start() keeps its original behavior
    /// for direct trusted callers/tests.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_prediction_check(
        owner: Handle,
        icon: Arc<Icon>,
        region: Roi,
        frame: &Frame,
        center: (i32, i32),
        policy: Policy,
        mut predictor: impl Predictor + 'static,
        source: Option<IdentitySource>,
    ) -> Option<Self> {
        let mut initial = Vec::new();
        scan(&icon, frame, region, &mut initial)?;
        let last = *initial.iter().find(|d| d.center() == center)?;
        let history = History { previous: None, last, now_us: last.captured_us };
        let predicted = predictor.predict(history, &initial)?;
        if distance(predicted, center) > policy.max_error_px {
            return None;
        }
        Self::start(owner, icon, region, frame, center, policy, predictor, source)
    }
    pub fn reference(&self) -> TrackRef {
        self.reference.clone()
    }
    /// An independent, read-only motion sensor bound to this target.
    pub fn motion_sensor(&self) -> MotionSensor {
        MotionSensor::new(self.reference(), self.region, self.policy.speed_px_s,
            self.policy.max_gap_us, self.policy.max_gap_us)
    }
    /// Host-producer controlled write of the algorithm chosen for this
    /// tracker and its live registry token. Unlike mutating a clone returned
    /// by reference(), this updates the tracker's own reference so vision_feed
    /// can observe revocation on the next frame and unbind the right variant.
    pub(crate) fn assign_css_view(
        &mut self,
        algorithm: TrackAlgorithmId,
        live: Arc<AtomicBool>,
        dpr: f64,
        evidence: ClickEvidence,
    ) {
        self.reference.action_scale = dpr;
        self.reference.click_evidence = Some(evidence);
        self.reference.assign_algorithm(algorithm, live);
    }
    pub fn state(&self) -> State {
        self.snapshot.lock().unwrap().state
    }

    /// Out-of-order observations from the same source cannot rewind state.
    pub fn observe(&mut self, frame: &Frame) -> State {
        let mut s = *self.snapshot.lock().unwrap();
        if matches!(s.state, State::Lost | State::Ambiguous) {
            return s.state;
        }
        let seq = frame.sequence();
        let at = frame.captured_us();
        let state = if frame.pool_id != s.last.pool_id {
            State::Lost
        } else if seq <= self.seen.0 {
            return s.state;
        } else if at < self.seen.1
            || at - s.last.captured_us > self.policy.max_gap_us
            || scan(&self.reference.icon, frame, self.region, &mut self.current).is_none()
        {
            State::Lost
        } else if self.identity.is_none() && seq != self.seen.0 + 1 {
            State::Ambiguous
        } else {
            match self.associate(frame, s) {
                Err(state) => state,
                Ok(hit) => {
                    self.previous = Some(s.last);
                    s.last = hit;
                    std::mem::swap(&mut self.prior, &mut self.current);
                    State::Visible
                }
            }
        };
        if s.state == State::Visible
            && (state != State::Visible || seq.checked_sub(self.seen.0) != Some(1))
        {
            s.epoch += 1;
        }
        s.state = state;
        self.seen = (seq, at);
        *self.snapshot.lock().unwrap() = s;
        state
    }

    fn associate(&mut self, frame: &Frame, s: Snapshot) -> Result<Detection, State> {
        let now_us = frame.captured_us();
        let last = s.last;
        let reachable = |a, b| self.policy.reaches(a, b);
        let mut eligible = self
            .current
            .iter()
            .copied()
            .filter(|&d| match &self.identity {
                Some((source, key)) => source(frame, d.bounds) == Some(*key),
                None => reachable(last, d),
            });
        let Some(hit) = eligible.next() else {
            return Err(State::Occluded);
        };
        if eligible.next().is_some() {
            return Err(State::Ambiguous);
        }
        if self.identity.is_none()
            && (s.state == State::Occluded
                || self
                    .prior
                    .iter()
                    .any(|&other| other != last && reachable(other, hit)))
        {
            return Err(State::Ambiguous);
        }
        if !reachable(last, hit) {
            return Err(State::Lost);
        }
        let predicted = self
            .predictor
            .predict(
                History {
                    previous: self.previous,
                    last,
                    now_us,
                },
                &self.current,
            )
            .ok_or(State::Occluded)?;
        if distance(predicted, hit.center()) > self.policy.max_error_px {
            return Err(State::Occluded);
        }
        Ok(hit)
    }
}

/// Continuous tracking on the same state machine and reference type as
/// `Tracker`. A bounded trajectory replaces the two-frame comparison, trusted
/// identity re-acquires a target after occlusion, and reviewed detection or
/// prediction code sits behind narrow traits that can only withhold evidence.
pub mod continuous {
    use super::{Identity, IdentitySource, Method, Snapshot, State, TrackRef, distance};
    use crate::{
        Handle,
        frames::Frame,
        roi::Roi,
        vision::{Detection, Icon},
    };
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    /// More same-kind candidates than this cannot be told apart by the host.
    pub const MAX_CANDIDATES: usize = 64;
    /// Longest window the trajectory arithmetic is defined for.
    const MAX_WINDOW_US: u64 = 3_600_000_000;
    const MAX_TRAJECTORY: usize = 64;

    /// One confirmed observation: where the target was measured, and when.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Fix {
        pub center: (i32, i32),
        pub captured_us: u64,
    }

    /// Host policy. Detection and prediction code can withhold evidence, never loosen it.
    #[derive(Clone, Copy, Debug)]
    pub struct ContinuousPolicy {
        /// Physical upper bound per axis, including measurement uncertainty.
        pub speed_px_s: u32,
        /// Occlusion window, and the longest interval since the last confirmation.
        pub max_gap_us: u64,
        /// Click freshness.
        pub max_age_us: u64,
        /// Predictor can veto a match but cannot enlarge the physical bound.
        pub max_error_px: u32,
        /// Deviation from the trajectory prediction that holds an observation back.
        pub outlier_px: u32,
        /// Observation interval above which the reachable range is relaxed.
        pub skip_us: u64,
        /// Confirmed fixes kept for the velocity estimate.
        pub trajectory_len: usize,
    }
    impl ContinuousPolicy {
        fn valid(&self) -> bool {
            self.speed_px_s > 0
                && self.max_gap_us > 0
                && self.max_gap_us <= MAX_WINDOW_US
                && self.skip_us < self.max_gap_us
                && (2..=MAX_TRAJECTORY).contains(&self.trajectory_len)
        }
    }

    /// Read-only view of one track for a reviewed predictor. A pending outlier
    /// never appears here, and nothing in this view can widen an identity check.
    pub struct Track<'a> {
        /// Confirmed fixes, oldest first.
        pub fixes: &'a [Fix],
        /// Capture time of the frame being judged.
        pub now_us: u64,
    }

    /// Reviewed detection code. It sees one granted frame and region and can
    /// only report boxes that were really measured in that frame.
    pub trait Detector: Send {
        /// `out` is empty on entry and must hold only this frame's boxes on return.
        /// `None` means the source could not be read; an empty `out` means nothing matched.
        fn detect(&mut self, frame: &Frame, region: Roi, out: &mut Vec<Detection>) -> Option<()>;
    }
    impl Detector for Box<dyn Detector> {
        fn detect(&mut self, frame: &Frame, region: Roi, out: &mut Vec<Detection>) -> Option<()> {
            (**self).detect(frame, region, out)
        }
    }

    /// Reviewed prediction code. It may veto an observation that already passed
    /// every identity check. It cannot select another candidate, widen the
    /// physical bound or publish its own coordinates.
    pub trait Predictor: Send {
        /// Predicted center at `track.now_us`, or `None` to veto.
        fn predict(&mut self, track: &Track, candidates: &[Detection]) -> Option<(i32, i32)>;
    }
    impl Predictor for Box<dyn Predictor> {
        fn predict(&mut self, track: &Track, candidates: &[Detection]) -> Option<(i32, i32)> {
            (**self).predict(track, candidates)
        }
    }

    /// The built-in detector: fixed-scale template matching inside the region.
    pub struct IconDetector {
        icon: Arc<Icon>,
    }
    impl IconDetector {
        pub fn new(icon: Arc<Icon>) -> Self {
            Self { icon }
        }
    }
    impl Detector for IconDetector {
        fn detect(&mut self, frame: &Frame, region: Roi, out: &mut Vec<Detection>) -> Option<()> {
            self.icon.scan(frame, region, |hit| {
                out.push(hit);
                out.len() <= MAX_CANDIDATES
            })?;
            (out.len() <= MAX_CANDIDATES).then_some(())
        }
    }

    impl Predictor for Method {
        fn predict(&mut self, track: &Track, _: &[Detection]) -> Option<(i32, i32)> {
            let last = track.fixes.last()?;
            match self {
                Method::LastPosition => Some(last.center),
                Method::ConstantVelocity => {
                    extrapolate(track.fixes, track.now_us).or(Some(last.center))
                }
            }
        }
    }

    /// Least-squares line through the confirmed fixes, per axis, in px per µs.
    #[derive(Clone, Copy)]
    struct Slope {
        x: i128,
        y: i128,
        den: i128,
    }
    fn div_round(num: i128, den: i128) -> i128 {
        (2 * num + den).div_euclid(2 * den)
    }
    /// Velocity over the whole window, not the last two fixes. Times are taken
    /// relative to the oldest fix, so the sums stay far inside `i128`.
    fn fit_slices(first: &[Fix], second: &[Fix]) -> Option<Slope> {
        let n = first.len() + second.len();
        if n < 2 {
            return None;
        }
        let origin = first.first().or_else(|| second.first())?.captured_us;
        let (mut st, mut stt, mut sx, mut sy, mut stx, mut sty) =
            (0i128, 0i128, 0i128, 0i128, 0i128, 0i128);
        for f in first.iter().chain(second.iter()) {
            let t = i128::from(f.captured_us.checked_sub(origin)?);
            let (x, y) = (i128::from(f.center.0), i128::from(f.center.1));
            st += t;
            stt += t * t;
            sx += x;
            sy += y;
            stx += t * x;
            sty += t * y;
        }
        let n = n as i128;
        let den = n * stt - st * st;
        (den > 0).then_some(Slope {
            x: n * stx - st * sx,
            y: n * sty - st * sy,
            den,
        })
    }
    /// Center expected at `now_us`, anchored on the last confirmed fix. `None`
    /// when the fixes carry no velocity yet.
    fn extrapolate(fixes: &[Fix], now_us: u64) -> Option<(i32, i32)> {
        let last = fixes.last()?;
        let slope = fit_slices(fixes, &[])?;
        let dt = i128::from(now_us.checked_sub(last.captured_us)?);
        let project = |anchor: i32, num: i128| {
            i32::try_from(i128::from(anchor) + div_round(num * dt, slope.den)).ok()
        };
        Some((
            project(last.center.0, slope.x)?,
            project(last.center.1, slope.y)?,
        ))
    }
    fn within(a: (i32, i32), b: (i32, i32), reach: u128) -> bool {
        u128::from(distance(a, b)) <= reach
    }
    fn fix(detection: Detection) -> Fix {
        Fix {
            center: detection.center(),
            captured_us: detection.captured_us,
        }
    }
    /// Run the reviewed detector and keep only boxes that belong to this frame.
    fn detect(
        detector: &mut dyn Detector,
        region: Roi,
        frame: &Frame,
        out: &mut Vec<Detection>,
    ) -> Option<()> {
        out.clear();
        detector.detect(frame, region, out)?;
        let sound = out.len() <= MAX_CANDIDATES
            && out.iter().all(|d| {
                d.pool_id == frame.pool_id
                    && d.frame == frame.sequence()
                    && d.captured_us == frame.captured_us()
                    && region.contains(d.bounds)
            });
        sound.then_some(())
    }

    /// Bounded ring of confirmed fixes.
    struct Trajectory {
        fixes: VecDeque<Fix>,
        capacity: usize,
    }
    impl Trajectory {
        fn new(capacity: usize, first: Fix) -> Self {
            let mut fixes = VecDeque::with_capacity(capacity);
            fixes.push_back(first);
            Self { fixes, capacity }
        }
        fn push(&mut self, fix: Fix) {
            if self.fixes.len() == self.capacity {
                self.fixes.pop_front();
            }
            self.fixes.push_back(fix);
        }
        /// A confirmed maneuver starts a new motion regime: nothing older fits it.
        fn rebase(&mut self, from: Fix, to: Fix) {
            self.fixes.clear();
            self.push(from);
            self.push(to);
        }
        fn contiguous(&mut self) -> &[Fix] {
            self.fixes.make_contiguous()
        }
    }

    enum Accept {
        /// Continues the current trajectory.
        Observed(Detection),
        /// Confirms a held outlier and rebases the trajectory on it.
        Maneuver(Detection),
    }

    pub struct ContinuousTracker {
        reference: TrackRef,
        snapshot: Arc<Mutex<Snapshot>>,
        policy: ContinuousPolicy,
        detector: Box<dyn Detector>,
        predictor: Box<dyn Predictor>,
        identity: Option<(IdentitySource, Identity)>,
        region: Roi,
        track: Trajectory,
        pending: Option<Detection>,
        /// Detections of the last confirmed frame.
        prior: Vec<Detection>,
        /// Detections of the frame that held the outlier.
        held: Vec<Detection>,
        current: Vec<Detection>,
        /// Trusted identity of every current candidate, in the same order.
        ids: Vec<Option<Identity>>,
        seen: (u64, u64),
    }

    impl ContinuousTracker {
        /// The host supplies a granted frame, selected center, immutable policy
        /// and the reviewed detector and predictor.
        #[allow(clippy::too_many_arguments)]
        pub fn start(
            owner: Handle,
            icon: Arc<Icon>,
            region: Roi,
            frame: &Frame,
            center: (i32, i32),
            policy: ContinuousPolicy,
            detector: impl Detector + 'static,
            predictor: impl Predictor + 'static,
            source: Option<IdentitySource>,
        ) -> Option<Self> {
            if !policy.valid() {
                return None;
            }
            let mut detector = Box::new(detector);
            let mut prior = Vec::new();
            detect(&mut *detector, region, frame, &mut prior)?;
            let last = *prior.iter().find(|d| d.center() == center)?;
            let identity = match source {
                Some(source) => {
                    let key = source(frame, last.bounds)?;
                    if prior
                        .iter()
                        .any(|d| *d != last && source(frame, d.bounds) == Some(key))
                    {
                        return None;
                    }
                    Some((source, key))
                }
                None => None,
            };
            let snapshot = Arc::new(Mutex::new(Snapshot {
                state: State::Visible,
                last,
                epoch: 0,
            }));
            let reference = TrackRef {
                owner,
                snapshot: Arc::downgrade(&snapshot),
                icon,
                age: policy.max_age_us,
                identity: identity.as_ref().map(|(_, key)| *key),
                action_scale: 1.0,
                click_evidence: None,
                algorithm: None,
                algorithm_live: None,
            };
            Some(Self {
                reference,
                snapshot,
                policy,
                detector,
                predictor: Box::new(predictor),
                identity,
                region,
                track: Trajectory::new(policy.trajectory_len, fix(last)),
                pending: None,
                prior,
                held: Vec::new(),
                current: Vec::new(),
                ids: Vec::new(),
                seen: (frame.sequence(), frame.captured_us()),
            })
        }
        pub fn reference(&self) -> TrackRef {
            self.reference.clone()
        }
        /// The sensor also resets when a sample interval exceeds the skip threshold.
        pub fn motion_sensor(&self) -> super::MotionSensor {
            super::MotionSensor::new(self.reference(), self.region, self.policy.speed_px_s,
                self.policy.skip_us, self.policy.max_gap_us)
        }
        pub fn state(&self) -> State {
            self.snapshot.lock().unwrap().state
        }
        /// Trusted identity this tracker is bound to, if the host supplied a source.
        pub fn identity(&self) -> Option<Identity> {
            self.identity.as_ref().map(|(_, key)| *key)
        }
        /// Last confirmed, measured center.
        pub fn position(&self) -> (i32, i32) {
            self.snapshot.lock().unwrap().last.center()
        }
        /// Velocity estimated from the trajectory, in px/s per axis, rounded.
        pub fn velocity_px_s(&self) -> Option<(i64, i64)> {
            let (first, second) = self.track.fixes.as_slices();
            let slope = fit_slices(first, second)?;
            let per_second = |num: i128| i64::try_from(div_round(num * 1_000_000, slope.den)).ok();
            Some((per_second(slope.x)?, per_second(slope.y)?))
        }
        /// Confirmed fixes, oldest first.
        pub fn trajectory(&mut self) -> &[Fix] {
            self.track.contiguous()
        }
        /// Observation held back as an outlier, awaiting a second observation.
        pub fn pending(&self) -> Option<Detection> {
            let s = self.snapshot.lock().unwrap();
            (!matches!(s.state, State::Lost | State::Ambiguous))
                .then_some(self.pending)
                .flatten()
        }

        /// Out-of-order observations from the same source cannot rewind state.
        pub fn observe(&mut self, frame: &Frame) -> State {
            let mut s = *self.snapshot.lock().unwrap();
            if matches!(s.state, State::Lost | State::Ambiguous) {
                return s.state;
            }
            let seq = frame.sequence();
            let at = frame.captured_us();
            let state = if frame.pool_id != s.last.pool_id {
                State::Lost
            } else if seq <= self.seen.0 {
                return s.state;
            } else if at < self.seen.1
                || at - s.last.captured_us > self.policy.max_gap_us
                || detect(&mut *self.detector, self.region, frame, &mut self.current).is_none()
            {
                State::Lost
            } else {
                match self.associate(frame, &s) {
                    Err(state) => state,
                    Ok(accept) => {
                        let hit = match accept {
                            Accept::Observed(hit) => {
                                self.track.push(fix(hit));
                                hit
                            }
                            Accept::Maneuver(hit) => {
                                let from = self.pending.take().map(fix).unwrap_or(fix(hit));
                                self.track.rebase(from, fix(hit));
                                hit
                            }
                        };
                        s.last = hit;
                        std::mem::swap(&mut self.prior, &mut self.current);
                        self.pending = None;
                        State::Visible
                    }
                }
            };
            if s.state == State::Visible
                && (state != State::Visible || seq.checked_sub(self.seen.0) != Some(1))
            {
                s.epoch += 1;
            }
            s.state = state;
            self.seen = (seq, at);
            *self.snapshot.lock().unwrap() = s;
            state
        }

        fn reach(&self, now: u64, from: u64) -> u128 {
            (u128::from(self.policy.speed_px_s) * u128::from(now - from)).div_ceil(1_000_000)
        }
        fn predicted(&mut self, now: u64) -> Option<(i32, i32)> {
            extrapolate(self.track.contiguous(), now)
        }
        fn motion_ok(&self, predicted: Option<(i32, i32)>, center: (i32, i32)) -> bool {
            predicted.is_none_or(|p| distance(p, center) <= self.policy.outlier_px)
        }
        fn vetoed(&mut self, hit: Detection, now: u64) -> bool {
            let track = Track {
                fixes: self.track.contiguous(),
                now_us: now,
            };
            let Some(predicted) = self.predictor.predict(&track, &self.current) else {
                return true;
            };
            distance(predicted, hit.center()) > self.policy.max_error_px
        }
        /// Hold an outlier back. The frame it came from becomes the frame other
        /// same-kind targets are measured against.
        fn hold(&mut self, hit: Detection) {
            self.pending = Some(hit);
            std::mem::swap(&mut self.held, &mut self.current);
        }
        /// Another same-kind target of the reference frame could also be at `hit`.
        fn contested(
            &self,
            hit: Detection,
            anchor: Detection,
            frame: &[Detection],
            reach: u128,
        ) -> bool {
            frame
                .iter()
                .any(|&other| other != anchor && within(other.center(), hit.center(), reach))
        }

        fn associate(&mut self, frame: &Frame, s: &Snapshot) -> Result<Accept, State> {
            let now = frame.captured_us();
            let reach = self.reach(now, s.last.captured_us);
            // A skipped frame makes the prediction unreliable: the reachable
            // range is relaxed, the identity requirements are not.
            let skipped = now - self.seen.1 > self.policy.skip_us;
            match self
                .identity
                .as_ref()
                .map(|(source, key)| (source.clone(), *key))
            {
                Some((source, key)) => {
                    self.associate_trusted(frame, s, &source, key, reach, skipped)
                }
                None => self.associate_visual(s, now, reach, skipped),
            }
        }

        fn associate_trusted(
            &mut self,
            frame: &Frame,
            s: &Snapshot,
            source: &IdentitySource,
            key: Identity,
            reach: u128,
            skipped: bool,
        ) -> Result<Accept, State> {
            let now = frame.captured_us();
            let last = s.last;
            // One query per candidate and frame.
            self.ids.clear();
            self.ids
                .extend(self.current.iter().map(|d| source(frame, d.bounds)));
            let mut matching = self
                .current
                .iter()
                .copied()
                .zip(&self.ids)
                .filter(|(_, id)| **id == Some(key))
                .map(|(d, _)| d);
            let Some(hit) = matching.next() else {
                // Nothing carries the bound identity. A different namespace means
                // the page or application instance changed. Anything else at the
                // tracked place is a mismatch or a missing identity. Neither
                // falls back to pixels.
                let renamed = self
                    .ids
                    .iter()
                    .flatten()
                    .any(|i| i.namespace != key.namespace);
                let occupied = self
                    .current
                    .iter()
                    .any(|&d| within(d.center(), last.center(), reach));
                self.pending = None;
                return Err(if renamed || occupied {
                    State::Lost
                } else {
                    State::Occluded
                });
            };
            if matching.next().is_some() {
                return Err(State::Ambiguous);
            }
            if !within(hit.center(), last.center(), reach) {
                return Err(State::Lost);
            }
            let predicted = self.predicted(now);
            let accept = if s.state == State::Visible {
                if !skipped && !self.motion_ok(predicted, hit.center()) {
                    self.hold(hit);
                    return Err(State::Occluded);
                }
                Accept::Observed(hit)
            } else if let Some(p) = self.pending {
                if skipped || self.motion_ok(predicted, hit.center()) {
                    Accept::Observed(hit)
                } else if within(hit.center(), p.center(), self.reach(now, p.captured_us)) {
                    Accept::Maneuver(hit)
                } else {
                    self.hold(hit);
                    return Err(State::Occluded);
                }
            } else {
                // Re-acquisition: the trusted identity is back inside the window.
                Accept::Observed(hit)
            };
            if self.vetoed(hit, now) {
                return Err(State::Occluded);
            }
            Ok(accept)
        }

        fn associate_visual(
            &mut self,
            s: &Snapshot,
            now: u64,
            reach: u128,
            skipped: bool,
        ) -> Result<Accept, State> {
            let last = s.last;
            let mut near = self
                .current
                .iter()
                .copied()
                .filter(|&d| within(d.center(), last.center(), reach));
            let first = near.next();
            let many = near.next().is_some();
            let predicted = self.predicted(now);
            if s.state == State::Occluded {
                if let Some(p) = self.pending {
                    let reach_held = self.reach(now, p.captured_us);
                    let mut near_held = self
                        .current
                        .iter()
                        .copied()
                        .filter(|&d| within(d.center(), p.center(), reach_held));
                    if let Some(hit) = near_held.next() {
                        if near_held.next().is_some()
                            || self.contested(hit, p, &self.held, reach_held)
                        {
                            return Err(State::Ambiguous);
                        }
                        let accept = if skipped || self.motion_ok(predicted, hit.center()) {
                            Accept::Observed(hit)
                        } else {
                            Accept::Maneuver(hit)
                        };
                        if self.vetoed(hit, now) {
                            return Err(State::Occluded);
                        }
                        return Ok(accept);
                    }
                    self.pending = None;
                }
                // Pixels alone cannot rebind a reference after the target was gone.
                let Some(hit) = first else {
                    return Err(State::Occluded);
                };
                return Err(if many || self.contested(hit, last, &self.prior, reach) {
                    State::Ambiguous
                } else {
                    State::Lost
                });
            }
            let Some(hit) = first else {
                return Err(State::Occluded);
            };
            if many || self.contested(hit, last, &self.prior, reach) {
                return Err(State::Ambiguous);
            }
            if !skipped && !self.motion_ok(predicted, hit.center()) {
                self.hold(hit);
                return Err(State::Occluded);
            }
            if self.vetoed(hit, now) {
                return Err(State::Occluded);
            }
            Ok(Accept::Observed(hit))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn fit_slices_matches_contiguous_across_wrapped_deque() {
            let mut traj = Trajectory::new(
                4,
                Fix {
                    center: (0, 0),
                    captured_us: 0,
                },
            );
            for i in 1..=6u64 {
                traj.push(Fix {
                    center: ((i * 10) as i32, (i * 20) as i32),
                    captured_us: i * 1_000_000,
                });
            }
            let contiguous: Vec<Fix> = traj.fixes.iter().copied().collect();
            let (a, b) = traj.fixes.as_slices();
            assert!(!a.is_empty() && !b.is_empty(), "test requires wrapped ring");
            let s_split = fit_slices(a, b).unwrap();
            let s_flat = fit_slices(&contiguous, &[]).unwrap();
            assert_eq!((s_split.x, s_split.y, s_split.den), (s_flat.x, s_flat.y, s_flat.den));
        }
    }
}
