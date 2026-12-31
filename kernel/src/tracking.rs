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
pub mod continuous;
