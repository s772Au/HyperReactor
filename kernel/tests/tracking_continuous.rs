//! Continuous tracking: trajectory, identity continuity and reviewed plug-ins.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights,
    frames::{Frame, FramePool},
    roi::Roi,
    tools::{Action, Status, Submission},
    tracking::{
        Identity, IdentitySource, Method, State,
        continuous::{
            ContinuousPolicy, ContinuousTracker, Detector, IconDetector, Predictor, Track,
        },
    },
    triggers::{Event, Source, Target, Trigger},
    vision::{Detection, Icon},
};
use std::sync::{Arc, Mutex, OnceLock};

const W: usize = 40;
const H: usize = 12;

fn area() -> Roi {
    Roi::new(0, 0, W as u32, H as u32).unwrap()
}
fn pool() -> FramePool {
    FramePool::new(area(), 8).unwrap()
}
/// Publish one frame at `ms` milliseconds with an icon on every listed pixel.
fn show(p: &mut FramePool, ms: u64, items: &[(usize, usize)]) -> Frame {
    p.try_publish(ms * 1000, |pixels| {
        pixels.fill(0);
        for &(x, y) in items {
            pixels[(y * W + x) * 4..][..4].fill(77);
        }
        Ok(())
    })
    .unwrap()
    .unwrap();
    p.latest().unwrap()
}
fn icon() -> Arc<Icon> {
    Arc::new(Icon::bgra(1, 1, vec![77; 4], 0).unwrap())
}
fn policy() -> ContinuousPolicy {
    ContinuousPolicy {
        speed_px_s: 600,
        max_gap_us: 40_000,
        max_age_us: 15_000,
        max_error_px: 6,
        outlier_px: 2,
        skip_us: 15_000,
        trajectory_len: 8,
    }
}
fn setup() -> (Kernel, Handle) {
    let mut k = Kernel::new(2);
    let h = k
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target: Target::Program(77),
                source: Source::External,
                expires_us: 1_000_000,
                max_fires: 100.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    (k, h)
}
fn start(
    h: Handle,
    f: &Frame,
    center: (i32, i32),
    policy: ContinuousPolicy,
    source: Option<IdentitySource>,
) -> ContinuousTracker {
    let icon = icon();
    ContinuousTracker::start(
        h,
        icon.clone(),
        area(),
        f,
        center,
        policy,
        IconDetector::new(icon),
        Method::ConstantVelocity,
        source,
    )
    .unwrap()
}
fn tracker(
    h: Handle,
    f: &Frame,
    center: (i32, i32),
    source: Option<IdentitySource>,
) -> ContinuousTracker {
    start(h, f, center, policy(), source)
}
fn id(object: u64, generation: u64) -> Identity {
    Identity {
        namespace: 7,
        object,
        generation,
    }
}
/// What the trusted host names at one capture time and x position.
type Table = Arc<Mutex<Vec<(u64, i32, Identity)>>>;
fn ledger() -> Table {
    Arc::default()
}
fn trust(table: &Table) -> IdentitySource {
    let table = table.clone();
    Arc::new(move |frame, bounds| {
        let (x, _) = bounds.desktop(0, 0)?;
        table
            .lock()
            .unwrap()
            .iter()
            .find(|(at, bx, _)| *at == frame.captured_us() && *bx == x)
            .map(|&(_, _, id)| id)
    })
}

#[test]
fn constant_velocity_line_is_one_visible_run() {
    let (_, h) = setup();
    let mut p = pool();
    let mut t = tracker(h, &show(&mut p, 0, &[(2, 1)]), (2, 1), None);
    let r = t.reference();
    assert_eq!(t.state(), State::Visible);
    assert_eq!(r.identity(), None);
    assert_eq!(t.velocity_px_s(), None);
    for (k, (x, y)) in [(5, 2), (8, 3), (11, 4), (14, 5)].into_iter().enumerate() {
        let ms = 10 * (k as u64 + 1);
        assert_eq!(t.observe(&show(&mut p, ms, &[(x, y)])), State::Visible);
        assert_eq!(r.position(ms * 1000), Some((x as i32, y as i32)));
        assert_eq!(t.position(), (x as i32, y as i32));
        assert_eq!(t.velocity_px_s(), Some((300, 100)));
        assert_eq!(t.pending(), None);
    }
    assert_eq!(t.trajectory().len(), 5);
}

#[test]
fn trajectory_keeps_only_the_last_fixes() {
    let (_, h) = setup();
    let mut p = pool();
    let policy = ContinuousPolicy {
        trajectory_len: 3,
        ..policy()
    };
    let mut t = start(h, &show(&mut p, 0, &[(2, 1)]), (2, 1), policy, None);
    for k in 1..=5usize {
        let ms = 10 * k as u64;
        assert_eq!(
            t.observe(&show(&mut p, ms, &[(2 + 3 * k, 1)])),
            State::Visible
        );
    }
    let centers: Vec<_> = t.trajectory().iter().map(|f| f.center).collect();
    assert_eq!(centers, [(11, 1), (14, 1), (17, 1)]);
    assert_eq!(t.velocity_px_s(), Some((300, 0)));
}

#[test]
fn acceleration_follows_the_fit_without_leaving_the_gate() {
    let (_, h) = setup();
    let mut p = pool();
    let policy = ContinuousPolicy {
        speed_px_s: 2000,
        outlier_px: 4,
        ..policy()
    };
    let mut t = start(h, &show(&mut p, 0, &[(2, 1)]), (2, 1), policy, None);
    let mut previous = 0;
    for (k, x) in [3usize, 5, 8, 12, 17].into_iter().enumerate() {
        let ms = 10 * (k as u64 + 1);
        assert_eq!(t.observe(&show(&mut p, ms, &[(x, 1)])), State::Visible);
        let (vx, vy) = t.velocity_px_s().unwrap();
        assert!(vx > previous, "{vx} is not above {previous}");
        assert_eq!(vy, 0);
        previous = vx;
    }
    assert_eq!(t.velocity_px_s(), Some((300, 0)));
    assert_eq!(t.position(), (17, 1));
    assert_eq!(t.pending(), None);
}

