//! Integration tests for the frame timeline (T-V2): bounded storage and the
//! four sampling windows, all driven by an injected clock and synthetic frames.
use std::sync::Arc;

use hyperreactor_kernel::{
    media::{
        codec::{self, CodecError},
        frame::StoredFrame,
        timeline::{
            Detail, DropReason, FeedSpec, Format, MAX_INSTANTS, Missing, MissingReason, Position, PushOutcome, Scale,
            Selection, SpecError, Timeline, Window, WindowKind,
        },
    },
    roi::Roi,
    testing::MockClock,
};

const BASE: u64 = 10_000_000;

fn roi(x: i32, y: i32, w: u32, h: u32) -> Roi {
    Roi::new(x, y, w, h).expect("valid roi")
}

const AREA_A: fn() -> Roi = || roi(0, 0, 64, 48);
const AREA_B: fn() -> Roi = || roi(64, 0, 32, 24);
const AREA_C: fn() -> Roi = || roi(0, 48, 16, 16);
const TINY: fn() -> Roi = || roi(0, 0, 4, 3);
const VIEWPORT: fn() -> Roi = || roi(0, 0, 1920, 1080);
const TINY_SIZE: usize = 4 * 3 * 4;

/// Pixels that carry the frame id and capture time, so a test can prove that
/// the pixels returned with a selection belong to the selected frame.
fn tagged(id: u64, at_us: u64, len: usize) -> Vec<u8> {
    let mut pixels = vec![0u8; len];
    pixels[..8].copy_from_slice(&id.to_le_bytes());
    pixels[8..16].copy_from_slice(&at_us.to_le_bytes());
    pixels
}

fn id_in_pixels(frame: &StoredFrame) -> u64 {
    u64::from_le_bytes(frame.pixels[..8].try_into().expect("id tag"))
}

fn at_in_pixels(frame: &StoredFrame) -> u64 {
    u64::from_le_bytes(frame.pixels[8..16].try_into().expect("time tag"))
}

fn tiny(id: u64, at_us: u64, scene: u64) -> StoredFrame {
    StoredFrame {
        id,
        width: 4,
        height: 3,
        pixels: tagged(id, at_us, TINY_SIZE),
        encoded: false,
        captured_us: at_us,
        sequence: id,
        scene,
        geometry: TINY(),
    }
}

/// Synthetic capture source: every frame is stamped with the injected clock.
struct Source {
    clock: Arc<MockClock>,
    geometry: Roi,
    scale: Scale,
    dpr: f64,
    scene: u64,
    next_id: u64,
    id_step: u64,
    next_seq: u64,
}

impl Source {
    fn new(clock: Arc<MockClock>, geometry: Roi, scale: Scale, dpr: f64, first_id: u64) -> Self {
        Self {
            clock,
            geometry,
            scale,
            dpr,
            scene: 1,
            next_id: first_id,
            id_step: 1,
            next_seq: 0,
        }
    }

    /// Leaves a gap of `id_step - 1` between the ids of consecutive frames.
    fn stepping(mut self, id_step: u64) -> Self {
        self.id_step = id_step;
        self
    }

    fn feed(&self, window: Window) -> FeedSpec {
        FeedSpec::new("feed", self.scale, window).with_roi(self.geometry)
    }

    fn dimensions(&self) -> (u32, u32) {
        let (w, h) = self.geometry.dimensions();
        match self.scale {
            Scale::Device => (w, h),
            Scale::Css => (
                (f64::from(w) / self.dpr).round() as u32,
                (f64::from(h) / self.dpr).round() as u32,
            ),
        }
    }

    /// Moves the clock to `at_us` and builds the next frame without storing it.
    fn make(&mut self, at_us: u64) -> StoredFrame {
        self.clock.set(at_us);
        let (width, height) = self.dimensions();
        let frame = StoredFrame {
            id: self.next_id,
            width,
            height,
            pixels: tagged(self.next_id, at_us, width as usize * height as usize * 4),
            encoded: false,
            captured_us: at_us,
            sequence: self.next_seq,
            scene: self.scene,
            geometry: self.geometry,
        };
        self.next_id += self.id_step;
        self.next_seq += 1;
        frame
    }

    fn capture_at(&mut self, timeline: &mut Timeline, at_us: u64) -> StoredFrame {
        let frame = self.make(at_us);
        let id = frame.id;
        let outcome = timeline.push(frame.clone());
        assert!(
            matches!(outcome, PushOutcome::Stored { .. }),
            "synthetic frame {id} at {at_us} rejected: {outcome:?}"
        );
        frame
    }

    /// Uniform motion: one frame every `period_us` from `from_us` up to `to_us`.
    fn uniform(&mut self, timeline: &mut Timeline, from_us: u64, to_us: u64, period_us: u64) -> Vec<StoredFrame> {
        let mut frames = Vec::new();
        let mut at = from_us;
        while at <= to_us {
            frames.push(self.capture_at(timeline, at));
            at += period_us;
        }
        frames
    }

    /// Burst: `burst` frames `gap_us` apart at the start of every `cycle_us`.
    fn burst(
        &mut self,
        timeline: &mut Timeline,
        from_us: u64,
        to_us: u64,
        cycle_us: u64,
        gap_us: u64,
        burst: u64,
    ) -> Vec<StoredFrame> {
        let mut frames = Vec::new();
        let mut at = from_us;
        while at <= to_us {
            for k in 0..burst {
                let due = at + k * gap_us;
                if due <= to_us {
                    frames.push(self.capture_at(timeline, due));
                }
            }
            at += cycle_us;
        }
        frames
    }

    /// Frames at the ideal instants of `fps`, rounded to whole microseconds.
    fn ideal(&mut self, timeline: &mut Timeline, from_us: u64, to_us: u64, fps: f64) -> Vec<StoredFrame> {
        let mut frames = Vec::new();
        let mut k = 0u64;
        loop {
            let at = from_us + (k as f64 * 1_000_000.0 / fps).round() as u64;
            if at > to_us {
                break;
            }
            frames.push(self.capture_at(timeline, at));
            k += 1;
        }
        frames
    }
}

/// Captures from several sources at once; source `i` starts `offsets[i]`
/// after `from_us` and then repeats every `periods[i]`.
fn interleave(
    sources: &mut [Source],
    timeline: &mut Timeline,
    from_us: u64,
    to_us: u64,
    periods: &[u64],
    offsets: &[u64],
) {
    let mut due: Vec<(u64, usize)> = Vec::new();
    for (index, &period) in periods.iter().enumerate() {
        let mut at = from_us + offsets[index];
        while at <= to_us {
            due.push((at, index));
            at += period;
        }
    }
    due.sort();
    for (at, index) in due {
        sources[index].capture_at(timeline, at);
    }
}

fn ids(selection: &Selection) -> Vec<u64> {
    selection.frames.iter().map(|frame| frame.id).collect()
}

fn instant(index: usize, at_us: u64) -> Position {
    Position::Instant {
        index,
        target_us: at_us as i64,
    }
}

fn missing_instant(index: usize, at_us: u64, reason: MissingReason) -> Missing {
    Missing {
        position: instant(index, at_us),
        reason,
    }
}

/// Relative frame timestamps must match the expected values within 1 microsecond.
fn assert_relative(selection: &Selection, expected: &[i64]) {
    let relative = selection.relative_times();
    assert_eq!(relative.len(), expected.len(), "relative times {relative:?} vs {expected:?}");
    for (actual, expected) in relative.iter().zip(expected) {
        assert!(
            (actual - expected).abs() <= 1,
            "relative time {actual} differs from {expected} by more than 1 us"
        );
    }
}

fn assert_fps(selection: &Selection, expected: f64) {
    let actual = selection.actual_fps.expect("actual fps must be measurable");
    assert!((actual - expected).abs() < 1e-9, "actual fps {actual} != {expected}");
}

fn assert_tags(selection: &Selection) {
    for frame in &selection.frames {
        assert_eq!(id_in_pixels(frame), frame.id);
        assert_eq!(at_in_pixels(frame), frame.captured_us);
    }
}

/// A timeline holding device-scale frames of `AREA_A` at the given offsets.
fn timeline_with(first_id: u64, offsets_us: &[u64]) -> (Timeline, Arc<MockClock>, Source) {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, first_id);
    for &at in offsets_us {
        source.capture_at(&mut timeline, BASE + at);
    }
    (timeline, clock, source)
}

// ---------------------------------------------------------------- latest

#[test]
fn latest_returns_the_most_recent_frames_within_max_age() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 2_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    let frames = source.uniform(&mut timeline, BASE, BASE + 1_000_000, 125_000);
    assert_eq!(frames.len(), 9);

    let feed = source.feed(Window::Latest {
        count: 3,
        max_age_ms: 400,
    });
    let selection = timeline.select(&feed, clock.now());

    assert_eq!(selection.window, WindowKind::Latest);
    assert_eq!(selection.feed_id, "feed");
    assert_eq!(selection.scene, Some(1));
    assert_eq!(ids(&selection), vec![7, 8, 9]);
    assert_eq!(
        selection.actual_times,
        vec![BASE + 750_000, BASE + 875_000, BASE + 1_000_000]
    );
    assert_relative(&selection, &[-250_000, -125_000, 0]);
    assert!(selection.missing.is_empty());
    assert!(!selection.truncated);
    assert_fps(&selection, 8.0);
    assert_eq!(selection.samples.len(), 3);
    assert_eq!(selection.samples[0].position, Position::Latest { slot: 2 });
    assert_eq!(selection.samples[2].position, Position::Latest { slot: 0 });
    assert!(selection.samples.iter().all(|s| s.delta_us == 0 && s.frame.is_some()));
    assert!(selection.frames.iter().all(|frame| frame.geometry == AREA_A()));
    assert_tags(&selection);
}

