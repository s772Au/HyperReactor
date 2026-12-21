//! Synthetic tracking benchmark: no browser, no device, no network.
//!
//! Frames are painted in memory. Detections come either from the real
//! fixed-scale template scan (`IconDetector`) or from a synthetic detector
//! that mints exactly the boxes the benchmark painted, which isolates the
//! association arithmetic from the scan. Every sample is one `observe` call on
//! one worker; frame painting and the correctness checks are outside the timed
//! section.
//!
//! The numbers are synthetic costs of the tracking arithmetic. They are not
//! TTFA and say nothing about a real model or device.
//!
//! Run: `cargo run --offline --all-features --example bench_tracking`
//! (`--release` for optimized numbers).

use hyperreactor_kernel::{
    Handle, Kernel, Rights,
    frames::{Frame, FramePool},
    roi::Roi,
    tracking::{
        Identity, IdentitySource, Method, Policy, State, Tracker,
        continuous::{ContinuousPolicy, ContinuousTracker, Detector, IconDetector},
    },
    vision::{Detection, Icon},
};
use std::{
    f64::consts::TAU,
    hint::black_box,
    sync::Arc,
    sync::atomic::{AtomicI64, Ordering},
    time::Instant,
};

const W: u32 = 640;
const H: u32 = 360;
const ICON: u32 = 6;
const HALF: i32 = (ICON / 2) as i32;
const CENTER: (f64, f64) = (320.0, 180.0);
/// Capture cadence: one frame every 10 ms.
const STEP_US: u64 = 10_000;
/// Angular step per frame on the ring: about 3.2 px per frame at `RADIUS`.
const STEP_RAD: f64 = 0.0263;
const RADIUS: f64 = 120.0;
/// Icons on the sparse scene: the target on the outer ring, four on the inner.
const SPARSE: usize = 5;
/// Icons on the crowded scene: all on one ring.
const CROWD: usize = 24;
const WARMUP: usize = 50;
const FRAMES: usize = 2000;
/// The template scan over the whole region is the slow path: fewer frames.
const SCAN_FRAMES: usize = 500;
/// The target is absent on these frames of every 20-frame period.
const OCCLUSION: [usize; 2] = [5, 6];