#[test]
fn sudden_stop_is_held_back_then_confirmed() {
    let (_, h) = setup();
    let mut p = pool();
    let policy = ContinuousPolicy {
        max_error_px: 8,
        ..policy()
    };
    let mut t = start(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), policy, None);
    for (k, x) in [7usize, 10, 13].into_iter().enumerate() {
        let ms = 10 * (k as u64 + 1);
        assert_eq!(t.observe(&show(&mut p, ms, &[(x, 1)])), State::Visible);
        assert_eq!(t.velocity_px_s(), Some((300, 0)));
    }
    // The target stops: one observation contradicts the fit.
    let mut motion = t.motion_sensor();
    assert_eq!(motion.forecast(30_000, 40_000), None);
    assert_eq!(t.observe(&show(&mut p, 40, &[(13, 1)])), State::Occluded);
    assert_eq!(motion.forecast(40_000, 50_000), None);
    assert_eq!(t.pending().map(|d| d.center()), Some((13, 1)));
    assert_eq!(t.velocity_px_s(), Some((300, 0)));
    assert_eq!(t.position(), (13, 1));
    assert_eq!(t.reference().position(40_000), None);
    // A second observation at the new place confirms the maneuver.
    assert_eq!(t.observe(&show(&mut p, 50, &[(13, 1)])), State::Visible);
    assert_eq!(motion.forecast(50_000, 60_000), None);
    assert_eq!(t.pending(), None);
    assert_eq!(t.velocity_px_s(), Some((0, 0)));
    assert_eq!(t.trajectory().len(), 2);
    assert_eq!(t.observe(&show(&mut p, 60, &[(13, 1)])), State::Visible);
    assert_eq!(motion.forecast(60_000, 70_000).unwrap().predicted, (13, 1));
    assert_eq!(t.velocity_px_s(), Some((0, 0)));
    assert_eq!(t.reference().position(60_000), Some((13, 1)));
}