#[test]
fn latest_max_age_boundary_and_long_idle_report_missing() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 1_000_000, 125_000);

    // Age exactly max_age_ms is inside the window; one millisecond less is not.
    let at_boundary = source.feed(Window::Latest {
        count: 4,
        max_age_ms: 250,
    });
    let selection = timeline.select(&at_boundary, clock.now());
    assert_eq!(ids(&selection), vec![7, 8, 9]);
    assert_eq!(
        selection.missing,
        vec![Missing {
            position: Position::Latest { slot: 3 },
            reason: MissingReason::TooOld,
        }]
    );
    let just_inside = source.feed(Window::Latest {
        count: 2,
        max_age_ms: 249,
    });
    let selection = timeline.select(&just_inside, clock.now());
    assert_eq!(ids(&selection), vec![8, 9]);
    assert!(selection.missing.is_empty());

    // Long idle: nothing within max_age_ms, although frames are still retained.
    clock.advance(2_000_000);
    let idle = source.feed(Window::Latest {
        count: 2,
        max_age_ms: 1000,
    });
    let selection = timeline.select(&idle, clock.now());
    assert!(selection.frames.is_empty());
    assert!(selection.actual_times.is_empty());
    assert_eq!(selection.actual_fps, None);
    assert_eq!(
        selection.missing,
        vec![
            Missing {
                position: Position::Latest { slot: 0 },
                reason: MissingReason::TooOld,
            },
            Missing {
                position: Position::Latest { slot: 1 },
                reason: MissingReason::TooOld,
            },
        ]
    );
    assert_eq!(timeline.len(), 9);
}

#[test]
fn latest_reports_no_frame_and_scene_change() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    let feed = source.feed(Window::Latest {
        count: 2,
        max_age_ms: 1000,
    });

    let empty = timeline.select(&feed, clock.now());
    assert!(empty.frames.is_empty());
    assert_eq!(
        empty.missing,
        vec![
            Missing {
                position: Position::Latest { slot: 0 },
                reason: MissingReason::NoFrame,
            },
            Missing {
                position: Position::Latest { slot: 1 },
                reason: MissingReason::NoFrame,
            },
        ]
    );

    for at in [0, 100_000, 200_000] {
        source.capture_at(&mut timeline, BASE + at);
    }
    source.scene = 2;
    for at in [300_000, 400_000, 500_000] {
        source.capture_at(&mut timeline, BASE + at);
    }
    assert_eq!(timeline.len(), 6);
    assert_eq!(timeline.scene(), Some(2));

    let selection = timeline.select(&feed, clock.now());
    assert_eq!(ids(&selection), vec![5, 6]);
    assert!(selection.missing.is_empty());
    assert!(selection.frames.iter().all(|frame| frame.scene == 2));

    let five = source.feed(Window::Latest {
        count: 5,
        max_age_ms: 1000,
    });
    let selection = timeline.select(&five, clock.now());
    assert_eq!(ids(&selection), vec![4, 5, 6]);
    assert_eq!(
        selection.missing,
        vec![
            Missing {
                position: Position::Latest { slot: 3 },
                reason: MissingReason::SceneChanged,
            },
            Missing {
                position: Position::Latest { slot: 4 },
                reason: MissingReason::SceneChanged,
            },
        ]
    );
    assert_tags(&selection);
}

// ----------------------------------------------------------------- at_ms

#[test]
fn at_ms_picks_the_nearest_frame_and_reports_the_offset() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    for at in [100_000, 220_000, 340_000, 500_000] {
        source.capture_at(&mut timeline, BASE + at);
    }

    let nearer_later = source.feed(Window::AtMs { at_ms: -200 });
    let selection = timeline.select(&nearer_later, clock.now());
    assert_eq!(selection.window, WindowKind::AtMs);
    assert_eq!(ids(&selection), vec![3]);
    assert_eq!(selection.actual_times, vec![BASE + 340_000]);
    assert_eq!(selection.samples[0].position, instant(0, BASE + 300_000));
    assert_eq!(selection.samples[0].delta_us, 40_000);
    // Relative to the anchor (now), not to the target.
    assert_relative(&selection, &[-160_000]);
    assert!(selection.missing.is_empty());
    assert_eq!(selection.actual_fps, None);

    let nearer_earlier = source.feed(Window::AtMs { at_ms: -240 });
    let selection = timeline.select(&nearer_earlier, clock.now());
    assert_eq!(ids(&selection), vec![2]);
    assert_eq!(selection.samples[0].delta_us, -40_000);
    assert_relative(&selection, &[-280_000]);

    let now = source.feed(Window::AtMs { at_ms: 0 });
    let selection = timeline.select(&now, clock.now());
    assert_eq!(ids(&selection), vec![4]);
    assert_eq!(selection.samples[0].delta_us, 0);
    assert_tags(&selection);

    // A tie between two frames goes to the earlier one.
    let tie_clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut tie_source = Source::new(tie_clock.clone(), AREA_A(), Scale::Device, 1.0, 5);
    for at in [200_000, 300_000] {
        tie_source.capture_at(&mut timeline, BASE + at);
    }
    let tie = tie_source.feed(Window::AtMs { at_ms: -250 });
    // The anchor is fixed at BASE + 500 ms, half-way between the two frames.
    let selection = timeline.select_for_deadline(BASE + 500_000, &tie, tie_clock.now());
    assert_eq!(ids(&selection), vec![5]);
    assert_eq!(selection.samples[0].delta_us, -50_000);
}

#[test]
fn at_ms_outside_the_retention_window_reports_missing_without_frames() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 1_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 2_000_000, 125_000);
    assert_eq!(timeline.len(), 17);

    // The frame exists in storage but is older than now - retention.
    let too_old = source.feed(Window::AtMs { at_ms: -1500 });
    let selection = timeline.select(&too_old, clock.now());
    assert!(selection.frames.is_empty());
    assert!(selection.samples.is_empty());
    assert_eq!(
        selection.missing,
        vec![missing_instant(0, BASE + 500_000, MissingReason::OutOfRetention)]
    );
    assert_eq!(timeline.get(5).map(|frame| frame.captured_us), Some(BASE + 500_000));

    // The boundary itself is inside the window.
    let boundary = source.feed(Window::AtMs { at_ms: -1000 });
    let selection = timeline.select(&boundary, clock.now());
    assert_eq!(ids(&selection), vec![9]);
    assert_eq!(selection.actual_times, vec![BASE + 1_000_000]);
    assert_eq!(selection.samples[0].delta_us, 0);

    // One microsecond later the same instant falls out.
    clock.advance(1);
    let selection = timeline.select_for_deadline(BASE + 2_000_000, &boundary, clock.now());
    assert!(selection.frames.is_empty());
    assert_eq!(
        selection.missing,
        vec![missing_instant(0, BASE + 1_000_000, MissingReason::OutOfRetention)]
    );

    let future = source.feed(Window::AtMs { at_ms: 100 });
    let selection = timeline.select(&future, clock.now());
    assert!(selection.frames.is_empty());
    assert_eq!(
        selection.missing,
        vec![missing_instant(0, BASE + 2_100_001, MissingReason::NotYet)]
    );

    // An instant before the clock's zero is out of retention as well.
    let zero = Arc::new(MockClock::new(0));
    let mut timeline = Timeline::new(1 << 20, 1_000_000);
    let mut source = Source::new(zero.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.capture_at(&mut timeline, 300_000);
    let before_zero = source.feed(Window::AtMs { at_ms: -500 });
    let selection = timeline.select(&before_zero, zero.now());
    assert!(selection.frames.is_empty());
    assert_eq!(
        selection.missing,
        vec![Missing {
            position: Position::Instant {
                index: 0,
                target_us: -200_000,
            },
            reason: MissingReason::OutOfRetention,
        }]
    );
}

#[test]
fn at_ms_after_a_scene_change_reports_missing() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 1_000_000, 250_000);
    source.scene = 2;
    source.uniform(&mut timeline, BASE + 1_500_000, BASE + 2_000_000, 125_000);

    let old_scene = source.feed(Window::AtMs { at_ms: -1500 });
    let selection = timeline.select(&old_scene, clock.now());
    assert!(selection.frames.is_empty());
    assert_eq!(
        selection.missing,
        vec![missing_instant(0, BASE + 500_000, MissingReason::SceneChanged)]
    );
    assert_eq!(selection.scene, Some(2));

    let new_scene = source.feed(Window::AtMs { at_ms: -250 });
    let selection = timeline.select(&new_scene, clock.now());
    assert_eq!(ids(&selection), vec![8]);
    assert_eq!(selection.actual_times, vec![BASE + 1_750_000]);
    assert_eq!(selection.samples[0].delta_us, 0);
    assert!(selection.frames.iter().all(|frame| frame.scene == 2));
}

// -------------------------------------------------------------- range_ms

#[test]
fn range_samples_the_requested_grid_exactly() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 1_000_000, 125_000);

    let feed = source.feed(Window::RangeMs {
        range_ms: [-1000, 0],
        fps: 8.0,
    });
    let selection = timeline.select(&feed, clock.now());
    assert_eq!(selection.window, WindowKind::RangeMs);
    assert_eq!(selection.requested_fps, Some(8.0));
    assert_eq!(ids(&selection), (1..=9).collect::<Vec<_>>());
    assert_eq!(selection.actual_times.len(), 9);
    assert!(selection.missing.is_empty());
    assert!(!selection.truncated);
    assert_fps(&selection, 8.0);
    assert!(selection.samples.iter().all(|s| s.delta_us == 0));
    assert_eq!(selection.samples[0].position, instant(0, BASE));
    assert_eq!(selection.samples[8].position, instant(8, BASE + 1_000_000));
    let expected: Vec<i64> = (0..9).map(|k| -1_000_000 + k * 125_000).collect();
    assert_relative(&selection, &expected);

    let inner = source.feed(Window::RangeMs {
        range_ms: [-500, -250],
        fps: 8.0,
    });
    let selection = timeline.select(&inner, clock.now());
    assert_eq!(ids(&selection), vec![5, 6, 7]);
    assert_relative(&selection, &[-500_000, -375_000, -250_000]);
    assert_tags(&selection);
}

