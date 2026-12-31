//! Optional short-horizon motion estimates in the track's image coordinates.
//! The sensor can only read the current binding. It cannot confirm a detection,
//! extend an evidence deadline or supply a device target.

use super::{Detection, Snapshot, TrackRef, Tracker};
use crate::roi::Roi;

/// An advisory projection from one confirmed observation. All positions are
/// in the source frame's coordinate system. Times use its microsecond clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Forecast {
    pub frame: u64,
    pub captured_us: u64,
    pub measured: (i32, i32),
    pub target_us: u64,
    pub predicted: (i32, i32),
    pub velocity_px_s: (i64, i64),
    /// Measured minus expected position at this capture, before correction.
    /// The first velocity estimate has no previous prediction to compare.
    pub residual_px: Option<(i64, i64)>,
}

#[derive(Clone, Copy)]
struct Estimate {
    x: Axis,
    y: Axis,
    residual: Option<(i64, i64)>,
    interval_us: u64,
}

impl Tracker {
    /// Project from the last two confirmed captures of this tracker, even if
    /// the caller did not poll at capture time. Both fixes must still be fresh.
    /// This one-shot estimate has no filter history or prior residual.
    pub fn forecast_latest_pair(&self, now_us: u64, target_us: u64) -> Option<Forecast> {
        let old = self.previous?;
        if target_us <= now_us || now_us.checked_sub(old.captured_us)? > self.reference.age {
            return None;
        }
        let current = self.reference.visible(now_us)?;
        // observe saves the preceding confirmed detection on association.
        // After occlusion or a skipped capture it cannot pass update's
        // consecutive-frame check until two new fixes have been confirmed.
        let pair = self.motion_sensor();
        let estimate = pair.update(old, current.last)?;
        pair.project(current, target_us, estimate)
    }
}

/// Sample after each confirmed frame. All filter state belongs to this reader.
/// Creating or polling a sensor never runs either the detector or the predictor.
pub struct MotionSensor {
    source: TrackRef,
    smooth: bool,
    region: Roi,
    speed_px_s: u32,
    max_interval_us: u64,
    max_horizon_us: u64,
    last: Option<Snapshot>,
    estimate: Option<Estimate>,
    last_read_us: u64,
}

impl MotionSensor {
    pub(super) fn new(
        source: TrackRef,
        region: Roi,
        speed_px_s: u32,
        max_interval_us: u64,
        max_gap_us: u64,
    ) -> Self {
        Self {
            max_horizon_us: source.age.min(max_gap_us),
            source,
            smooth: false,
            region,
            speed_px_s,
            max_interval_us,
            last: None,
            estimate: None,
            last_read_us: 0,
        }
    }

    /// Prefer less jitter at the cost of lag on abrupt changes. This starts a
    /// fresh reader with alpha-beta gains 3/4 (position) and 1/4 (velocity).
    /// The default mode follows the latest measured center and resets velocity
    /// immediately on a stop or reversal.
    pub fn smoothed(mut self) -> Self {
        self.smooth = true;
        self.last = None;
        self.estimate = None;
        self
    }

    // A name, target identity and algorithm version can all recur after a
    // rebind. Only the original tracker owns this exact snapshot.
    pub(crate) fn follows(&self, tracker: &super::Tracker, published: &TrackRef, owner: crate::Handle) -> bool {
        self.source.owner == owner
            && self.source.snapshot.ptr_eq(&tracker.reference.snapshot)
            && self.source.snapshot.ptr_eq(&published.snapshot)
    }

    pub(crate) fn confirms_view(&self, frame: &crate::frames::Frame, kernel: &crate::Kernel, now: u64) -> Option<()> {
        let hit = self.source.visible(now)?.last;
        if hit.pool_id != frame.pool_id || hit.frame != frame.sequence() || hit.captured_us != frame.captured_us() {
            return None;
        }
        (self.source.click_evidence.as_ref()?)(kernel, now, hit.center())?;
        Some(())
    }

    /// Ingest the visible fix and estimate a future center. Polling the same
    /// frame for multiple horizons never feeds a prediction back as a fix.
    /// A new stream, missing frame or non-increasing capture time needs a new
    /// pair. Forecasts are bounded by three sample intervals, the track's
    /// freshness and gap limits, the speed limit and its observation region.
    pub fn forecast(&mut self, now_us: u64, target_us: u64) -> Option<Forecast> {
        if target_us <= now_us || now_us < self.last_read_us {
            return None;
        }
        self.last_read_us = now_us;
        let Some(current) = self.source.visible(now_us) else {
            self.last = None;
            self.estimate = None;
            return None;
        };
        if self
            .last
            .is_none_or(|old| old.last.frame != current.last.frame || old.epoch != current.epoch)
        {
            self.estimate = self
                .last
                .filter(|old| old.epoch == current.epoch)
                .and_then(|old| self.update(old.last, current.last));
            self.last = Some(current);
        }
        self.project(current, target_us, self.estimate?)
    }