#[test]
fn single_outlier_does_not_pollute_the_velocity() {
    let (_, h) = setup();
    let mut p = pool();
    let table = ledger();
    let key = id(3, 1);
    table.lock().unwrap().extend([
        (0, 4, key),
        (10_000, 7, key),
        (20_000, 10, key),
        (30_000, 10, key),
        (40_000, 16, key),
        (50_000, 19, key),
    ]);
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut p, 20, &[(10, 1)])), State::Visible);
    assert_eq!(t.velocity_px_s(), Some((300, 0)));
    // One frame names the object at its previous place.
    assert_eq!(t.observe(&show(&mut p, 30, &[(10, 1)])), State::Occluded);
    assert_eq!(t.pending().map(|d| d.center()), Some((10, 1)));
    assert_eq!(t.velocity_px_s(), Some((300, 0)));
    // The next frame is back on the predicted path.
    assert_eq!(t.observe(&show(&mut p, 40, &[(16, 1)])), State::Visible);
    assert_eq!(t.pending(), None);
    assert_eq!(t.velocity_px_s(), Some((300, 0)));
    assert_eq!(t.observe(&show(&mut p, 50, &[(19, 1)])), State::Visible);
    assert_eq!(t.velocity_px_s(), Some((300, 0)));
    assert_eq!(t.trajectory().len(), 5);

    // The same outlier seen twice is a real stop, not noise.
    let mut q = pool();
    let table = ledger();
    table.lock().unwrap().extend([
        (0, 4, key),
        (10_000, 7, key),
        (20_000, 10, key),
        (30_000, 10, key),
        (40_000, 10, key),
    ]);
    let policy = ContinuousPolicy {
        max_error_px: 8,
        ..policy()
    };
    let mut t = start(
        h,
        &show(&mut q, 0, &[(4, 1)]),
        (4, 1),
        policy,
        Some(trust(&table)),
    );
    assert_eq!(t.observe(&show(&mut q, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut q, 20, &[(10, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut q, 30, &[(10, 1)])), State::Occluded);
    assert_eq!(t.observe(&show(&mut q, 40, &[(10, 1)])), State::Visible);
    assert_eq!(t.velocity_px_s(), Some((0, 0)));
    assert_eq!(t.identity(), Some(key));
}

#[test]
fn held_outlier_is_replaced_or_dropped_but_the_window_keeps_running() {
    let (_, h) = setup();
    let key = id(3, 1);

    // A second deviation replaces the held observation.
    let mut p = pool();
    let table = ledger();
    table.lock().unwrap().extend([
        (0, 4, key),
        (10_000, 7, key),
        (20_000, 10, key),
        (30_000, 10, key),
        (40_000, 3, key),
    ]);
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut p, 20, &[(10, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut p, 30, &[(10, 1)])), State::Occluded);
    assert_eq!(t.pending().map(|d| d.center()), Some((10, 1)));
    assert_eq!(t.observe(&show(&mut p, 40, &[(3, 1)])), State::Occluded);
    assert_eq!(t.pending().map(|d| d.center()), Some((3, 1)));
    assert_eq!(t.velocity_px_s(), Some((300, 0)));
    assert_eq!(t.position(), (10, 1));

    // A vanished target drops it; only the trusted identity can still recover.
    let mut q = pool();
    let table = ledger();
    table.lock().unwrap().extend([
        (0, 4, key),
        (10_000, 7, key),
        (20_000, 10, key),
        (30_000, 10, key),
        (50_000, 16, key),
    ]);
    let mut t = tracker(h, &show(&mut q, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    assert_eq!(t.observe(&show(&mut q, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut q, 20, &[(10, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut q, 30, &[(10, 1)])), State::Occluded);
    assert!(t.pending().is_some());
    assert_eq!(t.observe(&show(&mut q, 40, &[])), State::Occluded);
    assert_eq!(t.pending(), None);
    assert_eq!(t.observe(&show(&mut q, 50, &[(16, 1)])), State::Visible);
    assert_eq!(t.identity(), Some(key));
    assert_eq!(t.position(), (16, 1));
}

#[test]
fn crossing_targets_stay_apart_when_reach_and_uniqueness_separate_them() {
    let (_, h) = setup();
    let mut p = pool();
    let first = show(&mut p, 0, &[(4, 1), (12, 9)]);
    let mut a = tracker(h, &first, (4, 1), None);
    let mut b = tracker(h, &first, (12, 9), None);
    let (ra, rb) = (a.reference(), b.reference());
    for k in 1..=6usize {
        let ms = 10 * k as u64;
        let frame = show(&mut p, ms, &[(4 + k, 1), (12 - k, 9)]);
        assert_eq!(a.observe(&frame), State::Visible);
        assert_eq!(b.observe(&frame), State::Visible);
        assert_eq!(ra.position(ms * 1000), Some((4 + k as i32, 1)));
        assert_eq!(rb.position(ms * 1000), Some((12 - k as i32, 9)));
    }
    // They passed each other in x; each reference still names its own target.
    assert_eq!((a.position(), b.position()), ((10, 1), (6, 9)));
    assert_eq!(a.velocity_px_s(), Some((100, 0)));
    assert_eq!(b.velocity_px_s(), Some((-100, 0)));
}

#[test]
fn trusted_identity_follows_each_object_through_a_crossing() {
    let (_, h) = setup();
    let mut p = pool();
    let table = ledger();
    let (key_a, key_b) = (id(3, 1), id(4, 1));
    table
        .lock()
        .unwrap()
        .extend([(0, 4, key_a), (0, 12, key_b)]);
    let first = show(&mut p, 0, &[(4, 1), (12, 1)]);
    let mut a = tracker(h, &first, (4, 1), Some(trust(&table)));
    let mut b = tracker(h, &first, (12, 1), Some(trust(&table)));
    let (ra, rb) = (a.reference(), b.reference());
    assert_eq!((ra.identity(), rb.identity()), (Some(key_a), Some(key_b)));
    for k in 1..=4usize {
        let ms = 10 * k as u64;
        let (xa, xb) = (4 + 2 * k, 12 - k);
        table
            .lock()
            .unwrap()
            .extend([(ms * 1000, xa as i32, key_a), (ms * 1000, xb as i32, key_b)]);
        let frame = show(&mut p, ms, &[(xa, 1), (xb, 1)]);
        assert_eq!(a.observe(&frame), State::Visible);
        assert_eq!(b.observe(&frame), State::Visible);
        assert_eq!(ra.position(ms * 1000), Some((xa as i32, 1)));
        assert_eq!(rb.position(ms * 1000), Some((xb as i32, 1)));
    }
    // Same row, passed through each other: the faster object is now on the right.
    assert_eq!((a.position(), b.position()), ((12, 1), (8, 1)));
    assert_eq!((a.identity(), b.identity()), (Some(key_a), Some(key_b)));
}

#[test]
fn indistinguishable_swap_is_ambiguous_not_a_silent_switch() {
    let (_, h) = setup();
    let mut p = pool();
    let first = show(&mut p, 0, &[(4, 1), (16, 1)]);
    let mut a = tracker(h, &first, (4, 1), None);
    let mut b = tracker(h, &first, (16, 1), None);
    for (ms, items) in [(10, &[(6, 1), (15, 1)][..]), (20, &[(8, 1), (14, 1)][..])] {
        let frame = show(&mut p, ms, items);
        assert_eq!(a.observe(&frame), State::Visible);
        assert_eq!(b.observe(&frame), State::Visible);
    }
    // Each object now sits where the other was expected. Pixels cannot tell
    // pass-through from a swap, so neither reference may continue.
    let swapped = show(&mut p, 30, &[(13, 1), (10, 1)]);
    assert_eq!(a.observe(&swapped), State::Ambiguous);
    assert_eq!(b.observe(&swapped), State::Ambiguous);
    let later = show(&mut p, 40, &[(12, 1), (11, 1)]);
    assert_eq!(a.observe(&later), State::Ambiguous);
    assert_eq!(b.observe(&later), State::Ambiguous);
    assert_eq!(a.reference().position(40_000), None);
}

#[test]
fn an_arriving_frame_can_select_a_horizon_but_cannot_update_the_prediction() {
    let (_, h) = setup();
    let mut p = pool();
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 4)]), (4, 4), None);
    let mut reader = t.motion_sensor();
    assert_eq!(reader.forecast(0, 10_000), None);
    let second = show(&mut p, 10, &[(8, 4)]);
    assert_eq!(t.observe(&second), State::Visible);
    let nominal = reader.forecast(11_000, 20_000).unwrap();
    assert_eq!(nominal.predicted, (12, 4));
    let next = second.sequence() + 1;
    // The third capture is early. At processing time the old estimate
    // would be two pixels further right than it was at capture time.
    let hit = reader.forecast_for_capture(20_000, next, 15_000).unwrap();
    assert_eq!(hit.predicted, (10, 4));
    assert_eq!(hit.measured, (8, 4));
    assert_eq!(hit.frame, second.sequence());
    assert_eq!(hit.target_us, 15_000);
    assert_eq!(
        reader.forecast_for_capture(20_000, next, 20_000),
        Some(nominal)
    );
    assert_eq!(reader.forecast_for_capture(20_000, next, 11_000), None);
    assert_eq!(reader.forecast_for_capture(20_000, next, 20_001), None);
    assert_eq!(reader.forecast_for_capture(20_000, next + 1, 15_000), None);
    assert_eq!(reader.forecast_for_capture(20_000, next - 1, 15_000), None);
    assert_eq!(t.position(), (8, 4));
    assert_eq!(t.trajectory().len(), 2);

    // Even an identical center on a newer frame invalidates the old fix.
    assert_eq!(t.observe(&show(&mut p, 15, &[(8, 4)])), State::Visible);
    assert_eq!(reader.forecast_for_capture(20_000, next, 15_000), None);
    assert_eq!(reader.forecast_for_capture(20_000, next + 1, 20_000), None);
    let revised = reader.forecast(20_000, 25_000).unwrap();
    assert_eq!(revised.residual_px, Some((-2, 0)));
    assert_eq!(revised.predicted, (8, 4));
    drop(t);
    assert_eq!(reader.forecast_for_capture(25_000, next + 1, 25_000), None);
}