#[test]
fn range_keeps_relative_timestamps_within_one_microsecond_for_uneven_periods() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    // A 60 Hz source sampled at 30 fps: 16666.67 us and 33333.33 us periods.
    let frames = source.ideal(&mut timeline, BASE, BASE + 100_000, 60.0);
    assert_eq!(frames.len(), 7);

    let feed = source.feed(Window::RangeMs {
        range_ms: [-100, 0],
        fps: 30.0,
    });
    let selection = timeline.select(&feed, clock.now());
    assert_eq!(selection.samples.len(), 4);
    assert!(selection.missing.is_empty());
    for (k, actual) in selection.relative_times().into_iter().enumerate() {
        let ideal = -100_000.0 + k as f64 * (1_000_000.0 / 30.0);
        assert!(
            (actual as f64 - ideal).abs() <= 1.0,
            "sample {k}: relative time {actual} is more than 1 us from {ideal}"
        );
    }
    assert_eq!(
        selection.actual_times,
        vec![BASE, BASE + 33_333, BASE + 66_667, BASE + 100_000]
    );
}

#[test]
fn range_reports_gaps_when_the_source_is_sparser_than_the_request() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 1_000_000, 250_000);

    let feed = source.feed(Window::RangeMs {
        range_ms: [-1000, 0],
        fps: 8.0,
    });
    let selection = timeline.select(&feed, clock.now());
    assert_eq!(ids(&selection), vec![1, 2, 3, 4, 5]);
    assert_fps(&selection, 4.0);
    assert_eq!(
        selection.missing,
        vec![
            missing_instant(1, BASE + 125_000, MissingReason::Gap),
            missing_instant(3, BASE + 375_000, MissingReason::Gap),
            missing_instant(5, BASE + 625_000, MissingReason::Gap),
            missing_instant(7, BASE + 875_000, MissingReason::Gap),
        ]
    );

    // A long idle inside the range: only its two ends have frames.
    let idle_clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut idle = Source::new(idle_clock.clone(), AREA_A(), Scale::Device, 1.0, 6);
    idle.capture_at(&mut timeline, BASE);
    idle.capture_at(&mut timeline, BASE + 1_000_000);
    let selection = timeline.select(&idle.feed(Window::RangeMs {
        range_ms: [-1000, 0],
        fps: 8.0,
    }), idle_clock.now());
    assert_eq!(ids(&selection), vec![6, 7]);
    assert_fps(&selection, 1.0);
    assert_eq!(selection.missing.len(), 7);
    assert!(selection.missing.iter().all(|m| m.reason == MissingReason::Gap));
    assert_relative(&selection, &[-1_000_000, 0]);
}

#[test]
fn range_takes_the_nearest_frame_in_each_half_period_cell() {
    // Equal distance on both sides: the earlier frame wins.
    let (timeline, clock, source) = timeline_with(1, &[900_000, 1_000_000]);
    let tie = source.feed(Window::RangeMs {
        range_ms: [-50, 0],
        fps: 8.0,
    });
    let selection = timeline.select(&tie, clock.now());
    assert_eq!(ids(&selection), vec![1]);
    assert_eq!(selection.samples[0].delta_us, -50_000);

    // A frame just outside half a period is not a sample for this instant.
    let (timeline, clock, source) = timeline_with(3, &[930_000, 1_030_000]);
    let near = source.feed(Window::RangeMs {
        range_ms: [-30, 0],
        fps: 8.0,
    });
    let selection = timeline.select(&near, clock.now());
    assert_eq!(ids(&selection), vec![4]);
    assert_eq!(selection.samples[0].delta_us, 30_000);

    // A frame on the cell edge belongs to the earlier instant only.
    let (timeline, clock, source) = timeline_with(5, &[625_000, 750_000, 1_000_000]);
    let edge = source.feed(Window::RangeMs {
        range_ms: [-500, 0],
        fps: 4.0,
    });
    let selection = timeline.select(&edge, clock.now());
    assert_eq!(ids(&selection), vec![5, 6, 7]);
    assert_eq!(
        selection.actual_times,
        vec![BASE + 625_000, BASE + 750_000, BASE + 1_000_000]
    );
    assert_eq!(selection.samples[0].delta_us, 125_000);
    assert!(selection.missing.is_empty());

    let (timeline, clock, _source) = timeline_with(8, &[625_000]);
    let selection = timeline.select(&edge, clock.now());
    assert_eq!(ids(&selection), vec![8]);
    assert_eq!(
        selection.missing,
        vec![
            missing_instant(0, BASE + 125_000, MissingReason::Gap),
            missing_instant(1, BASE + 375_000, MissingReason::Gap),
        ]
    );
}

#[test]
fn range_reads_bursts_at_the_requested_rate() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    // Burst-gap capture: three 60 Hz frames at the start of every 125 ms cycle.
    let frames = source.burst(&mut timeline, BASE, BASE + 1_000_000, 125_000, 16_667, 3);
    assert_eq!(frames.len(), 25);

    let eight = source.feed(Window::RangeMs {
        range_ms: [-1000, 0],
        fps: 8.0,
    });
    let selection = timeline.select(&eight, clock.now());
    assert_eq!(ids(&selection), vec![1, 4, 7, 10, 13, 16, 19, 22, 25]);
    assert_fps(&selection, 8.0);
    assert!(selection.missing.is_empty());
    assert!(selection.samples.iter().all(|s| s.delta_us == 0));

    let sixteen = source.feed(Window::RangeMs {
        range_ms: [-1000, 0],
        fps: 16.0,
    });
    let selection = timeline.select(&sixteen, clock.now());
    assert_eq!(selection.samples.len(), 17);
    assert!(selection.missing.is_empty());
    assert_fps(&selection, 16.0);
    let mut unique = ids(&selection);
    unique.dedup();
    assert_eq!(unique.len(), 17, "a frame must not serve two instants");
    // The second instant of each cycle takes the third frame of the burst.
    assert_eq!(selection.samples[1].frame.map(|frame| frame.id), Some(3));
    assert_eq!(selection.samples[1].delta_us, -29_166);
    assert_tags(&selection);
}

#[test]
fn range_after_a_scene_change_reports_old_scene_instants_as_missing() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 500_000, 125_000);
    source.scene = 2;
    source.uniform(&mut timeline, BASE + 625_000, BASE + 1_000_000, 125_000);

    let feed = source.feed(Window::RangeMs {
        range_ms: [-1000, 0],
        fps: 8.0,
    });
    let selection = timeline.select(&feed, clock.now());
    assert_eq!(ids(&selection), vec![6, 7, 8, 9]);
    assert!(selection.frames.iter().all(|frame| frame.scene == 2));
    assert_eq!(
        selection.missing,
        vec![
            missing_instant(0, BASE, MissingReason::SceneChanged),
            missing_instant(1, BASE + 125_000, MissingReason::SceneChanged),
            missing_instant(2, BASE + 250_000, MissingReason::SceneChanged),
            missing_instant(3, BASE + 375_000, MissingReason::SceneChanged),
            missing_instant(4, BASE + 500_000, MissingReason::SceneChanged),
        ]
    );

    // A geometry that only the old scene captured has no frame at all now.
    let other_clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut old = Source::new(other_clock.clone(), AREA_B(), Scale::Device, 1.0, 100);
    old.uniform(&mut timeline, BASE, BASE + 500_000, 125_000);
    let mut current = Source::new(other_clock.clone(), AREA_A(), Scale::Device, 1.0, 200);
    current.scene = 2;
    current.uniform(&mut timeline, BASE + 625_000, BASE + 1_000_000, 125_000);
    let selection = timeline.select(
        &old.feed(Window::RangeMs {
            range_ms: [-1000, 0],
            fps: 8.0,
        }),
        other_clock.now(),
    );
    assert!(selection.frames.is_empty());
    assert_eq!(selection.missing.len(), 9);
    assert!(selection.missing.iter().all(|m| m.reason == MissingReason::SceneChanged));
}

// ----------------------------------------------------- budget and sharing

#[test]
fn budget_max_frames_truncates_to_the_newest_frames() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 1_000_000, 125_000);

    let feed = source
        .feed(Window::RangeMs {
            range_ms: [-1000, 0],
            fps: 8.0,
        })
        .with_budget(Some(4), None);
    let selection = timeline.select(&feed, clock.now());
    assert!(selection.truncated);
    assert_eq!(ids(&selection), vec![6, 7, 8, 9]);
    assert_fps(&selection, 8.0);
    assert_eq!(
        selection.missing,
        (0..5)
            .map(|k| missing_instant(k, BASE + k as u64 * 125_000, MissingReason::Budget))
            .collect::<Vec<_>>()
    );
    assert!(selection.samples[..5].iter().all(|s| s.frame.is_none() && s.delta_us == 0));
    assert!(selection.samples[5..].iter().all(|s| s.frame.is_some()));

    let none = source.feed(Window::AtMs { at_ms: 0 }).with_budget(Some(0), None);
    let selection = timeline.select(&none, clock.now());
    assert!(selection.truncated);
    assert!(selection.frames.is_empty());
    assert_eq!(
        selection.missing,
        vec![missing_instant(0, BASE + 1_000_000, MissingReason::Budget)]
    );
}

#[test]
fn budget_max_bytes_truncates_to_the_newest_frames_that_fit() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), TINY(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 1_000_000, 125_000);

    for (limit, kept) in [(200, 4), (190, 3), (48, 1), (47, 0)] {
        let feed = source
            .feed(Window::RangeMs {
                range_ms: [-1000, 0],
                fps: 8.0,
            })
            .with_budget(None, Some(limit));
        let selection = timeline.select(&feed, clock.now());
        assert!(selection.truncated, "limit {limit}");
        assert_eq!(selection.frames.len(), kept, "limit {limit}");
        assert_eq!(selection.bytes, kept * TINY_SIZE, "limit {limit}");
        assert!(selection.bytes <= limit as usize);
        assert_eq!(selection.missing.len(), 9 - kept);
        assert!(selection.missing.iter().all(|m| m.reason == MissingReason::Budget));
        if kept > 0 {
            assert_eq!(selection.frames.last().unwrap().id, 9);
        }
    }

    let latest = source
        .feed(Window::Latest {
            count: 5,
            max_age_ms: 1000,
        })
        .with_budget(None, Some(100));
    let selection = timeline.select(&latest, clock.now());
    assert!(selection.truncated);
    assert_eq!(ids(&selection), vec![8, 9]);
    assert_eq!(selection.bytes, 96);
    assert_eq!(selection.missing.len(), 3);
    assert!(selection.missing.iter().all(|m| m.reason == MissingReason::Budget));
}

