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
        super::MotionSensor::new(
            self.reference(),
            self.region,
            self.policy.speed_px_s,
            self.policy.skip_us,
            self.policy.max_gap_us,
        )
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
            Some((source, key)) => self.associate_trusted(frame, s, &source, key, reach, skipped),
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
                    if near_held.next().is_some() || self.contested(hit, p, &self.held, reach_held)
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
        assert_eq!(
            (s_split.x, s_split.y, s_split.den),
            (s_flat.x, s_flat.y, s_flat.den)
        );
    }
}