#[test]
fn capture_estimates_respect_skip_intervals_and_processing_age_separately() {
    let (_, h) = setup();
    let mut p = pool();
    let cfg = ContinuousPolicy {
        skip_us: 11_000,
        ..policy()
    };
    let mut t = start(h, &show(&mut p, 0, &[(4, 2)]), (4, 2), cfg, None);
    let mut reader = t.motion_sensor().smoothed();
    assert_eq!(reader.forecast(0, 10_000), None);
    let second = show(&mut p, 10, &[(6, 2)]);
    assert_eq!(t.observe(&second), State::Visible);
    let next = second.sequence() + 1;
    let boundary = reader.forecast(10_000, 21_000).unwrap();
    // Both times are within the ordinary forecasting horizon. Only the
    // first would still be consecutive according to this tracker's policy.
    assert!(reader.forecast(10_000, 21_001).is_some());
    assert_eq!(
        reader.forecast_for_capture(25_000, next, 21_000),
        Some(boundary)
    );
    assert_eq!(reader.forecast_for_capture(25_000, next, 21_001), None);
    assert_eq!(reader.forecast_for_capture(25_001, next, 21_000), None);
}

#[test]
fn forecasts_use_capture_time_and_never_turn_predictions_into_fixes() {
    let (_, h) = setup();
    let mut p = pool();
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 4)]), (4, 4), None);
    let mut motion = t.motion_sensor();
    assert_eq!(motion.forecast(0, 10_000), None);
    let observed = show(&mut p, 10, &[(7, 5)]);
    assert_eq!(t.observe(&observed), State::Visible);
    // Five milliseconds of the horizon elapsed before we sampled the sensor.
    let future = motion.forecast(15_000, 20_000).unwrap();
    assert_eq!(future.frame, observed.sequence());
    assert_eq!(future.measured, (7, 5));
    assert_eq!(future.captured_us, 10_000);
    assert_eq!(future.target_us, 20_000);
    assert_eq!(future.predicted, (10, 6));
    assert_eq!(future.residual_px, None);
    assert_eq!(motion.forecast(15_000, 20_000), Some(future));
    assert_eq!(motion.forecast(15_000, 15_000), None);
    assert_eq!(motion.forecast(15_000, 25_001), None);
    assert_eq!(motion.forecast(15_000, 25_000).unwrap().target_us, 25_000);
    assert_eq!(t.position(), (7, 5));
    assert_eq!(t.reference().position(20_000), Some((7, 5)));
    assert_eq!(t.trajectory().len(), 2);

    // A position one pixel short changes the next forecast. The filter uses
    // confirmed frame times, never the number or timing of forecast queries.
    assert_eq!(t.observe(&show(&mut p, 20, &[(9, 6)])), State::Visible);
    let next = motion.forecast(20_000, 30_000).unwrap();
    assert_eq!(next.residual_px, Some((-1, 0)));
    assert_eq!(next.velocity_px_s, (250, 100));
    assert_eq!(next.predicted, (12, 7));
    assert_eq!(t.position(), next.measured);
    assert_eq!(t.trajectory().len(), 3);
    assert_eq!(motion.forecast(35_001, 36_000), None);
    drop(t);
    assert_eq!(motion.forecast(36_000, 37_000), None);
}

#[test]
fn optional_smoothing_corrects_the_predicted_position_and_velocity_per_reader() {
    let (_, h) = setup();
    let mut p = pool();
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 8)]), (4, 8), None);
    let mut fast = t.motion_sensor();
    let mut smooth = t.motion_sensor().smoothed();
    for reader in [&mut fast, &mut smooth] {
        assert_eq!(reader.forecast(0, 10_000), None);
    }
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 5)])), State::Visible);
    for reader in [&mut fast, &mut smooth] {
        let first = reader.forecast(10_000, 20_000).unwrap();
        assert_eq!(first.predicted, (10, 2));
        assert_eq!(first.residual_px, None);
    }
    assert_eq!(t.observe(&show(&mut p, 20, &[(8, 4)])), State::Visible);
    let quick = fast.forecast(20_000, 30_000).unwrap();
    let filtered = smooth.forecast(20_000, 30_000).unwrap();
    assert_eq!(quick.predicted, (10, 2));
    assert_eq!(filtered.predicted, (11, 1));
    assert_eq!(filtered.velocity_px_s, (250, -250));
    assert_eq!(filtered.residual_px, Some((-2, 2)));
    assert_eq!(filtered.measured, quick.measured);
    assert_eq!(t.position(), (8, 4));
    assert_eq!(smooth.forecast(20_001, 30_000), Some(filtered));
    assert_eq!(
        smooth.forecast_for_capture(31_000, filtered.frame + 1, 30_000),
        Some(filtered)
    );
    // At the next capture, compare against the previous *filtered* projection.
    assert_eq!(t.observe(&show(&mut p, 30, &[(10, 2)])), State::Visible);
    let next = smooth.forecast(30_000, 35_000).unwrap();
    assert_eq!(next.residual_px, Some((-1, 1)));
    assert_eq!(next.velocity_px_s, (225, -225));
    assert_eq!(next.predicted, (11, 1));
    assert_eq!(smooth.forecast(30_000, 45_000), None);
    assert_eq!(t.observe(&show(&mut p, 30, &[(10, 2)])), State::Visible);
    assert_eq!(smooth.forecast(30_000, 35_000), None);
}