#[test]
fn feeds_with_different_rois_and_frame_rates_do_not_contaminate() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut sources = [
        Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1),
        Source::new(clock.clone(), AREA_B(), Scale::Device, 1.0, 101),
    ];
    interleave(&mut sources, &mut timeline, BASE, BASE + 1_000_000, &[125_000, 200_000], &[0, 0]);
    assert_eq!(timeline.len(), 15);

    let feed_a = sources[0].feed(Window::RangeMs {
        range_ms: [-1000, 0],
        fps: 8.0,
    });
    let feed_b = sources[1].feed(Window::RangeMs {
        range_ms: [-1000, 0],
        fps: 5.0,
    });
    let feed_c = FeedSpec::new(
        "c",
        Scale::Device,
        Window::Latest {
            count: 2,
            max_age_ms: 1000,
        },
    )
    .with_roi(AREA_C());
    let now = clock.now();

    let (a, b, c) = (
        timeline.select(&feed_a, now),
        timeline.select(&feed_b, now),
        timeline.select(&feed_c, now),
    );
    assert_eq!(ids(&a), (1..=9).collect::<Vec<_>>());
    assert_eq!(ids(&b), (101..=106).collect::<Vec<_>>());
    assert_eq!(a.actual_times, (0..9).map(|k| BASE + k * 125_000).collect::<Vec<_>>());
    assert_eq!(b.actual_times, (0..6).map(|k| BASE + k * 200_000).collect::<Vec<_>>());
    assert_fps(&a, 8.0);
    assert_fps(&b, 5.0);
    assert!(a.missing.is_empty() && b.missing.is_empty());
    assert!(a.frames.iter().all(|frame| frame.geometry == AREA_A()));
    assert!(b.frames.iter().all(|frame| frame.geometry == AREA_B()));
    assert_tags(&a);
    assert_tags(&b);
    assert!(c.frames.is_empty());
    assert!(c.missing.iter().all(|m| m.reason == MissingReason::NoFrame));

    // Sampling both feeds again at the same instant gives the same answer.
    let (again_a, again_b) = (timeline.select(&feed_a, now), timeline.select(&feed_b, now));
    assert_eq!(ids(&again_a), ids(&a));
    assert_eq!(ids(&again_b), ids(&b));
    assert_eq!(again_a.missing, a.missing);
    assert_eq!(again_b.missing, b.missing);
    assert_eq!(again_a.actual_times, a.actual_times);
    assert_eq!(again_b.actual_times, b.actual_times);
}

#[test]
fn one_frame_serves_several_feeds_and_is_counted_once() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), TINY(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 1_000_000, 125_000);

    let wide = source.feed(Window::RangeMs {
        range_ms: [-1000, 0],
        fps: 8.0,
    });
    let narrow = source.feed(Window::Latest {
        count: 5,
        max_age_ms: 600,
    });
    let (a, b) = (timeline.select(&wide, clock.now()), timeline.select(&narrow, clock.now()));
    assert_eq!(ids(&a), (1..=9).collect::<Vec<_>>());
    assert_eq!(ids(&b), vec![5, 6, 7, 8, 9]);
    assert_eq!(a.bytes, 9 * TINY_SIZE);
    assert_eq!(b.bytes, 5 * TINY_SIZE);
    for id in 5..=9 {
        let in_a = a.frames.iter().find(|frame| frame.id == id).expect("in wide selection");
        let in_b = b.frames.iter().find(|frame| frame.id == id).expect("in narrow selection");
        assert!(std::ptr::eq(*in_a, *in_b), "frame {id} must be the same stored frame");
    }
    let mut unique = ids(&a);
    unique.dedup();
    assert_eq!(unique.len(), a.frames.len());
    // Stored once: the timeline holds nine frames, not fourteen.
    let stats = timeline.stats();
    assert_eq!((stats.frames, stats.bytes), (9, 9 * TINY_SIZE));
}

// ------------------------------------------------------ storage behaviour

#[test]
fn pinned_frames_are_not_evicted_and_nothing_is_evicted_for_them() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(4 * TINY_SIZE, 500_000);
    let mut source = Source::new(clock.clone(), TINY(), Scale::Device, 1.0, 1);
    let push = |timeline: &mut Timeline, source: &mut Source, id: u64| {
        source.next_id = id;
        timeline.push(source.make(BASE + (id - 1) * 100_000))
    };
    for id in 1..=4 {
        assert_eq!(push(&mut timeline, &mut source, id), PushOutcome::Stored { evicted: vec![] });
    }
    assert!(timeline.pin(1) && timeline.pin(2) && timeline.pin(2));
    assert_eq!(timeline.pin_count(2), 2);

    for (id, evicted) in [(5, 3), (6, 4), (7, 5), (8, 6), (9, 7), (10, 8)] {
        assert_eq!(
            push(&mut timeline, &mut source, id),
            PushOutcome::Stored { evicted: vec![evicted] },
            "frame {id}"
        );
    }
    assert_eq!(timeline.stats().evicted, 6);
    assert!(timeline.get(1).is_some() && timeline.get(2).is_some());
    assert!(timeline.get(3).is_none() && timeline.get(8).is_none());

    // With every stored frame pinned, a new frame has nowhere to go.
    assert!(timeline.pin(9) && timeline.pin(10));
    assert_eq!(push(&mut timeline, &mut source, 11), PushOutcome::Dropped(DropReason::AllPinned));
    assert_eq!(timeline.stats().dropped, 1);
    assert_eq!(timeline.stats().frames, 4);
    assert_eq!(timeline.stats().pinned, 4);

    // One unpin of a twice-pinned frame keeps it pinned.
    assert!(timeline.unpin(2));
    assert_eq!(timeline.pin_count(2), 1);
    assert!(timeline.unpin(2));
    assert_eq!(timeline.pin_count(2), 0);
    assert_eq!(push(&mut timeline, &mut source, 12), PushOutcome::Stored { evicted: vec![2] });
    assert!(timeline.unpin(1));
    assert!(!timeline.unpin(1));
    assert_eq!(push(&mut timeline, &mut source, 13), PushOutcome::Stored { evicted: vec![1] });
    assert_eq!(push(&mut timeline, &mut source, 14), PushOutcome::Stored { evicted: vec![12] });
    assert!(!timeline.pin(99) && !timeline.unpin(99));
    assert_eq!(timeline.pin_count(99), 0);

    // Expiry skips pinned frames (9 and 10 are still held).
    clock.set(BASE + 2_100_000);
    assert_eq!(timeline.expire(clock.now()), vec![13, 14]);
    assert_eq!(timeline.stats().expired, 2);
    assert_eq!(timeline.stats().pinned, 2);
    assert_eq!(timeline.get(10).map(|frame| frame.captured_us), Some(BASE + 900_000));
}

#[test]
fn retention_window_boundary_is_inclusive() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 1_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    for at in [0, 500_000, 1_000_000] {
        source.capture_at(&mut timeline, BASE + at);
    }
    let latest = source.feed(Window::Latest {
        count: 3,
        max_age_ms: 5000,
    });

    assert!(timeline.expire(clock.now()).is_empty());
    assert_eq!(ids(&timeline.select(&latest, clock.now())), vec![1, 2, 3]);

    clock.advance(1);
    // Before expire() the frame is still stored, so the slot says why it is gone.
    let selection = timeline.select(&latest, clock.now());
    assert_eq!(ids(&selection), vec![2, 3]);
    assert_eq!(
        selection.missing,
        vec![Missing {
            position: Position::Latest { slot: 2 },
            reason: MissingReason::OutOfRetention,
        }]
    );
    assert_eq!(timeline.expire(clock.now()), vec![1]);
    let selection = timeline.select(&latest, clock.now());
    assert_eq!(ids(&selection), vec![2, 3]);
    assert_eq!(
        selection.missing,
        vec![Missing {
            position: Position::Latest { slot: 2 },
            reason: MissingReason::NoFrame,
        }]
    );

    let range = source.feed(Window::RangeMs {
        range_ms: [-1000, 0],
        fps: 2.0,
    });
    let selection = timeline.select(&range, clock.now());
    assert_eq!(ids(&selection), vec![2, 3]);
    assert_eq!(
        selection.missing,
        vec![missing_instant(0, BASE + 1, MissingReason::Gap)]
    );
}

#[test]
fn push_validates_frames_and_keeps_chronological_order() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(200, 5_000_000);
    let mut source = Source::new(clock.clone(), TINY(), Scale::Device, 1.0, 1);
    let valid = source.capture_at(&mut timeline, BASE + 300_000);
    assert_eq!(timeline.stats().pushed, 1);

    for frame in [
        StoredFrame { width: 0, ..valid.clone() },
        StoredFrame { pixels: vec![0; 47], ..valid.clone() },
        StoredFrame { pixels: Vec::new(), ..valid.clone() },
    ] {
        assert_eq!(timeline.push(frame), PushOutcome::Dropped(DropReason::Invalid));
    }
    assert_eq!(
        timeline.push(StoredFrame { id: 1, ..valid.clone() }),
        PushOutcome::Dropped(DropReason::DuplicateId)
    );
    let mut small = Timeline::new(64, 5_000_000);
    let too_large = StoredFrame {
        id: 2,
        width: 64,
        height: 48,
        pixels: vec![0; 64 * 48 * 4],
        ..valid
    };
    assert_eq!(small.push(too_large), PushOutcome::Dropped(DropReason::TooLarge));
    assert_eq!(small.stats().dropped, 1);
    let stats = timeline.stats();
    assert_eq!((stats.pushed, stats.dropped, stats.frames, stats.bytes), (1, 4, 1, TINY_SIZE));

    // Out-of-order arrival is stored in capture order.
    for (id, at) in [(3, 100_000), (4, 200_000)] {
        assert!(matches!(timeline.push(tiny(id, BASE + at, 1)), PushOutcome::Stored { .. }));
    }
    let times: Vec<u64> = timeline.frames().map(|frame| frame.captured_us).collect();
    assert_eq!(times, vec![BASE + 100_000, BASE + 200_000, BASE + 300_000]);

    // An older frame from another scene does not become the current scene.
    timeline.push(tiny(5, BASE + 50_000, 2));
    assert_eq!(timeline.scene(), Some(1));
    timeline.push(tiny(6, BASE + 400_000, 2));
    assert_eq!(timeline.scene(), Some(2));

    let latest = source.feed(Window::Latest {
        count: 3,
        max_age_ms: 1000,
    });
    let selection = timeline.select(&latest, BASE + 400_000);
    assert_eq!(ids(&selection), vec![6]);
    assert_eq!(
        selection.missing,
        vec![
            Missing {
                position: Position::Latest { slot: 1 },
                reason: MissingReason::SceneChanged,
            },
            Missing {
                position: Position::Latest { slot: 2 },
                reason: MissingReason::SceneChanged,
            },
        ]
    );
}