fn area() -> Roi {
    Roi::new(0, 0, W, H).unwrap()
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

fn legacy_policy() -> Policy {
    Policy {
        speed_px_s: 600,
        max_gap_us: 40_000,
        max_age_us: 15_000,
        max_error_px: 6,
    }
}

/// The icon: a small gradient, so a flat background never matches it.
fn icon() -> Arc<Icon> {
    let mut pixels = Vec::with_capacity((ICON * ICON * 4) as usize);
    for row in 0..ICON as u8 {
        for col in 0..ICON as u8 {
            pixels.extend_from_slice(&[10 * col, 20 * row, 77, 255]);
        }
    }
    Arc::new(Icon::bgra(ICON, ICON, pixels, 0).expect("icon"))
}

/// Top-left pixel of the icon in `slot` of `slots` on a ring of `radius`.
fn top_left(slot: usize, slots: usize, radius: f64, frame: usize) -> (i32, i32) {
    let angle = TAU * slot as f64 / slots as f64 + STEP_RAD * frame as f64;
    (
        (CENTER.0 + radius * angle.cos()).round() as i32 - HALF,
        (CENTER.1 + radius * angle.sin()).round() as i32 - HALF,
    )
}

/// Boxes of the sparse scene: slot 0 is the tracked target.
fn sparse(frame: usize) -> Vec<(i32, i32)> {
    let mut boxes = vec![top_left(0, 1, RADIUS, frame)];
    boxes.extend((1..SPARSE).map(|slot| top_left(slot, SPARSE - 1, RADIUS / 2.0, frame)));
    boxes
}

/// Boxes of the crowded scene: slot 0 is the tracked target.
fn crowd(frame: usize) -> Vec<(i32, i32)> {
    (0..CROWD)
        .map(|slot| top_left(slot, CROWD, RADIUS, frame))
        .collect()
}

/// Measured center of the target at `frame`.
fn target_center(frame: usize) -> (i32, i32) {
    let (x, y) = top_left(0, CROWD, RADIUS, frame);
    (x + HALF, y + HALF)
}

fn paint(pixels: &mut [u8], boxes: &[(i32, i32)]) {
    pixels.fill(0);
    let stride = W as usize * 4;
    for &(x, y) in boxes {
        for row in 0..ICON as usize {
            let start = (y as usize + row) * stride + x as usize * 4;
            for col in 0..ICON as usize {
                let pixel = &mut pixels[start + col * 4..][..4];
                pixel.copy_from_slice(&[10 * col as u8, 20 * row as u8, 77, 255]);
            }
        }
    }
}

fn show(pool: &mut FramePool, frame: usize, boxes: &[(i32, i32)]) -> Frame {
    pool.try_publish(frame as u64 * STEP_US, |pixels| {
        paint(pixels, boxes);
        Ok(())
    })
    .expect("publish")
    .expect("a spare slot");
    pool.latest().expect("latest")
}

/// Reports the boxes the benchmark painted in the frame being observed. Each
/// box is minted from that frame, as a reviewed detector must do. The
/// benchmark writes the next frame's boxes through a shared handle outside the
/// timed section; the detector only reads them, one atomic load per slot.
struct Painted {
    slots: Arc<[AtomicI64]>,
}

impl Painted {
    const EMPTY: i64 = i64::MIN;

    fn new(capacity: usize) -> Self {
        Self {
            slots: (0..capacity)
                .map(|_| AtomicI64::new(Self::EMPTY))
                .collect(),
        }
    }

    /// A handle the benchmark writes the next frame's boxes through.
    fn handle(&self) -> Self {
        Self {
            slots: self.slots.clone(),
        }
    }

    /// Publish the boxes of the next frame. Slot `n` is the box at index `n`.
    fn show(&self, boxes: &[(i32, i32)]) {
        for (slot, &(x, y)) in self.slots.iter().zip(boxes) {
            slot.store((i64::from(x) << 32) | i64::from(y as u32), Ordering::Relaxed);
        }
        for slot in self.slots.iter().skip(boxes.len()) {
            slot.store(Self::EMPTY, Ordering::Relaxed);
        }
    }
}

impl Detector for Painted {
    fn detect(&mut self, frame: &Frame, _region: Roi, out: &mut Vec<Detection>) -> Option<()> {
        for slot in self.slots.iter() {
            let packed = slot.load(Ordering::Relaxed);
            if packed == Self::EMPTY {
                continue;
            }
            let x = (packed >> 32) as i32;
            let y = (packed & 0xffff_ffff) as i32;
            out.push(Detection::mint(frame, Roi::new(x, y, ICON, ICON)?)?);
        }
        Some(())
    }
}

/// Trusted naming of the crowded scene: the icon of slot `k` is object `k + 1`.
fn naming() -> IdentitySource {
    Arc::new(|frame, bounds| {
        let (x, y) = bounds.desktop(HALF as u32, HALF as u32)?;
        let index = (frame.captured_us() / STEP_US) as f64;
        let angle = f64::from(y - CENTER.1 as i32).atan2(f64::from(x - CENTER.0 as i32))
            - STEP_RAD * index;
        let sector = TAU / CROWD as f64;
        let slot = (angle.rem_euclid(TAU) / sector).round() as usize % CROWD;
        Some(Identity {
            namespace: 7,
            object: slot as u64 + 1,
            generation: 1,
        })
    })
}

fn owner() -> Handle {
    Kernel::new(1)
        .register(0, Rights::ALL)
        .expect("slot 0")
}

/// One row of the result table.
struct Row {
    label: &'static str,
    samples: Vec<u64>,
}

impl Row {
    fn new(label: &'static str) -> Self {
        Self {
            label,
            samples: Vec::with_capacity(SCAN_FRAMES.max(FRAMES)),
        }
    }

    fn print(&self) {
        let mut samples = self.samples.clone();
        samples.sort_unstable();
        let count = samples.len();
        if count == 0 {
            println!("{:<30} {:>8}", self.label, count);
            return;
        }
        let quantile = |percent: usize| {
            samples[(percent * count).div_ceil(100).max(1) - 1] as f64 / 1000.0
        };
        let total_us = samples.iter().sum::<u64>() as f64 / 1000.0;
        let per_s = if total_us > 0.0 {
            count as f64 * 1_000_000.0 / total_us
        } else {
            0.0
        };
        println!(
            "{:<30} {:>8} {:>11.3} {:>11.3} {:>12.0}",
            self.label,
            count,
            quantile(50),
            quantile(99),
            per_s
        );
    }
}

/// The cost of the timer itself: an empty timed section.
fn timer_overhead() -> Row {
    let mut row = Row::new("timer/empty");
    for _ in 0..WARMUP + FRAMES {
        let start = Instant::now();
        black_box(());
        let elapsed = start.elapsed().as_nanos() as u64;
        if row.samples.len() < FRAMES {
            row.samples.push(elapsed);
        }
    }
    row
}

/// Association with the real template scan over the whole region.
fn associate_icon_scan(owner: Handle, icon: Arc<Icon>) -> Row {
    let mut row = Row::new("associate/icon-scan-5");
    let mut pool = FramePool::new(area(), 4).expect("pool");
    let first = show(&mut pool, 0, &sparse(0));
    let mut tracker = ContinuousTracker::start(
        owner,
        icon.clone(),
        area(),
        &first,
        target_center(0),
        policy(),
        IconDetector::new(icon),
        Method::ConstantVelocity,
        None,
    )
    .expect("start");
    for frame in 1..=WARMUP + SCAN_FRAMES {
        let image = show(&mut pool, frame, &sparse(frame));
        let start = Instant::now();
        let state = tracker.observe(black_box(&image));
        let elapsed = start.elapsed().as_nanos() as u64;
        assert_eq!(state, State::Visible, "frame {frame}");
        assert_eq!(tracker.position(), target_center(frame), "frame {frame}");
        if frame > WARMUP {
            row.samples.push(elapsed);
        }
    }
    row
}

/// Association with a synthetic detector: the same scene without the scan.
fn associate_synthetic(owner: Handle, icon: Arc<Icon>) -> Row {
    let mut row = Row::new("associate/synthetic-5");
    let mut pool = FramePool::new(area(), 4).expect("pool");
    let first = show(&mut pool, 0, &sparse(0));
    let painted = Painted::new(SPARSE);
    painted.show(&sparse(0));
    let mut tracker = ContinuousTracker::start(
        owner,
        icon,
        area(),
        &first,
        target_center(0),
        policy(),
        painted.handle(),
        Method::ConstantVelocity,
        None,
    )
    .expect("start");
    for frame in 1..=WARMUP + FRAMES {
        painted.show(&sparse(frame));
        let image = show(&mut pool, frame, &sparse(frame));
        let start = Instant::now();
        let state = tracker.observe(black_box(&image));
        let elapsed = start.elapsed().as_nanos() as u64;
        assert_eq!(state, State::Visible, "frame {frame}");
        assert_eq!(tracker.position(), target_center(frame), "frame {frame}");
        if frame > WARMUP {
            row.samples.push(elapsed);
        }
    }
    row
}

/// Start a tracker on the crowded scene with the synthetic detector.
fn start_crowd(
    owner: Handle,
    icon: Arc<Icon>,
    pool: &mut FramePool,
    source: Option<IdentitySource>,
) -> (ContinuousTracker, Painted) {
    let first = show(pool, 0, &crowd(0));
    let painted = Painted::new(CROWD);
    painted.show(&crowd(0));
    let tracker = ContinuousTracker::start(
        owner,
        icon,
        area(),
        &first,
        target_center(0),
        policy(),
        painted.handle(),
        Method::ConstantVelocity,
        source,
    )
    .expect("start");
    (tracker, painted)
}

/// Association among 24 same-kind candidates by pixels alone.
fn associate_crowd(owner: Handle, icon: Arc<Icon>) -> Row {
    let mut row = Row::new("associate/synthetic-24");
    let mut pool = FramePool::new(area(), 4).expect("pool");
    let (mut tracker, detector) = start_crowd(owner, icon, &mut pool, None);
    for frame in 1..=WARMUP + FRAMES {
        detector.show(&crowd(frame));
        let image = show(&mut pool, frame, &crowd(frame));
        let start = Instant::now();
        let state = tracker.observe(black_box(&image));
        let elapsed = start.elapsed().as_nanos() as u64;
        assert_eq!(state, State::Visible, "frame {frame}");
        assert_eq!(tracker.position(), target_center(frame), "frame {frame}");
        if frame > WARMUP {
            row.samples.push(elapsed);
        }
    }
    row
}

/// Identity hold: 24 same-kind candidates, one trusted identity.
fn identity_hold(owner: Handle, icon: Arc<Icon>) -> Row {
    let mut row = Row::new("identity/synthetic-24");
    let mut pool = FramePool::new(area(), 4).expect("pool");
    let (mut tracker, detector) = start_crowd(owner, icon, &mut pool, Some(naming()));
    let key = tracker.identity();
    assert_eq!(
        key,
        Some(Identity {
            namespace: 7,
            object: 1,
            generation: 1
        })
    );
    for frame in 1..=WARMUP + FRAMES {
        detector.show(&crowd(frame));
        let image = show(&mut pool, frame, &crowd(frame));
        let start = Instant::now();
        let state = tracker.observe(black_box(&image));
        let elapsed = start.elapsed().as_nanos() as u64;
        assert_eq!(state, State::Visible, "frame {frame}");
        assert_eq!(tracker.identity(), key, "frame {frame}");
        assert_eq!(tracker.position(), target_center(frame), "frame {frame}");
        if frame > WARMUP {
            row.samples.push(elapsed);
        }
    }
    row
}

/// Occlusion and re-acquisition by trusted identity. Returns the samples of
/// the occluded frames and of the frame that re-acquires the target.
fn occlusion(owner: Handle, icon: Arc<Icon>) -> (Row, Row, usize) {
    let mut occluded = Row::new("occluded/synthetic-24");
    let mut reacquired = Row::new("reacquire/synthetic-24");
    let mut pool = FramePool::new(area(), 4).expect("pool");
    let (mut tracker, detector) = start_crowd(owner, icon, &mut pool, Some(naming()));
    let mut recoveries = 0;
    for frame in 1..=WARMUP + FRAMES {
        let hidden = OCCLUSION.contains(&(frame % 20));
        let mut boxes = crowd(frame);
        if hidden {
            boxes.remove(0);
        }
        detector.show(&boxes);
        let image = show(&mut pool, frame, &boxes);
        let start = Instant::now();
        let state = tracker.observe(black_box(&image));
        let elapsed = start.elapsed().as_nanos() as u64;
        let measured = frame > WARMUP;
        if hidden {
            assert_eq!(state, State::Occluded, "frame {frame}");
            assert_eq!(tracker.reference().position(frame as u64 * STEP_US), None);
            if measured {
                occluded.samples.push(elapsed);
            }
        } else {
            assert_eq!(state, State::Visible, "frame {frame}");
            assert_eq!(tracker.position(), target_center(frame), "frame {frame}");
            if frame % 20 == OCCLUSION[1] + 1 {
                recoveries += 1;
                if measured {
                    reacquired.samples.push(elapsed);
                }
            }
        }
    }
    (occluded, reacquired, recoveries)
}

/// Reads on a live reference: the last confirmed position and the velocity.
fn reads(owner: Handle, icon: Arc<Icon>) -> (Row, Row) {
    let mut position = Row::new("read/reference-position");
    let mut velocity = Row::new("read/velocity");
    let mut pool = FramePool::new(area(), 4).expect("pool");
    let (mut tracker, detector) = start_crowd(owner, icon, &mut pool, Some(naming()));
    let reference = tracker.reference();
    for frame in 1..=WARMUP + FRAMES {
        detector.show(&crowd(frame));
        let image = show(&mut pool, frame, &crowd(frame));
        assert_eq!(tracker.observe(&image), State::Visible, "frame {frame}");
        let now = frame as u64 * STEP_US;
        let start = Instant::now();
        let at = reference.position(black_box(now));
        let read = start.elapsed().as_nanos() as u64;
        assert_eq!(at, Some(target_center(frame)), "frame {frame}");
        let start = Instant::now();
        let speed = tracker.velocity_px_s();
        let fit = start.elapsed().as_nanos() as u64;
        assert!(speed.is_some(), "frame {frame}");
        if frame > WARMUP {
            position.samples.push(read);
            velocity.samples.push(fit);
        }
    }
    (position, velocity)
}

/// The two-frame tracker on the same sparse scene, for comparison.
fn legacy_icon_scan(owner: Handle, icon: Arc<Icon>) -> Row {
    let mut row = Row::new("legacy/icon-scan-5");
    let mut pool = FramePool::new(area(), 4).expect("pool");
    let first = show(&mut pool, 0, &sparse(0));
    let mut tracker = Tracker::start(
        owner,
        icon,
        area(),
        &first,
        target_center(0),
        legacy_policy(),
        Method::ConstantVelocity,
        None,
    )
    .expect("start");
    let reference = tracker.reference();
    for frame in 1..=WARMUP + SCAN_FRAMES {
        let image = show(&mut pool, frame, &sparse(frame));
        let start = Instant::now();
        let state = tracker.observe(black_box(&image));
        let elapsed = start.elapsed().as_nanos() as u64;
        assert_eq!(state, State::Visible, "frame {frame}");
        assert_eq!(
            reference.position(frame as u64 * STEP_US),
            Some(target_center(frame)),
            "frame {frame}"
        );
        if frame > WARMUP {
            row.samples.push(elapsed);
        }
    }
    row
}

fn main() {
    let owner = owner();
    let icon = icon();
    let profile = if cfg!(debug_assertions) {
        "dev (unoptimized)"
    } else {
        "release"
    };
    println!("bench_tracking: synthetic frames and detections, no browser, no device, no network");
    println!(
        "profile {profile}; region {W}x{H} BGRA; icon {ICON}x{ICON}; cadence {STEP_US} us; \
         {WARMUP} warmup frames"
    );
    println!("every sample is one call; timer/empty is the cost of the timer itself");
    println!(
        "{:<30} {:>8} {:>11} {:>11} {:>12}",
        "operation", "samples", "p50_us", "p99_us", "ops_per_s"
    );
    let rows = [
        timer_overhead(),
        associate_icon_scan(owner, icon.clone()),
        legacy_icon_scan(owner, icon.clone()),
        associate_synthetic(owner, icon.clone()),
        associate_crowd(owner, icon.clone()),
        identity_hold(owner, icon.clone()),
    ];
    let (occluded, reacquired, recoveries) = occlusion(owner, icon.clone());
    let (position, velocity) = reads(owner, icon);
    for row in &rows {
        row.print();
    }
    occluded.print();
    reacquired.print();
    position.print();
    velocity.print();
    println!("occlusion recoveries: {recoveries}");
    assert!(recoveries >= FRAMES / 20 - 1, "every occlusion recovers");
}