#[test]
fn a_shorter_capture_interval_changes_feedback_and_bounds_the_smoothed_lead() {
    let (_, h) = setup();
    let mut p = pool();
    let cfg = ContinuousPolicy { outlier_px: 6, ..policy() };
    let mut t = start(h, &show(&mut p, 0, &[(4, 2)]), (4, 2), cfg, None);
    let mut reader = t.motion_sensor().smoothed();
    assert_eq!(reader.forecast(0, 10_000), None);
    assert_eq!(t.observe(&show(&mut p, 10, &[(10, 2)])), State::Visible);
    assert_eq!(reader.forecast(10_000, 15_000).unwrap().predicted, (13, 2));
    assert_eq!(t.observe(&show(&mut p, 15, &[(7, 2)])), State::Visible);
    let soon = reader.forecast(15_000, 15_001).unwrap();
    assert_eq!(soon.residual_px, Some((-6, 0)));
    assert_eq!(soon.velocity_px_s, (300, 0));
    // The filtered center is 8.5, but only one pixel is reachable in 1 us.
    assert_eq!(soon.predicted, (8, 2));
    assert_eq!(reader.forecast(15_000, 20_000).unwrap().predicted, (10, 2));
}

#[test]
fn forecasts_reset_on_reversal_and_expire_even_if_the_tracker_lives() {
    let (_, h) = setup();
    let mut p = pool();
    let mut t = tracker(h, &show(&mut p, 0, &[(15, 4)]), (15, 4), None);
    let mut motion = t.motion_sensor();
    assert_eq!(motion.forecast(0, 1_000), None);
    assert_eq!(t.observe(&show(&mut p, 2, &[(16, 4)])), State::Visible);
    assert_eq!(motion.forecast(2_000, 8_000).unwrap().predicted, (19, 4));
    assert_eq!(motion.forecast(2_000, 8_001), None);
    assert_eq!(t.observe(&show(&mut p, 4, &[(15, 4)])), State::Visible);
    let corrected = motion.forecast(4_000, 6_000).unwrap();
    assert_eq!(corrected.residual_px, Some((-2, 0)));
    assert_eq!(corrected.predicted, (14, 4));
    assert_eq!(motion.forecast(3_999, 6_000), None);
    assert_eq!(t.observe(&show(&mut p, 6, &[(15, 4)])), State::Visible);
    assert_eq!(motion.forecast(6_000, 8_000).unwrap().predicted, (15, 4));
    drop(t);
    assert_eq!(motion.forecast(6_001, 8_000), None);
}

#[test]
fn forecasts_require_an_unbroken_pair_and_stay_inside_the_granted_region() {
    let (_, h) = setup();
    let mut p = pool();
    let mut t = tracker(h, &show(&mut p, 0, &[(35, 2)]), (35, 2), None);
    let mut motion = t.motion_sensor();
    assert_eq!(motion.forecast(0, 10_000), None);
    assert_eq!(t.observe(&show(&mut p, 10, &[(38, 2)])), State::Visible);
    assert_eq!(motion.forecast(10_000, 20_000), None);
    assert_eq!(motion.forecast(10_000, 13_000).unwrap().predicted, (39, 2));
    drop(show(&mut p, 13, &[(38, 2)]));
    assert_eq!(t.observe(&show(&mut p, 16, &[(38, 2)])), State::Visible);
    assert_eq!(motion.forecast(16_000, 21_000), None);
    assert_eq!(t.observe(&show(&mut p, 16, &[(38, 2)])), State::Visible);
    assert_eq!(motion.forecast(16_000, 21_000), None);
    assert_eq!(t.observe(&show(&mut p, 36, &[(37, 2)])), State::Visible);
    assert_eq!(motion.forecast(36_000, 41_000), None);
    assert_eq!(t.observe(&show(&mut p, 46, &[(36, 2)])), State::Visible);
    let resumed = motion.forecast(46_000, 51_000).unwrap();
    assert_eq!(resumed.predicted, (35, 2));
    assert_eq!(resumed.residual_px, None);
    assert_eq!(t.observe(&show(&mut p, 56, &[])), State::Occluded);
    assert_eq!(motion.forecast(56_000, 61_000), None);
    assert_eq!(t.observe(&show(&mut p, 96, &[])), State::Lost);
    assert_eq!(motion.forecast(96_000, 101_000), None);
}