// ------------------------------------------------------------- isolation

#[test]
fn scale_separates_css_and_device_frames_of_one_geometry() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    timeline.set_viewport(VIEWPORT(), 2.0);
    let mut sources = [
        Source::new(clock.clone(), AREA_A(), Scale::Device, 2.0, 1).stepping(2),
        Source::new(clock.clone(), AREA_A(), Scale::Css, 2.0, 2).stepping(2),
    ];
    interleave(&mut sources, &mut timeline, BASE, BASE + 900_000, &[200_000, 200_000], &[0, 100_000]);
    let (device, css) = (&sources[0], &sources[1]);

    let latest = Window::Latest {
        count: 5,
        max_age_ms: 1000,
    };
    let selection = timeline.select(&device.feed(latest), clock.now());
    assert_eq!(ids(&selection), vec![1, 3, 5, 7, 9]);
    assert!(selection.frames.iter().all(|frame| (frame.width, frame.height) == (64, 48)));
    let selection = timeline.select(&css.feed(latest), clock.now());
    assert_eq!(ids(&selection), vec![2, 4, 6, 8, 10]);
    assert!(selection.frames.iter().all(|frame| (frame.width, frame.height) == (32, 24)));

    // CSS frames sit exactly on the 5 fps instants; the device feed still takes
    // its own frames, half a period away.
    let range = Window::RangeMs {
        range_ms: [-800, 0],
        fps: 5.0,
    };
    let selection = timeline.select(&device.feed(range), clock.now());
    assert_eq!(ids(&selection), vec![1, 3, 5, 7, 9]);
    assert!(selection.samples.iter().all(|s| s.delta_us == -100_000));
    let selection = timeline.select(&css.feed(range), clock.now());
    assert_eq!(ids(&selection), vec![2, 4, 6, 8, 10]);
    assert!(selection.samples.iter().all(|s| s.delta_us == 0));

    // Without a viewport the CSS scale cannot be resolved.
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut sources = [
        Source::new(clock.clone(), AREA_A(), Scale::Device, 2.0, 1).stepping(2),
        Source::new(clock.clone(), AREA_A(), Scale::Css, 2.0, 2).stepping(2),
    ];
    interleave(&mut sources, &mut timeline, BASE, BASE + 900_000, &[200_000, 200_000], &[0, 100_000]);
    let selection = timeline.select(&sources[1].feed(latest), clock.now());
    assert!(selection.frames.is_empty());
    assert_eq!(selection.missing.len(), 5);
    assert!(selection.missing.iter().all(|m| m.reason == MissingReason::ViewportUnknown));
    assert_eq!(ids(&timeline.select(&sources[0].feed(latest), clock.now())), vec![1, 3, 5, 7, 9]);
}

#[test]
fn full_viewport_feeds_use_the_declared_viewport() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 26, 5_000_000);
    let mut sources = [
        Source::new(clock.clone(), VIEWPORT(), Scale::Device, 1.0, 1),
        Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 101),
    ];
    interleave(&mut sources, &mut timeline, BASE, BASE + 200_000, &[100_000, 100_000], &[0, 0]);
    let feed = FeedSpec::new(
        "full",
        Scale::Device,
        Window::Latest {
            count: 3,
            max_age_ms: 1000,
        },
    );

    // No viewport declared: a roi: null feed cannot be resolved.
    let selection = timeline.select(&feed, clock.now());
    assert!(selection.frames.is_empty());
    assert!(selection.missing.iter().all(|m| m.reason == MissingReason::ViewportUnknown));

    timeline.set_viewport(VIEWPORT(), 1.0);
    assert_eq!(timeline.viewport(), Some(VIEWPORT()));
    assert_eq!(timeline.device_pixel_ratio(), Some(1.0));
    let selection = timeline.select(&feed, clock.now());
    assert_eq!(ids(&selection), vec![1, 2, 3]);
    assert!(selection.frames.iter().all(|frame| frame.geometry == VIEWPORT()));

    // A different declared viewport does not borrow the old frames.
    timeline.set_viewport(roi(0, 0, 1280, 720), 1.0);
    let selection = timeline.select(&feed, clock.now());
    assert!(selection.frames.is_empty());
    assert!(selection.missing.iter().all(|m| m.reason == MissingReason::NoFrame));
}

#[test]
fn css_scale_accepts_fractional_ratios_and_unity() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    timeline.set_viewport(VIEWPORT(), 1.25);
    let mut css = Source::new(clock.clone(), AREA_A(), Scale::Css, 1.25, 1);
    css.capture_at(&mut timeline, BASE);
    let feed = css.feed(Window::AtMs { at_ms: 0 });
    let selection = timeline.select(&feed, clock.now());
    assert_eq!(ids(&selection), vec![1]);
    assert_eq!((selection.frames[0].width, selection.frames[0].height), (51, 38));

    // At ratio 1.25 a device-scale frame is not a CSS frame.
    let mut device = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.25, 2);
    device.capture_at(&mut timeline, BASE + 100_000);
    let device_feed = device.feed(Window::AtMs { at_ms: 0 });
    let selection = timeline.select(&feed, clock.now());
    assert_eq!(ids(&selection), vec![1]);
    assert!(selection.missing.is_empty());
    assert_eq!(ids(&timeline.select(&device_feed, clock.now())), vec![2]);

    // At ratio 1 CSS pixels are physical pixels, so both scales see the frame.
    timeline.set_viewport(VIEWPORT(), 1.0);
    let selection = timeline.select(&feed, clock.now());
    assert_eq!(ids(&selection), vec![2]);
    assert_eq!(ids(&timeline.select(&device_feed, clock.now())), vec![2]);
}

#[test]
fn css_scale_below_unity_matches_the_reported_physical_size() {
    // Each valid CSS image covers 7.5 x 4.5 physical pixels, rounded up to
    // 8 x 5. At 0.25 the rounding alone spans two CSS pixels.
    let geometry = roi(0, 0, 8, 5);
    let window = Window::Latest { count: 1, max_age_ms: 1000 };
    let css = FeedSpec::new("css", Scale::Css, window);
    let device = FeedSpec::new("device", Scale::Device, window);
    for (dpr, w, h, too_wide, too_tall) in [
        (0.75, 10, 6, 12, 8),
        (0.5, 15, 9, 17, 11),
        (0.25, 30, 18, 34, 22),
    ] {
        let mut timeline = Timeline::new(1 << 20, 5_000_000);
        timeline.set_viewport(geometry, dpr);
        for (id, width, height) in [(1, w, h), (2, too_wide, h), (3, w, too_tall), (4, 8, 5)] {
            let at = BASE + id;
            let frame = StoredFrame {
                width,
                height,
                geometry,
                pixels: tagged(id, at, width as usize * height as usize * 4),
                ..tiny(id, at, 1)
            };
            assert!(matches!(timeline.push(frame), PushOutcome::Stored { .. }));
        }
        let now = BASE + 4;
        assert_eq!(ids(&timeline.select(&css, now)), [1], "DPR {dpr}");
        assert_eq!(ids(&timeline.select_prepared(&css, now, now)), [1], "DPR {dpr}");
        assert_eq!(ids(&timeline.select(&device, now)), [4]);
    }
}

#[test]
fn css_scale_rejects_non_positive_and_non_finite_ratios() {
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    timeline.push(tiny(1, BASE, 1));
    let css = FeedSpec::new("css", Scale::Css, Window::AtMs { at_ms: 0 });
    for dpr in [0.0, -0.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        timeline.set_viewport(TINY(), dpr);
        assert_eq!(timeline.device_pixel_ratio(), None);
        let selection = timeline.select(&css, BASE);
        assert!(selection.frames.is_empty());
        assert_eq!(selection.missing[0].reason, MissingReason::ViewportUnknown);
    }
}

// ------------------------------------------------------- preroll and specs