    /// Resolve a previously sampled estimate for the very next capture.
    ///
    /// Call [`Self::forecast`] on each confirmed fix. Before feeding the next
    /// frame to the tracker, pass only its sequence and capture timestamp.
    /// The capture must follow that poll, and the same fix must still be
    /// visible at processing time. Gaps above a continuous track's skip
    /// threshold are rejected. A delayed poll never extends the horizon.
    /// The caller checks that the frame belongs to the same stream and
    /// scene. This reads no pixels, advances no filter and grants no access.
    pub fn forecast_for_capture(
        &self,
        now_us: u64,
        sequence: u64,
        captured_us: u64,
    ) -> Option<Forecast> {
        let prior = self.last?;
        if captured_us <= self.last_read_us
            || captured_us > now_us
            || sequence != prior.last.frame.checked_add(1)?
            || captured_us.checked_sub(prior.last.captured_us)? > self.max_interval_us
        {
            return None;
        }
        let visible = self.source.visible(now_us)?;
        if visible.epoch != prior.epoch || visible.last != prior.last {
            return None;
        }
        self.project(prior, captured_us, self.estimate?)
    }

    fn project(&self, current: Snapshot, target_us: u64, estimate: Estimate) -> Option<Forecast> {
        let dt = target_us.checked_sub(current.last.captured_us)?;
        if dt > self.max_horizon_us || dt > estimate.interval_us.saturating_mul(3) {
            return None;
        }
        let measured = current.last.center();
        let x = i32::try_from(estimate.x.project(measured.0, dt, self.speed_px_s)).ok()?;
        let y = i32::try_from(estimate.y.project(measured.1, dt, self.speed_px_s)).ok()?;
        if !self.region.contains(Roi::new(x, y, 1, 1)?) {
            return None;
        }
        Some(Forecast {
            frame: current.last.frame,
            captured_us: current.last.captured_us,
            measured,
            target_us,
            predicted: (x, y),
            velocity_px_s: (estimate.x.velocity, estimate.y.velocity),
            residual_px: estimate.residual,
        })
    }

    fn update(&self, old: Detection, new: Detection) -> Option<Estimate> {
        let dt = new.captured_us.checked_sub(old.captured_us)?;
        if old.pool_id != new.pool_id
            || old.frame.checked_add(1) != Some(new.frame)
            || dt == 0
            || dt > self.max_interval_us
        {
            return None;
        }
        let (x0, y0) = old.center();
        let (x, y) = new.center();
        let residual = if let Some(prior) = self.estimate {
            Some((
                i64::try_from(i128::from(x) - prior.x.project(x0, dt, self.speed_px_s)).ok()?,
                i64::try_from(i128::from(y) - prior.y.project(y0, dt, self.speed_px_s)).ok()?,
            ))
        } else {
            None
        };
        let axis = |a: i32, b: i32, previous| {
            let delta = (i128::from(b) - i128::from(a)) * SCALE;
            Axis::update(previous, delta, dt, self.speed_px_s, self.smooth)
        };
        Some(Estimate {
            x: axis(x0, x, self.estimate.map(|s| s.x)),
            y: axis(y0, y, self.estimate.map(|s| s.y)),
            residual,
            interval_us: dt,
        })
    }
}

// A subpixel offset from the latest measured center keeps the filter causal
// even at varying capture intervals. px/s times microseconds gives micropixels.
const SCALE: i128 = 1_000_000;

#[derive(Clone, Copy)]
struct Axis {
    velocity: i64,
    offset: i128,
}

impl Axis {
    fn displacement(self, dt: u64) -> i128 {
        self.offset + i128::from(self.velocity) * i128::from(dt)
    }

    fn project(self, position: i32, dt: u64, limit: u32) -> i128 {
        // Keep even a smoothed anchor inside the same per-axis reach as the
        // observed center, including for a very short query horizon.
        let radius = (i128::from(limit) * i128::from(dt) + SCALE - 1) / SCALE;
        i128::from(position) + round(self.displacement(dt), SCALE).clamp(-radius, radius)
    }

    fn update(previous: Option<Self>, delta: i128, dt: u64, limit: u32, smooth: bool) -> Self {
        let bound = i128::from(limit);
        let observed = round(delta, i128::from(dt)).clamp(-bound, bound) as i64;
        if let Some(prior) = previous {
            if smooth {
                let error = delta - prior.displacement(dt);
                let velocity = i128::from(prior.velocity) + round(error, 4 * i128::from(dt));
                return Self {
                    velocity: velocity.clamp(-bound, bound) as i64,
                    offset: -round(error, 4),
                };
            }
            // Anchor on the newest measurement. Blend only like-signed speeds
            // so that a stop or reversal takes effect immediately.
            if prior.velocity.signum() == observed.signum() {
                return Self {
                    velocity: (prior.velocity + observed) / 2,
                    offset: 0,
                };
            }
        }
        Self {
            velocity: observed,
            offset: 0,
        }
    }
}

// Nearest pixel, with symmetric ties. Velocity never exceeds a u32 bound.
fn round(n: i128, d: i128) -> i128 {
    n.signum() * ((n.abs() + d / 2) / d)
}