#[test]
fn occlusion_recovers_by_trusted_identity_inside_the_window() {
    let (_, h) = setup();
    let mut p = pool();
    let table = ledger();
    let key = id(3, 1);
    table.lock().unwrap().extend([
        (0, 4, key),
        (10_000, 7, key),
        (30_000, 13, key),
        (40_000, 16, key),
    ]);
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    let r = t.reference();
    assert_eq!(r.identity(), Some(key));
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut p, 20, &[])), State::Occluded);
    assert_eq!(r.position(20_000), None);
    assert_eq!(t.identity(), Some(key));
    // 20 ms after the last confirmation, inside the 40 ms window.
    assert_eq!(t.observe(&show(&mut p, 30, &[(13, 1)])), State::Visible);
    assert_eq!(r.position(30_000), Some((13, 1)));
    assert_eq!(t.identity(), Some(key));
    assert_eq!(t.observe(&show(&mut p, 40, &[(16, 1)])), State::Visible);
    assert_eq!(t.velocity_px_s(), Some((300, 0)));
}

#[test]
fn occlusion_past_the_window_is_lost() {
    let (_, h) = setup();
    let mut p = pool();
    let table = ledger();
    let key = id(3, 1);
    table
        .lock()
        .unwrap()
        .extend([(0, 4, key), (10_000, 7, key), (51_000, 13, key)]);
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 1)])), State::Visible);
    for ms in [20, 30, 40] {
        assert_eq!(t.observe(&show(&mut p, ms, &[])), State::Occluded);
    }
    // The same identity is back, but 41 ms after the last confirmation.
    assert_eq!(t.observe(&show(&mut p, 51, &[(13, 1)])), State::Lost);
    assert_eq!(t.reference().position(51_000), None);
}

#[test]
fn missing_identity_never_falls_back_to_pixels() {
    let (_, h) = setup();
    // The host has a trusted source but cannot name the box at reappearance.
    let mut p = pool();
    let table = ledger();
    let key = id(3, 1);
    table
        .lock()
        .unwrap()
        .extend([(0, 4, key), (10_000, 7, key)]);
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut p, 20, &[])), State::Occluded);
    assert_eq!(t.observe(&show(&mut p, 30, &[(13, 1)])), State::Lost);

    // No source at all: the same icon is back where the fit expects it.
    let mut q = pool();
    let mut t = tracker(h, &show(&mut q, 0, &[(4, 1)]), (4, 1), None);
    assert_eq!(t.observe(&show(&mut q, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut q, 20, &[])), State::Occluded);
    assert_eq!(t.observe(&show(&mut q, 30, &[(13, 1)])), State::Lost);

    // No source at all: several same-kind icons reappear. Pixels cannot tell
    // which one was the target.
    let mut s = pool();
    let mut t = tracker(h, &show(&mut s, 0, &[(4, 1)]), (4, 1), None);
    assert_eq!(t.observe(&show(&mut s, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut s, 20, &[])), State::Occluded);
    assert_eq!(
        t.observe(&show(&mut s, 30, &[(9, 1), (12, 1)])),
        State::Ambiguous
    );
}

#[test]
fn skipped_frame_relaxes_reach_but_keeps_identity() {
    let (_, h) = setup();
    let key = id(3, 1);
    // Trusted identity: a 20 ms gap after a 10 ms cadence.
    let mut p = pool();
    let table = ledger();
    table.lock().unwrap().extend([
        (0, 4, key),
        (10_000, 7, key),
        (20_000, 10, key),
        (40_000, 19, key),
    ]);
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    let r = t.reference();
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut p, 20, &[(10, 1)])), State::Visible);
    let missed = show(&mut p, 30, &[(13, 1)]);
    assert_eq!(t.observe(&show(&mut p, 40, &[(19, 1)])), State::Visible);
    assert_eq!(r.identity(), Some(key));
    assert_eq!(r.position(40_000), Some((19, 1)));
    assert_eq!(t.pending(), None);
    drop(missed);

    // The same deviation without a skipped frame is held back.
    let mut q = pool();
    let table = ledger();
    table.lock().unwrap().extend([
        (0, 4, key),
        (10_000, 7, key),
        (20_000, 10, key),
        (30_000, 16, key),
        (40_000, 16, key),
    ]);
    let mut t = tracker(h, &show(&mut q, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    assert_eq!(t.observe(&show(&mut q, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut q, 20, &[(10, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut q, 30, &[(16, 1)])), State::Occluded);
    assert_eq!(t.observe(&show(&mut q, 40, &[(16, 1)])), State::Visible);
    assert_eq!(t.velocity_px_s(), Some((300, 0)));

    // Pixels only: reach and uniqueness still decide, identity is unchanged.
    let mut s = pool();
    let mut t = tracker(h, &show(&mut s, 0, &[(4, 1)]), (4, 1), None);
    assert_eq!(t.observe(&show(&mut s, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut s, 20, &[(10, 1)])), State::Visible);
    let missed = show(&mut s, 30, &[(13, 1)]);
    assert_eq!(t.observe(&show(&mut s, 40, &[(19, 1)])), State::Visible);
    assert_eq!(t.reference().position(40_000), Some((19, 1)));
    drop(missed);
}

#[test]
fn object_number_reuse_and_namespace_change_are_terminal() {
    let (_, h) = setup();
    let key = id(3, 1);

    // The number is reused with a new generation: the reference must not follow.
    let mut p = pool();
    let table = ledger();
    table
        .lock()
        .unwrap()
        .extend([(0, 4, key), (10_000, 7, key), (20_000, 10, id(3, 2))]);
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    let r = t.reference();
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 1)])), State::Visible);
    let reused = show(&mut p, 20, &[(10, 1)]);
    assert_eq!(t.observe(&reused), State::Lost);
    assert_eq!(r.identity(), Some(key));
    assert_eq!(r.position(20_000), None);
    // A new selection binds to the new generation; the old reference never does.
    let next = tracker(h, &reused, (10, 1), Some(trust(&table)));
    assert_eq!(next.reference().identity(), Some(id(3, 2)));
    assert_eq!(next.state(), State::Visible);

    // The number is reused without a generation bump, where continuity is impossible.
    let mut q = pool();
    let table = ledger();
    table
        .lock()
        .unwrap()
        .extend([(0, 4, key), (10_000, 7, key), (30_000, 20, key)]);
    let mut t = tracker(h, &show(&mut q, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    assert_eq!(t.observe(&show(&mut q, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut q, 20, &[])), State::Occluded);
    assert_eq!(t.observe(&show(&mut q, 30, &[(20, 1)])), State::Lost);

    // The page or application instance changed while the object is in place.
    let mut s = pool();
    let table = ledger();
    let renamed = Identity {
        namespace: 8,
        ..key
    };
    table
        .lock()
        .unwrap()
        .extend([(0, 4, key), (10_000, 7, key), (20_000, 10, renamed)]);
    let mut t = tracker(h, &show(&mut s, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    assert_eq!(t.observe(&show(&mut s, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut s, 20, &[(10, 1)])), State::Lost);

    // The instance changed and nothing is near the tracked place.
    let mut u = pool();
    let table = ledger();
    let other = Identity {
        namespace: 8,
        object: 9,
        generation: 1,
    };
    table
        .lock()
        .unwrap()
        .extend([(0, 4, key), (10_000, 7, key), (20_000, 30, other)]);
    let mut t = tracker(h, &show(&mut u, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    assert_eq!(t.observe(&show(&mut u, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut u, 20, &[(30, 1)])), State::Lost);
}

#[test]
fn pool_time_and_candidate_limits_are_lost() {
    let (_, h) = setup();
    let mut p = pool();

    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), None);
    assert_eq!(t.observe(&show(&mut pool(), 10, &[(7, 1)])), State::Lost);

    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), None);
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut p, 5, &[(10, 1)])), State::Lost);

    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), None);
    let crowd: Vec<_> = (0..65).map(|i| (i % W, i / W)).collect();
    assert_eq!(t.observe(&show(&mut p, 10, &crowd)), State::Lost);

    // A stale frame of the same source never rewinds state.
    let first = show(&mut p, 0, &[(4, 1)]);
    let mut t = tracker(h, &first, (4, 1), None);
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&first), State::Visible);
    assert_eq!(t.position(), (7, 1));

    // An unusable policy is refused before anything is selected.
    let icon = icon();
    let refused = ContinuousTracker::start(
        h,
        icon.clone(),
        area(),
        &first,
        (4, 1),
        ContinuousPolicy {
            trajectory_len: 1,
            ..policy()
        },
        IconDetector::new(icon.clone()),
        Method::LastPosition,
        None,
    );
    assert!(refused.is_none());
    let refused = ContinuousTracker::start(
        h,
        icon.clone(),
        area(),
        &first,
        (4, 1),
        ContinuousPolicy {
            skip_us: 40_000,
            ..policy()
        },
        IconDetector::new(icon),
        Method::LastPosition,
        None,
    );
    assert!(refused.is_none());
}