#[test]
fn select_for_deadline_serves_history_and_reports_pending_instants() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 600_000, 125_000);
    let deadline = BASE + 1_000_000;
    let feed = source.feed(Window::PrerollMs {
        preroll_ms: 1000,
        fps: 8.0,
    });

    // Pre-roll time: history is served, the rest of the window is not captured yet.
    let early = timeline.select_for_deadline(deadline, &feed, clock.now());
    assert_eq!(early.window, WindowKind::PrerollMs);
    assert_eq!(early.anchor_us, deadline);
    assert_eq!(early.now_us, BASE + 500_000);
    assert_eq!(ids(&early), vec![1, 2, 3, 4, 5]);
    assert_relative(&early, &[-1_000_000, -875_000, -750_000, -625_000, -500_000]);
    assert_eq!(
        early.missing,
        vec![
            missing_instant(5, BASE + 625_000, MissingReason::NotYet),
            missing_instant(6, BASE + 750_000, MissingReason::NotYet),
            missing_instant(7, BASE + 875_000, MissingReason::NotYet),
            missing_instant(8, BASE + 1_000_000, MissingReason::NotYet),
        ]
    );
    // A selection borrows the timeline, so the host keeps ids and pins after it.
    for id in ids(&early) {
        assert!(timeline.pin(id));
    }

    source.uniform(&mut timeline, BASE + 625_000, deadline, 125_000);
    let on_time = timeline.select_for_deadline(deadline, &feed, clock.now());
    assert_eq!(ids(&on_time), (1..=9).collect::<Vec<_>>());
    assert!(on_time.missing.is_empty());
    assert_fps(&on_time, 8.0);
    assert_relative(
        &on_time,
        &[
            -1_000_000, -875_000, -750_000, -625_000, -500_000, -375_000, -250_000, -125_000, 0,
        ],
    );

    // select() anchors at now, which at the deadline is the same selection.
    let plain = timeline.select(&feed, clock.now());
    assert_eq!(ids(&plain), ids(&on_time));
    assert_eq!(plain.missing, on_time.missing);
    assert_eq!(plain.actual_times, on_time.actual_times);

    // A late selection still sees the whole window while it is retained.
    clock.advance(100_000);
    assert_eq!(
        ids(&timeline.select_for_deadline(deadline, &feed, clock.now())),
        (1..=9).collect::<Vec<_>>()
    );
    assert_tags(&on_time);
}

#[test]
fn preroll_reports_gaps_and_honours_the_budget() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 1_000_000, 500_000);
    let window = Window::PrerollMs {
        preroll_ms: 1000,
        fps: 4.0,
    };

    let selection = timeline.select(&source.feed(window), clock.now());
    assert_eq!(ids(&selection), vec![1, 2, 3]);
    assert_fps(&selection, 2.0);
    assert_eq!(
        selection.missing,
        vec![
            missing_instant(1, BASE + 250_000, MissingReason::Gap),
            missing_instant(3, BASE + 750_000, MissingReason::Gap),
        ]
    );

    let budgeted = source.feed(window).with_budget(Some(2), None);
    let selection = timeline.select(&budgeted, clock.now());
    assert!(selection.truncated);
    assert_eq!(ids(&selection), vec![2, 3]);
    assert_eq!(
        selection.missing,
        vec![
            missing_instant(0, BASE, MissingReason::Budget),
            missing_instant(1, BASE + 250_000, MissingReason::Gap),
            missing_instant(3, BASE + 750_000, MissingReason::Gap),
        ]
    );

    // The trigger instant is on the grid even when preroll_ms is not a
    // multiple of the period: instants count back from the deadline.
    let uneven = source.feed(Window::PrerollMs {
        preroll_ms: 1000,
        fps: 3.0,
    });
    let selection = timeline.select(&uneven, clock.now());
    assert_eq!(selection.samples.len() + selection.missing.len(), 4);
    assert_eq!(selection.samples[0].position, instant(0, BASE + 1));
    assert_eq!(selection.samples[2].position, instant(3, BASE + 1_000_000));
    assert_eq!(ids(&selection), vec![1, 2, 3]);
    assert_eq!(selection.samples[2].delta_us, 0);
    assert_eq!(
        selection.missing,
        vec![missing_instant(2, BASE + 666_667, MissingReason::Gap)]
    );
}

#[test]
fn pins_keep_preroll_frames_until_the_deadline() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(6 * TINY_SIZE, 5_000_000);
    let mut source = Source::new(clock.clone(), TINY(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 500_000, 125_000);
    let deadline = BASE + 1_000_000;
    let feed = source.feed(Window::PrerollMs {
        preroll_ms: 1000,
        fps: 8.0,
    });

    let early = timeline.select_for_deadline(deadline, &feed, clock.now());
    assert_eq!(ids(&early), vec![1, 2, 3, 4, 5]);
    for id in ids(&early) {
        assert!(timeline.pin(id));
    }
    source.uniform(&mut timeline, BASE + 625_000, deadline, 125_000);
    for id in 1..=5 {
        assert!(timeline.get(id).is_some(), "pinned frame {id} must survive capacity pressure");
    }
    assert_eq!(timeline.stats().evicted, 3);

    // The host resolves its pinned frames by id, whatever a fresh selection says.
    for id in 1..=5 {
        assert_eq!(timeline.pixels(id).map(|pixels| pixels.len()), Ok(TINY_SIZE));
        assert!(timeline.unpin(id));
    }
    assert_eq!(timeline.stats().pinned, 0);
}

#[test]
fn invalid_windows_report_invalid_spec() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 1_000_000, 125_000);

    let invalid = [
        Window::RangeMs { range_ms: [-1000, 0], fps: 0.0 },
        Window::RangeMs { range_ms: [-1000, 0], fps: -8.0 },
        Window::RangeMs { range_ms: [-1000, 0], fps: f64::NAN },
        Window::RangeMs { range_ms: [-1000, 0], fps: f64::INFINITY },
        Window::RangeMs { range_ms: [0, -1000], fps: 8.0 },
        Window::PrerollMs { preroll_ms: 1000, fps: 0.0 },
    ];
    for window in invalid {
        let feed = source.feed(window);
        assert!(feed.validate().is_err(), "{window:?}");
        let selection = timeline.select(&feed, clock.now());
        assert!(selection.frames.is_empty(), "{window:?}");
        assert!(selection.samples.is_empty(), "{window:?}");
        assert_eq!(
            selection.missing,
            vec![Missing {
                position: Position::Window,
                reason: MissingReason::InvalidSpec,
            }],
            "{window:?}"
        );
    }
    let reversed = source.feed(Window::RangeMs { range_ms: [0, -1000], fps: 8.0 });
    assert_eq!(reversed.validate(), Err(SpecError::InvalidRange));
    let zero_fps = source.feed(Window::PrerollMs { preroll_ms: 1000, fps: 0.0 });
    assert_eq!(zero_fps.validate(), Err(SpecError::InvalidFps));
    let too_long = source.feed(Window::RangeMs { range_ms: [-100_000, 0], fps: 120.0 });
    assert_eq!(too_long.validate(), Err(SpecError::TooManyInstants));
    assert!(source.feed(Window::RangeMs { range_ms: [-1000, 0], fps: 8.0 }).validate().is_ok());
}

#[test]
fn instant_cap_keeps_the_newest_instants() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 2_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    source.uniform(&mut timeline, BASE, BASE + 1_000_000, 125_000);

    let feed = source.feed(Window::RangeMs {
        range_ms: [-100_000, 0],
        fps: 120.0,
    });
    let selection = timeline.select(&feed, clock.now());
    assert!(selection.truncated);
    assert_eq!(selection.samples.len() + selection.missing.len(), MAX_INSTANTS);
    // 100 s at 120 fps is 12001 instants; the oldest 7905 are cut. The first
    // kept one lies before the clock's zero.
    assert_eq!(
        selection.missing[0],
        Missing {
            position: Position::Instant {
                index: 7905,
                target_us: -23_127_635,
            },
            reason: MissingReason::OutOfRetention,
        }
    );
    assert_eq!(selection.samples.last().unwrap().position, instant(12000, BASE + 996_000));
    // Nine frames, each serving the one 120 fps instant within 4166 us of it.
    assert_eq!(ids(&selection), (1..=9).collect::<Vec<_>>());
    assert_fps(&selection, 8.0);

    // The same cap applies to the slots of a latest window.
    let huge = source.feed(Window::Latest {
        count: u32::MAX,
        max_age_ms: 300,
    });
    assert_eq!(huge.validate(), Err(SpecError::TooManyInstants));
    let selection = timeline.select(&huge, clock.now());
    assert!(selection.truncated);
    assert_eq!(ids(&selection), vec![7, 8, 9]);
    assert_eq!(selection.missing.len(), MAX_INSTANTS - 3);
    assert!(selection.missing.iter().all(|m| m.reason == MissingReason::TooOld));
}

#[test]
fn extreme_windows_do_not_overflow() {
    let (timeline, clock, source) = timeline_with(1, &[0, 500_000, 1_000_000]);
    let now = clock.now();

    let cases = [
        (Window::RangeMs { range_ms: [i64::MIN, i64::MAX], fps: 8.0 }, vec![], true),
        (Window::RangeMs { range_ms: [i64::MIN, 0], fps: 120.0 }, vec![1, 2, 3], true),
        // The newest instants of this window all lie in the far future.
        (Window::RangeMs { range_ms: [0, i64::MAX], fps: 120.0 }, vec![], true),
        (Window::RangeMs { range_ms: [-1000, 0], fps: 1e12 }, vec![3], true),
        (Window::RangeMs { range_ms: [-1_000_000_000, 0], fps: 1e-9 }, vec![], false),
        (Window::PrerollMs { preroll_ms: u64::MAX, fps: 8.0 }, vec![1, 2, 3], true),
        (Window::PrerollMs { preroll_ms: 1000, fps: 1e300 }, vec![3], true),
        (Window::AtMs { at_ms: i64::MAX }, vec![], false),
        (Window::AtMs { at_ms: i64::MIN }, vec![], false),
        (Window::Latest { count: u32::MAX, max_age_ms: u64::MAX }, vec![1, 2, 3], true),
    ];
    for (window, expected, truncated) in cases {
        let selection = timeline.select(&source.feed(window), now);
        assert_eq!(ids(&selection), expected, "{window:?}");
        assert_eq!(selection.truncated, truncated, "{window:?}");
        assert!(selection.samples.len() + selection.missing.len() <= MAX_INSTANTS, "{window:?}");
        assert_tags(&selection);
    }

    let future = timeline.select(&source.feed(Window::AtMs { at_ms: i64::MAX }), now);
    assert_eq!(future.missing[0].reason, MissingReason::NotYet);
    let past = timeline.select(&source.feed(Window::AtMs { at_ms: i64::MIN }), now);
    assert_eq!(past.missing[0].reason, MissingReason::OutOfRetention);
    let dense = timeline.select(
        &source.feed(Window::RangeMs { range_ms: [-1000, 0], fps: 1e12 }),
        now,
    );
    assert_eq!(dense.missing.len(), MAX_INSTANTS - 1);
    assert!(dense.missing.iter().all(|m| m.reason == MissingReason::Gap));
}

#[test]
fn feed_spec_json_matches_the_architecture_shape() {
    let cases = [
        (
            r#"{"id":"a","roi":{"x":0,"y":0,"w":640,"h":480},"scale":"css","window":{"latest":{"count":2,"max_age_ms":1000}},"formats":["raw","grid"],"quality":80,"detail":"high","max_frames":8,"max_bytes":1048576}"#,
            FeedSpec {
                id: "a".into(),
                roi: Some(roi(0, 0, 640, 480)),
                scale: Scale::Css,
                window: Window::Latest { count: 2, max_age_ms: 1000 },
                formats: vec![Format::Raw, Format::Grid],
                quality: 80,
                detail: Detail::High,
                max_frames: Some(8),
                max_bytes: Some(1_048_576),
            },
        ),
        (
            r#"{"id":"b","roi":null,"scale":"device","window":{"at_ms":-250},"formats":["flow"],"quality":90,"detail":"low"}"#,
            FeedSpec {
                id: "b".into(),
                roi: None,
                scale: Scale::Device,
                window: Window::AtMs { at_ms: -250 },
                formats: vec![Format::Flow],
                quality: 90,
                detail: Detail::Low,
                max_frames: None,
                max_bytes: None,
            },
        ),
        (
            r#"{"id":"c","roi":{"x":-1920,"y":0,"w":1920,"h":1080},"scale":"device","window":{"range_ms":[-1000,0],"fps":8.0},"formats":["raw"],"quality":60,"detail":"high"}"#,
            FeedSpec {
                id: "c".into(),
                roi: Some(roi(-1920, 0, 1920, 1080)),
                scale: Scale::Device,
                window: Window::RangeMs { range_ms: [-1000, 0], fps: 8.0 },
                formats: vec![Format::Raw],
                quality: 60,
                detail: Detail::High,
                max_frames: None,
                max_bytes: None,
            },
        ),
        (
            r#"{"id":"d","roi":null,"scale":"css","window":{"preroll_ms":500,"fps":4.0},"formats":["raw"],"quality":100,"detail":"low"}"#,
            FeedSpec {
                id: "d".into(),
                roi: None,
                scale: Scale::Css,
                window: Window::PrerollMs { preroll_ms: 500, fps: 4.0 },
                formats: vec![Format::Raw],
                quality: 100,
                detail: Detail::Low,
                max_frames: None,
                max_bytes: None,
            },
        ),
    ];
    for (json, expected) in cases {
        let parsed: FeedSpec = serde_json::from_str(json).expect(json);
        assert_eq!(parsed, expected);
        assert_eq!(serde_json::to_string(&parsed).expect("serialize"), json);
    }

    for bad in [
        r#"{"id":"a","roi":null,"scale":"css","window":{"at_ms":-250},"formats":[],"quality":80,"detail":"low","fps":8}"#,
        r#"{"id":"a","roi":null,"scale":"css","window":{"at_ms":-250,"range_ms":[-1,0]},"formats":[],"quality":80,"detail":"low"}"#,
        r#"{"id":"a","roi":null,"scale":"css","window":{"range_ms":[-1,0]},"formats":[],"quality":80,"detail":"low"}"#,
        r#"{"id":"a","roi":null,"scale":"css","window":{},"formats":[],"quality":80,"detail":"low"}"#,
        r#"{"id":"a","roi":{"x":0,"y":0,"w":0,"h":10},"scale":"css","window":{"at_ms":0},"formats":[],"quality":80,"detail":"low"}"#,
        r#"{"id":"a","roi":null,"scale":"css","window":{"at_ms":0},"formats":["nope"],"quality":80,"detail":"low"}"#,
    ] {
        assert!(serde_json::from_str::<FeedSpec>(bad).is_err(), "{bad}");
    }

    let names: Vec<&str> = Format::ALL.iter().map(|format| format.as_str()).collect();
    assert_eq!(
        names,
        vec!["raw", "flow", "rgb", "rank", "slit", "boxes", "glyph", "trail", "grid"]
    );
    assert_eq!("grid".parse::<Format>(), Ok(Format::Grid));
    assert!("none".parse::<Format>().is_err());
}

// ------------------------------------------------------------------ codec

#[cfg(feature = "browser-host")]
fn encoded_png(color: png::ColorType, samples: &[u8], animated: bool) -> StoredFrame {
    let mut pixels = Vec::new();
    let mut encoder = png::Encoder::new(&mut pixels, 2, 1);
    encoder.set_color(color);
    if animated {
        encoder.set_animated(1, 0).unwrap();
    }
    if color == png::ColorType::Indexed {
        encoder.set_palette(vec![10, 20, 30, 40, 50, 60]);
        encoder.set_trns(vec![255, 40]);
    }
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(samples).unwrap();
    writer.finish().unwrap();
    StoredFrame {
        id: 1, width: 2, height: 1, pixels, encoded: true, captured_us: BASE,
        sequence: 0, scene: 1, geometry: roi(0, 0, 2, 1),
    }
}

#[cfg(feature = "browser-host")]
#[test]
fn png_samples_normalize_to_rgba_without_losing_alpha_or_reinterpreting_raw_pixels() {
    use png::ColorType::*;

    for (color, samples, expected) in [
        (Rgb, &[10, 20, 30, 40, 50, 60][..], [10, 20, 30, 255, 40, 50, 60, 255]),
        (Rgba, &[10, 20, 30, 0, 40, 50, 60, 7], [10, 20, 30, 0, 40, 50, 60, 7]),
        (Grayscale, &[12, 34], [12, 12, 12, 255, 34, 34, 34, 255]),
        (GrayscaleAlpha, &[12, 0, 34, 56], [12, 12, 12, 0, 34, 34, 34, 56]),
        (Indexed, &[0, 1], [10, 20, 30, 255, 40, 50, 60, 40]),
    ] {
        let frame = encoded_png(color, samples, false);
        assert_eq!(codec::rgba8(&frame).unwrap().as_ref(), expected, "{color:?}");
        assert!(codec::decode_jpeg(&frame.pixels, 2, 1).is_err());
        let raw = StoredFrame { pixels: frame.pixels[..8].to_vec(), encoded: false, ..frame };
        assert!(matches!(codec::rgba8(&raw), Ok(std::borrow::Cow::Borrowed(p)) if p == raw.pixels));
    }
}

#[cfg(feature = "browser-host")]
#[test]
fn png_rejects_incorrect_dimensions_oversized_output_incomplete_data_and_animation() {
    let mut frame = encoded_png(png::ColorType::Grayscale, &[12, 34], false);
    frame.width = 3;
    assert_eq!(
        codec::rgba8(&frame),
        Err(CodecError::Dimensions { declared: (3, 1), decoded: (2, 1) })
    );
    for (width, height) in [(8193, 1), (1, 8193), (4096, 4097), (u32::MAX, u32::MAX)] {
        frame.width = width;
        frame.height = height;
        assert_eq!(codec::rgba8(&frame), Err(CodecError::InvalidPixels));
    }
    frame.width = 2;
    frame.height = 1;
    frame.pixels.truncate(frame.pixels.len() - 12); // Missing IEND after the image data.
    assert!(matches!(codec::rgba8(&frame), Err(CodecError::Decode(_))));
    let animated = encoded_png(png::ColorType::Grayscale, &[12, 34], true);
    assert!(matches!(codec::rgba8(&animated), Err(CodecError::Decode(_))));
}

#[cfg(feature = "browser-host")]
#[test]
fn encoded_frames_are_decoded_for_a_selection() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let (width, height) = (16u32, 16u32);
    let area = roi(0, 0, width, height);
    let original: Vec<u8> = (0..height)
        .flat_map(|y| (0..width).flat_map(move |x| [x as u8 * 16, y as u8 * 16, ((x + y) * 8) as u8, 255]))
        .collect();
    let jpeg = codec::encode_jpeg(&original, width, height, 95).expect("encode");
    // The decoder must reject an oversized declared output before entering the
    // JPEG scanline path. These inputs intentionally reuse a tiny valid JPEG so
    // the test cannot allocate the claimed image or depend on malformed bytes.
    for (declared_width, declared_height) in [
        (8193, 1),
        (1, 8193),
        (8192, 2049),
        (u32::MAX, u32::MAX),
    ] {
        assert_eq!(
            codec::decode_jpeg(&jpeg, declared_width, declared_height),
            Err(CodecError::InvalidPixels),
            "oversized JPEG declaration {declared_width}x{declared_height} must be rejected before decode"
        );
    }
    let encoded = StoredFrame {
        id: 1,
        width,
        height,
        pixels: jpeg,
        encoded: true,
        captured_us: BASE,
        sequence: 0,
        scene: 1,
        geometry: area,
    };
    let raw = StoredFrame {
        id: 2,
        pixels: original.clone(),
        encoded: false,
        captured_us: BASE + 100_000,
        sequence: 1,
        ..encoded.clone()
    };
    assert!(matches!(timeline.push(encoded.clone()), PushOutcome::Stored { .. }));
    assert!(matches!(timeline.push(raw), PushOutcome::Stored { .. }));

    let feed = FeedSpec::new("enc", Scale::Device, Window::AtMs { at_ms: 0 }).with_roi(area);
    let selection = timeline.select(&feed, clock.now());
    let frame = selection.frames[0];
    assert!(frame.encoded);
    let pixels = selection.pixels(frame).expect("decoded pixels");
    assert_eq!(pixels.len(), (width * height * 4) as usize);
    assert!(pixels.iter().skip(3).step_by(4).all(|alpha| *alpha == 255));
    let error: u64 = pixels
        .iter()
        .zip(&original)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum::<u64>()
        / original.len() as u64;
    assert!(error <= 8, "mean absolute error {error}");
    let view = codec::frame_view(frame, &pixels).expect("view");
    assert_eq!((view.width, view.height, view.captured_us, view.sequence), (16, 16, BASE, 0));
    assert!(matches!(timeline.pixels(1), Ok(std::borrow::Cow::Owned(_))));

    // A raw frame is borrowed, never copied.
    let raw = timeline.get(2).expect("raw frame");
    match timeline.pixels(2).expect("borrowed pixels") {
        std::borrow::Cow::Borrowed(borrowed) => assert!(std::ptr::eq(borrowed, raw.pixels.as_slice())),
        std::borrow::Cow::Owned(_) => panic!("raw pixels must be borrowed"),
    }
    assert!(matches!(timeline.pixels(99), Err(CodecError::UnknownFrame)));

    // Broken and mismatched encodings are reported, not decoded into something else.
    let broken = StoredFrame { id: 3, pixels: vec![0xFF; 64], ..encoded.clone() };
    assert!(matches!(codec::rgba8(&broken), Err(CodecError::Decode(_))));
    let mismatched = StoredFrame { id: 4, width: 8, height: 8, ..encoded.clone() };
    assert!(matches!(
        codec::rgba8(&mismatched),
        Err(CodecError::Dimensions { declared: (8, 8), decoded: (16, 16) })
    ));
    let wrong_len = StoredFrame { id: 5, pixels: vec![0; 100], encoded: false, ..encoded };
    assert_eq!(codec::rgba8(&wrong_len), Err(CodecError::InvalidPixels));
    assert_eq!(codec::encode_jpeg(&[0; 10], 4, 3, 90), Err(CodecError::InvalidPixels));
}