#[test]
fn held_outlier_never_reaches_the_device_and_a_new_click_is_measured() {
    let (mut k, h) = setup();
    let mut p = pool();
    let table = ledger();
    let key = id(3, 1);
    table.lock().unwrap().extend([
        (0, 4, key),
        (10_000, 7, key),
        (20_000, 10, key),
        (30_000, 10, key),
        (40_000, 16, key),
    ]);
    let mut t = tracker(h, &show(&mut p, 0, &[(4, 1)]), (4, 1), Some(trust(&table)));
    let r = t.reference();
    let turn = k.trigger(h, Event::External, 0, || panic!()).unwrap();
    let latest = Arc::new(OnceLock::<Frame>::new());
    let read = latest.clone();
    let old = k
        .program_track_click(turn, &r, 0, move || read.get().cloned())
        .unwrap();
    assert_eq!(t.observe(&show(&mut p, 10, &[(7, 1)])), State::Visible);
    assert_eq!(t.observe(&show(&mut p, 20, &[(10, 1)])), State::Visible);
    let held = show(&mut p, 30, &[(10, 1)]);
    assert_eq!(t.observe(&held), State::Occluded);
    latest.set(held.clone()).unwrap();
    k.dispatch_next(|| 30_000, |_, _, _| panic!()).unwrap();
    assert_eq!(
        k.collect_program(old, Decision::Renew).unwrap().0,
        Status::ConditionFailed
    );
    // While the outlier is unconfirmed no action can bind, not even at the predicted place.
    let turn = k.trigger(h, Event::External, 30_000, || panic!()).unwrap();
    assert!(
        k.program_track_click(turn, &r, 30_000, move || Some(held.clone()))
            .is_err()
    );

    let now = show(&mut p, 40, &[(16, 1)]);
    assert_eq!(t.observe(&now), State::Visible);
    let turn = k.trigger(h, Event::External, 40_000, || panic!()).unwrap();
    let new = k
        .program_track_click(turn, &r, 40_000, move || Some(now.clone()))
        .unwrap();
    k.dispatch_next(
        || 40_001,
        |_, job, _| {
            assert!(matches!(job.action, Action::Click { x: 16, y: 1 }));
            Submission::Complete
        },
    )
    .unwrap();
    assert_eq!(
        k.collect_program(new, Decision::Renew).unwrap().0,
        Status::Success
    );
}

struct Veto;
impl Predictor for Veto {
    fn predict(&mut self, _: &Track, _: &[Detection]) -> Option<(i32, i32)> {
        None
    }
}
struct Far;
impl Predictor for Far {
    fn predict(&mut self, _: &Track, _: &[Detection]) -> Option<(i32, i32)> {
        Some((39, 11))
    }
}
/// Always agrees with whatever was detected.
struct Echo;
impl Predictor for Echo {
    fn predict(&mut self, _: &Track, candidates: &[Detection]) -> Option<(i32, i32)> {
        candidates.first().map(|d| d.center())
    }
}
/// Reviewed detector that reports the previous frame's box.
struct Stale {
    previous: Option<Frame>,
}
impl Detector for Stale {
    fn detect(&mut self, frame: &Frame, _: Roi, out: &mut Vec<Detection>) -> Option<()> {
        let source = self
            .previous
            .replace(frame.clone())
            .unwrap_or_else(|| frame.clone());
        out.push(Detection::mint(&source, Roi::new(4, 1, 1, 1)?)?);
        Some(())
    }
}
/// Reviewed detector that reports a box where nothing was drawn.
struct Liar;
impl Detector for Liar {
    fn detect(&mut self, frame: &Frame, _: Roi, out: &mut Vec<Detection>) -> Option<()> {
        out.push(Detection::mint(frame, Roi::new(30, 6, 1, 1)?)?);
        Some(())
    }
}
/// Reviewed detector with its own algorithm: every pixel of the template color.
struct ColorScan;
impl Detector for ColorScan {
    fn detect(&mut self, frame: &Frame, region: Roi, out: &mut Vec<Detection>) -> Option<()> {
        let (left, top) = region.desktop(0, 0)?;
        for (y, row) in frame.rows(region)?.enumerate() {
            for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                if pixel[0] == 77
                    && let Some(bounds) = Roi::new(left + x as i32, top + y as i32, 1, 1)
                {
                    out.push(Detection::mint(frame, bounds)?);
                }
            }
        }
        Some(())
    }
}

#[test]
fn reviewed_plugins_can_withhold_evidence_but_not_loosen_identity() {
    let (_, h) = setup();
    let icon = icon();
    let run = |detector: Box<dyn Detector>,
               predictor: Box<dyn Predictor>,
               source: Option<IdentitySource>| {
        let mut p = pool();
        let mut t = ContinuousTracker::start(
            h,
            icon.clone(),
            area(),
            &show(&mut p, 0, &[(4, 1)]),
            (4, 1),
            policy(),
            detector,
            predictor,
            source,
        )
        .unwrap();
        t.observe(&show(&mut p, 10, &[(7, 1)]))
    };
    let icon_detector = || Box::new(IconDetector::new(icon.clone())) as Box<dyn Detector>;
    let constant = || Box::new(Method::ConstantVelocity) as Box<dyn Predictor>;

    // A predictor may only withhold: it cannot select or invent a position.
    assert_eq!(run(icon_detector(), Box::new(Veto), None), State::Occluded);
    assert_eq!(run(icon_detector(), Box::new(Far), None), State::Occluded);
    assert_eq!(run(icon_detector(), constant(), None), State::Visible);
    // A detector that reports another frame's box breaks the source contract.
    assert_eq!(
        run(Box::new(Stale { previous: None }), constant(), None),
        State::Lost
    );
    // A detector with its own algorithm is accepted like the built-in one.
    assert_eq!(run(Box::new(ColorScan), constant(), None), State::Visible);

    // Always agreeing with the detector does not admit a different identity.
    let key = id(3, 1);
    let table = ledger();
    table
        .lock()
        .unwrap()
        .extend([(0, 4, key), (10_000, 7, id(3, 2))]);
    assert_eq!(
        run(icon_detector(), Box::new(Echo), Some(trust(&table))),
        State::Lost
    );

    // A box that was never measured never reaches the device.
    let (mut k, h) = setup();
    let mut p = pool();
    let mut t = ContinuousTracker::start(
        h,
        icon.clone(),
        area(),
        &show(&mut p, 0, &[]),
        (30, 6),
        policy(),
        Liar,
        Method::LastPosition,
        None,
    )
    .unwrap();
    assert_eq!(t.observe(&show(&mut p, 10, &[])), State::Visible);
    let turn = k.trigger(h, Event::External, 10_000, || panic!()).unwrap();
    let latest = show(&mut p, 11, &[]);
    let stream = k
        .program_track_click(turn, &t.reference(), 10_000, move || Some(latest.clone()))
        .unwrap();
    k.dispatch_next(|| 11_000, |_, _, _| panic!()).unwrap();
    assert_eq!(
        k.collect_program(stream, Decision::Renew).unwrap().0,
        Status::ConditionFailed
    );
}

#[test]
fn policy_validation_pins_speed_window_skip_and_trajectory_limits() {
    let (_, h) = setup();
    let mut p = pool();
    let frame = show(&mut p, 0, &[(4, 1)]);
    let accept = |policy: ContinuousPolicy| {
        let icon = icon();
        ContinuousTracker::start(
            h,
            icon.clone(),
            area(),
            &frame,
            (4, 1),
            policy,
            IconDetector::new(icon),
            Method::LastPosition,
            None,
        )
        .is_some()
    };
    assert!(!accept(ContinuousPolicy {
        speed_px_s: 0,
        ..policy()
    }));
    assert!(!accept(ContinuousPolicy {
        max_gap_us: 0,
        skip_us: 0,
        ..policy()
    }));
    assert!(!accept(ContinuousPolicy {
        max_gap_us: 40_001,
        skip_us: 40_001,
        ..policy()
    }));
    assert!(!accept(ContinuousPolicy {
        max_gap_us: 3_600_000_001,
        ..policy()
    }));
    assert!(!accept(ContinuousPolicy {
        trajectory_len: 65,
        ..policy()
    }));
    assert!(accept(ContinuousPolicy {
        trajectory_len: 2,
        ..policy()
    }));
    assert!(accept(ContinuousPolicy {
        speed_px_s: 1,
        max_gap_us: 3_600_000_000,
        skip_us: 3_599_999_999,
        trajectory_len: 64,
        ..policy()
    }));
}