#[cfg(feature = "browser-host")]
#[test]
fn decode_shape_caps_are_inclusive_before_header_dimension_checks() {
    let (width, height) = (16u32, 16u32);
    let pixels = vec![128u8; (width * height * 4) as usize];
    let jpeg = codec::encode_jpeg(&pixels, width, height, 90).expect("encode");

    // docs/ENCODINGS.md bounds a frame edge to 8192 pixels and the RGBA8
    // output to 64 MiB. A declaration exactly on either cap passes the shape
    // guard and is refused only after the real header disagrees; this proves
    // the checks use inclusive bounds and do not allocate the declared size.
    for declared in [(8192, 2048), (2048, 8192), (8192, 1), (1, 8192)] {
        assert_eq!(
            codec::decode_jpeg(&jpeg, declared.0, declared.1),
            Err(CodecError::Dimensions {
                declared,
                decoded: (width, height),
            }),
            "JPEG declared {declared:?} is within the documented caps"
        );
    }
    for (declared_width, declared_height) in [
        (8193, 1),
        (1, 8193),
        (8192, 2049),
        (2049, 8192),
        (0, 1),
        (1, 0),
        (0, 0),
    ] {
        assert_eq!(
            codec::decode_jpeg(&jpeg, declared_width, declared_height),
            Err(CodecError::InvalidPixels),
            "JPEG declared {declared_width}x{declared_height} is outside the documented caps"
        );
    }

    // The PNG path uses the same caps before reading its header.
    let mut frame = encoded_png(
        png::ColorType::Rgba,
        &[10, 20, 30, 255, 40, 50, 60, 0],
        false,
    );
    for (declared_width, declared_height) in [(8192, 2048), (2048, 8192), (8192, 1), (1, 8192)] {
        frame.width = declared_width;
        frame.height = declared_height;
        assert_eq!(
            codec::rgba8(&frame),
            Err(CodecError::Dimensions {
                declared: (declared_width, declared_height),
                decoded: (2, 1),
            }),
            "PNG declared {declared_width}x{declared_height} is within the documented caps"
        );
    }
    for (declared_width, declared_height) in [
        (8193, 1),
        (1, 8193),
        (8192, 2049),
        (2049, 8192),
        (0, 1),
        (1, 0),
    ] {
        frame.width = declared_width;
        frame.height = declared_height;
        assert_eq!(
            codec::rgba8(&frame),
            Err(CodecError::InvalidPixels),
            "PNG declared {declared_width}x{declared_height} is outside the documented caps"
        );
    }
}

// ------------------------------------------------- prepared sampling (P1-F)

#[test]
fn select_prepared_serves_the_anchor_from_a_frame_captured_early() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    let deadline = BASE + 1_000_000;
    let feed = source.feed(Window::PrerollMs {
        preroll_ms: 1000,
        fps: 8.0,
    });
    // History up to 875 ms; the anchor has no frame yet. 8 fps is a step of
    // 125 ms, so half a period is 62.5 ms.
    source.uniform(&mut timeline, BASE, BASE + 875_000, 125_000);
    let before = timeline.select_prepared(&feed, deadline, clock.now());
    assert_eq!(
        before.missing.last().map(|missing| missing.reason),
        Some(MissingReason::NotYet),
        "without a frame in tolerance the anchor is NotYet: {:?}",
        before.missing
    );
    // The anchor's own frame arrives 50 ms early, inside the tolerance.
    let early = source.capture_at(&mut timeline, deadline - 50_000);
    let prepared = timeline.select_prepared(&feed, deadline, clock.now());
    assert!(prepared.missing.is_empty(), "{:?}", prepared.missing);
    assert_eq!(
        ids(&prepared).last(),
        Some(&early.id),
        "the anchor is served by the early frame"
    );
    let last = prepared.frames.last().expect("a frame");
    assert_eq!(last.captured_us, deadline - 50_000);
    assert!(last.captured_us <= deadline, "captured at or before the deadline");
    // The other entry points are unchanged: the same instant is still NotYet.
    let plain = timeline.select_for_deadline(deadline, &feed, clock.now());
    assert_eq!(
        plain.missing.last().map(|missing| missing.reason),
        Some(MissingReason::NotYet)
    );
}

#[test]
fn select_prepared_keeps_instants_after_the_anchor_and_late_frames_out() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    let deadline = BASE + 1_000_000;
    source.uniform(&mut timeline, BASE, BASE + 875_000, 125_000);
    source.capture_at(&mut timeline, deadline - 50_000);
    // An instant after the anchor is NotYet whatever frames exist.
    let after = source.feed(Window::AtMs { at_ms: 10 });
    let selection = timeline.select_prepared(&after, deadline, clock.now());
    assert_eq!(
        selection.missing,
        vec![missing_instant(0, deadline + 10_000, MissingReason::NotYet)]
    );
    // A frame captured after the anchor never enters, even when the clock
    // moved past the anchor before the call.
    let late = source.capture_at(&mut timeline, deadline + 10_000);
    let feed = source.feed(Window::PrerollMs {
        preroll_ms: 1000,
        fps: 8.0,
    });
    let prepared = timeline.select_prepared(&feed, deadline, clock.now());
    assert!(
        !ids(&prepared).contains(&late.id),
        "the late frame is not in the block: {:?}",
        ids(&prepared)
    );
    assert!(prepared.missing.is_empty(), "{:?}", prepared.missing);
}

#[test]
fn select_prepared_does_not_borrow_an_earlier_scene_for_a_future_instant() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    let deadline = BASE + 1_000_000;
    // History of the old scene; the current scene has one frame, 100 ms before
    // the anchor, which is outside the tolerance of 62.5 ms.
    source.uniform(&mut timeline, BASE, BASE + 875_000, 125_000);
    source.scene = 2;
    source.capture_at(&mut timeline, deadline - 100_000);
    let feed = source.feed(Window::PrerollMs {
        preroll_ms: 1000,
        fps: 8.0,
    });
    let prepared = timeline.select_prepared(&feed, deadline, clock.now());
    assert!(
        prepared.frames.iter().all(|frame| frame.scene == 2),
        "no frame of the earlier scene is borrowed: {:?}",
        ids(&prepared)
    );
    let anchor = prepared
        .missing
        .iter()
        .find(|missing| {
            matches!(missing.position, Position::Instant { target_us, .. } if target_us == deadline as i64)
        })
        .expect("the anchor is reported");
    assert_eq!(
        anchor.reason,
        MissingReason::NotYet,
        "a future instant without a frame in tolerance is NotYet"
    );
}

#[test]
fn select_prepared_reports_instants_outside_the_retention_window() {
    let clock = Arc::new(MockClock::new(BASE));
    // A retention window of 100 ms.
    let mut timeline = Timeline::new(1 << 20, 100_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    let deadline = BASE + 1_000_000;
    source.uniform(&mut timeline, BASE, BASE + 875_000, 125_000);
    let early = source.capture_at(&mut timeline, deadline - 50_000);
    let feed = source.feed(Window::PrerollMs {
        preroll_ms: 1000,
        fps: 8.0,
    });
    let prepared = timeline.select_prepared(&feed, deadline, clock.now());
    assert!(
        !prepared.missing.is_empty()
            && prepared
                .missing
                .iter()
                .all(|missing| missing.reason == MissingReason::OutOfRetention),
        "instants older than the retention window are OutOfRetention: {:?}",
        prepared.missing
    );
    assert_eq!(
        ids(&prepared).last(),
        Some(&early.id),
        "the anchor is still served by its early frame"
    );
}

#[test]
fn select_prepared_serves_range_and_at_instants_from_early_frames() {
    let clock = Arc::new(MockClock::new(BASE));
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Source::new(clock.clone(), AREA_A(), Scale::Device, 1.0, 1);
    let deadline = BASE + 1_000_000;
    source.uniform(&mut timeline, BASE, BASE + 875_000, 125_000);
    let early = source.capture_at(&mut timeline, deadline - 50_000);
    // A range window whose last instant is the anchor.
    let range = source.feed(Window::RangeMs {
        range_ms: [-250, 0],
        fps: 8.0,
    });
    let prepared = timeline.select_prepared(&range, deadline, clock.now());
    assert!(prepared.missing.is_empty(), "{:?}", prepared.missing);
    assert_eq!(ids(&prepared).last(), Some(&early.id));
    // An `at_ms` instant at the anchor is served by the nearest frame.
    let at = source.feed(Window::AtMs { at_ms: 0 });
    let prepared = timeline.select_prepared(&at, deadline, clock.now());
    assert!(prepared.missing.is_empty(), "{:?}", prepared.missing);
    assert_eq!(ids(&prepared), vec![early.id]);
}
