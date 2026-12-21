//! Integration tests for anchored sampling and the read-only request observer
//! (task T-MEDIA).
//!
//! A historical window (`at_ms`, `range_ms`, `preroll_ms`) describes the
//! picture as of the anchor the caller gives: a frame captured after the
//! anchor never enters it, however late the sampling is made. `latest` keeps
//! "newest available". Dynamic ROI, frame rate changes, scene changes and
//! late frames are checked frame by frame.
//!
//! The host's request assembly is an empty stub on main, so `Assembler` below
//! stands in for it: it checks the right to view, samples the timeline as of
//! the deadline, encodes on worker threads and hands every finished block to
//! the observer. The cross-Trigger tests use it to show that two Triggers
//! with the same feed id never see each other's region.
use std::{collections::HashMap, sync::mpsc};

use hyperreactor_kernel::{
    Handle, Kernel, Rights,
    media::{
        encode::{EncodeParams, EncodeRequest, Encoding, encode},
        frame::{EncodedImage, FrameView, StoredFrame},
        observer::{Block, Geometry, RequestObserver, Source},
        timeline::{
            Detail, FeedSpec, Format, Missing, MissingReason, Position, PushOutcome, Scale, Selection, Timeline,
            Window, WindowKind,
        },
    },
    roi::Roi,
};

const BASE: u64 = 10_000_000;

/// A monotonic instant `milliseconds` after the start of the test clock.
fn ms(milliseconds: u64) -> u64 {
    BASE + milliseconds * 1000
}

fn roi(x: i32, y: i32, w: u32, h: u32) -> Roi {
    Roi::new(x, y, w, h).expect("valid roi")
}

/// The region of the first Trigger: 64 x 48 physical pixels at the origin.
const WIDE: fn() -> Roi = || roi(0, 0, 64, 48);
/// The region of the second Trigger: 32 x 24 physical pixels inside `WIDE`.
const NARROW: fn() -> Roi = || roi(16, 12, 32, 24);

/// Pixels that carry the frame id and the capture time, so a test can prove
/// that an image handed to a request was encoded from the frame it names.
/// The tags avoid the alpha byte of their pixels: every encoding but `raw`
/// writes an opaque alpha channel.
fn tagged(id: u64, at_us: u64, len: usize) -> Vec<u8> {
    let mut pixels = vec![(id % 251) as u8; len];
    pixels[..3].copy_from_slice(&(id as u32).to_le_bytes()[..3]);
    pixels[4..7].copy_from_slice(&(at_us as u32).to_le_bytes()[..3]);
    for alpha in pixels.iter_mut().skip(3).step_by(4) {
        *alpha = 255;
    }
    pixels
}

fn tag(pixels: &[u8], at: usize) -> u64 {
    let mut bytes = [0u8; 4];
    bytes[..3].copy_from_slice(&pixels[at..at + 3]);
    u64::from(u32::from_le_bytes(bytes))
}

fn id_in_pixels(pixels: &[u8]) -> u64 {
    tag(pixels, 0)
}

fn at_in_pixels(pixels: &[u8]) -> u64 {
    tag(pixels, 4)
}

/// Capture source of one region: every frame carries the region, the scale
/// and the scene of the source, stamped with the instant the test gives.
struct Capture {
    geometry: Roi,
    scale: Scale,
    dpr: f64,
    scene: u64,
    next_id: u64,
}

impl Capture {
    fn new(geometry: Roi, scale: Scale, dpr: f64, first_id: u64) -> Self {
        Self {
            geometry,
            scale,
            dpr,
            scene: 1,
            next_id: first_id,
        }
    }

    fn pixels(&self) -> (u32, u32) {
        let (width, height) = self.geometry.dimensions();
        match self.scale {
            Scale::Device => (width, height),
            Scale::Css => (
                (f64::from(width) / self.dpr).round() as u32,
                (f64::from(height) / self.dpr).round() as u32,
            ),
        }
    }

    fn feed(&self, id: &str, window: Window) -> FeedSpec {
        FeedSpec::new(id, self.scale, window).with_roi(self.geometry)
    }

    /// Stores one frame captured at `at_us` and returns its id.
    fn capture(&mut self, timeline: &mut Timeline, at_us: u64) -> u64 {
        let (width, height) = self.pixels();
        let id = self.next_id;
        self.next_id += 1;
        let frame = StoredFrame {
            id,
            width,
            height,
            pixels: tagged(id, at_us, width as usize * height as usize * 4),
            encoded: false,
            captured_us: at_us,
            sequence: id,
            scene: self.scene,
            geometry: self.geometry,
        };
        let outcome = timeline.push(frame);
        assert!(matches!(outcome, PushOutcome::Stored { .. }), "frame {id} at {at_us}: {outcome:?}");
        id
    }

    /// Stores frames every `step_ms` from `from_ms` to `to_ms`, both included.
    fn every(&mut self, timeline: &mut Timeline, from_ms: u64, to_ms: u64, step_ms: u64) -> Vec<u64> {
        let mut ids = Vec::new();
        let mut at = from_ms;
        while at <= to_ms {
            ids.push(self.capture(timeline, ms(at)));
            at += step_ms;
        }
        ids
    }
}

fn frame_ids(selection: &Selection<'_>) -> Vec<u64> {
    selection.frames.iter().map(|frame| frame.id).collect()
}

fn frame_times(selection: &Selection<'_>) -> Vec<u64> {
    selection.actual_times.clone()
}

fn deltas(selection: &Selection<'_>) -> Vec<i64> {
    selection.samples.iter().map(|sample| sample.delta_us).collect()
}

fn missing_instant(index: usize, at_us: u64, reason: MissingReason) -> Missing {
    Missing {
        position: Position::Instant {
            index,
            target_us: at_us as i64,
        },
        reason,
    }
}

/// Frame timestamps in milliseconds after `BASE`.
fn times_ms(times: &[u64]) -> Vec<u64> {
    times.iter().map(|&at| (at - BASE) / 1000).collect()
}

/// Gaps between consecutive frame timestamps, in milliseconds.
fn gaps_ms(times: &[u64]) -> Vec<u64> {
    times.windows(2).map(|pair| (pair[1] - pair[0]) / 1000).collect()
}

fn assert_fps(selection: &Selection<'_>, expected: f64) {
    let actual = selection.actual_fps.expect("actual fps must be measurable");
    assert!((actual - expected).abs() < 1e-9, "actual fps {actual} != {expected}");
}

/// Every selected frame was captured at or before `bound_us` and carries its
/// own id and capture time in its pixels.
fn assert_within_bound(selection: &Selection<'_>, bound_us: u64) {
    for frame in &selection.frames {
        assert!(
            frame.captured_us <= bound_us,
            "frame {} at {} was captured after the bound {bound_us}",
            frame.id,
            frame.captured_us
        );
        assert_eq!(id_in_pixels(&frame.pixels), frame.id);
        assert_eq!(at_in_pixels(&frame.pixels), frame.captured_us);
    }
}

/// One request being prepared: what the selection said and the frames it chose.
struct Job {
    block: Block,
    feed: FeedSpec,
    frames: Vec<StoredFrame>,
}

/// What one finished request was handed, for pixel-level checks.
struct Delivered {
    trigger: Handle,
    images: Vec<(Encoding, EncodedImage)>,
}

/// Stands in for the host's request assembly.
struct Assembler {
    kernel: Kernel,
    timeline: Timeline,
    observer: RequestObserver,
    jobs: Vec<Job>,
}

impl Assembler {
    fn new() -> Self {
        Self {
            kernel: Kernel::new(4),
            timeline: Timeline::new(1 << 20, 5_000_000),
            observer: RequestObserver::new(),
            jobs: Vec::new(),
        }
    }

    /// Starts preparing one Trigger's request for `deadline_us`. Returns false
    /// when the Trigger may not view frames: nothing is sampled for it.
    fn prepare(&mut self, source: Source, feed: &FeedSpec, deadline_us: u64, now_us: u64) -> bool {
        if !self.kernel.permits(source.trigger, Rights::VIEW) {
            return false;
        }
        let selection = self.timeline.select_for_deadline(deadline_us, feed, now_us);
        let frames = selection.frames.iter().map(|frame| (*frame).clone()).collect();
        let block = Block::from_selection(source, feed, &selection, self.timeline.device_pixel_ratio());
        self.jobs.push(Job {
            block,
            feed: feed.clone(),
            frames,
        });
        true
    }

    /// Encodes the prepared requests on worker threads and releases them in
    /// `order`, a list of job indices, one after the other: the encodes
    /// complete in exactly that order. A finished request is handed to the
    /// observer only while its Trigger still has the right to view frames.
    fn complete(&mut self, order: &[usize], at_us: u64) -> Vec<Delivered> {
        let mut delivered = Vec::new();
        let (done_tx, done_rx) = mpsc::channel::<(Job, Vec<(Encoding, EncodedImage)>)>();
        let mut gates = Vec::new();
        std::thread::scope(|scope| {
            for job in std::mem::take(&mut self.jobs) {
                let (gate_tx, gate_rx) = mpsc::channel::<()>();
                let done_tx = done_tx.clone();
                scope.spawn(move || {
                    // A job that is never released is dropped, not encoded.
                    if gate_rx.recv().is_ok() {
                        let images = encode_all(&job);
                        let _ = done_tx.send((job, images));
                    }
                });
                gates.push(gate_tx);
            }
            drop(done_tx);
            for &index in order {
                gates[index].send(()).expect("a worker waits for its gate");
                let (mut job, images) = done_rx.recv().expect("a released job finishes");
                if !self.kernel.permits(job.block.source.trigger, Rights::VIEW) {
                    continue;
                }
                for (format, image) in &images {
                    job.block.add_image(&job.feed, *format, image);
                }
                let trigger = job.block.source.trigger;
                let version = job.block.source.version;
                self.observer.record(trigger, version, at_us, vec![job.block]);
                delivered.push(Delivered { trigger, images });
            }
        });
        delivered
    }
}

/// Encodes one image per format of the feed, in the order of `formats`.
fn encode_all(job: &Job) -> Vec<(Encoding, EncodedImage)> {
    let views: Vec<FrameView<'_>> = job
        .frames
        .iter()
        .filter_map(|frame| FrameView::new(frame.width, frame.height, &frame.pixels, frame.captured_us, frame.sequence))
        .collect();
    if views.is_empty() {
        return Vec::new();
    }
    job.feed
        .formats
        .iter()
        .map(|format| {
            let encoding = Encoding::parse(format.as_str()).expect("a timeline format has an encoding");
            let request = EncodeRequest {
                frames: &views,
                format: encoding,
                params: EncodeParams::default(),
                events: &[],
            };
            let image = encode(&request).unwrap_or_else(|cause| panic!("{format:?} failed: {cause}"));
            (encoding, image)
        })
        .collect()
}

/// Prepares and hands over exactly one request.
fn serve(assembler: &mut Assembler, source: Source, feed: &FeedSpec, deadline_us: u64, now_us: u64) -> Delivered {
    assert!(assembler.prepare(source, feed, deadline_us, now_us), "the Trigger may not view frames");
    let mut delivered = assembler.complete(&[0], now_us);
    assert_eq!(delivered.len(), 1);
    delivered.remove(0)
}

/// Ids of the frames every image of a delivered request was encoded from.
fn image_tags(delivered: &Delivered) -> Vec<u64> {
    delivered.images.iter().map(|(_, image)| id_in_pixels(&image.pixels)).collect()
}

// ------------------------------------------------------------- the anchor

#[test]
fn late_scheduled_history_stops_at_the_anchor() {
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Capture::new(WIDE(), Scale::Device, 1.0, 1);
    let ids = source.every(&mut timeline, 0, 150, 10);
    assert_eq!(ids.len(), 16);
    // The Trigger is due at 100 ms and scheduled at 150 ms: frames 12 to 16
    // (110 ms to 150 ms) were captured after the due time.
    let (deadline, now) = (ms(100), ms(150));
    assert!(Window::AtMs { at_ms: 0 }.is_historical());
    assert!(Window::RangeMs { range_ms: [-1, 0], fps: 1.0 }.is_historical());
    assert!(Window::PrerollMs { preroll_ms: 1, fps: 1.0 }.is_historical());
    assert!(!Window::Latest { count: 1, max_age_ms: 1 }.is_historical());

    // at_ms: the frame of the due instant itself.
    let at = source.feed("main", Window::AtMs { at_ms: 0 });
    let selection = timeline.select_for_deadline(deadline, &at, now);
    assert_eq!(selection.window, WindowKind::AtMs);
    assert_eq!(
        (selection.anchor_us, selection.bound_us, selection.now_us),
        (deadline, deadline, now)
    );
    assert_eq!(frame_ids(&selection), vec![11]);
    assert_eq!(frame_times(&selection), vec![ms(100)]);
    assert_eq!(deltas(&selection), vec![0]);
    assert!(selection.missing.is_empty());
    assert_within_bound(&selection, deadline);

    // A tie around an instant before the anchor goes to the earlier frame.
    let before = source.feed("main", Window::AtMs { at_ms: -5 });
    let selection = timeline.select_for_deadline(deadline, &before, now);
    assert_eq!(frame_ids(&selection), vec![10]);
    assert_eq!(deltas(&selection), vec![-5_000]);

    // An instant after the anchor is outside the request.
    let after = source.feed("main", Window::AtMs { at_ms: 5 });
    let selection = timeline.select_for_deadline(deadline, &after, now);
    assert!(selection.frames.is_empty());
    assert_eq!(selection.missing, vec![missing_instant(0, ms(105), MissingReason::NotYet)]);

    // preroll_ms and range_ms: instants 50 ms and 100 ms, one frame each.
    for window in [
        Window::PrerollMs { preroll_ms: 50, fps: 20.0 },
        Window::RangeMs { range_ms: [-50, 0], fps: 20.0 },
    ] {
        let feed = source.feed("main", window);
        let selection = timeline.select_for_deadline(deadline, &feed, now);
        assert_eq!(selection.bound_us, deadline, "{window:?}");
        assert_eq!(frame_ids(&selection), vec![6, 11], "{window:?}");
        assert_eq!(frame_times(&selection), vec![ms(50), ms(100)], "{window:?}");
        assert_eq!(selection.relative_times(), vec![-50_000, 0], "{window:?}");
        assert_eq!(deltas(&selection), vec![0, 0], "{window:?}");
        assert!(selection.missing.is_empty() && !selection.truncated, "{window:?}");
        assert_fps(&selection, 20.0);
        assert_within_bound(&selection, deadline);
        // `select_at` names the anchor instead of a deadline: the same answer.
        let same = timeline.select_at(&feed, deadline, now);
        assert_eq!(frame_ids(&same), frame_ids(&selection), "{window:?}");
        assert_eq!(same.missing, selection.missing, "{window:?}");
        assert_eq!(same.bound_us, selection.bound_us, "{window:?}");
    }

    // latest is not anchored: it takes the frame of 150 ms.
    let latest = source.feed(
        "main",
        Window::Latest {
            count: 1,
            max_age_ms: 1000,
        },
    );
    for selection in [
        timeline.select_at(&latest, deadline, now),
        timeline.select_for_deadline(deadline, &latest, now),
        timeline.select(&latest, now),
    ] {
        assert_eq!(selection.bound_us, now);
        assert_eq!(frame_ids(&selection), vec![16]);
        assert_eq!(frame_times(&selection), vec![ms(150)]);
        assert!(selection.missing.is_empty());
    }
}

#[test]
fn the_nearest_frame_rule_does_not_reach_past_the_anchor() {
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Capture::new(WIDE(), Scale::Device, 1.0, 1);
    // Nothing between 80 ms and 105 ms: the frame after the deadline is
    // nearer to it than any frame before it.
    for at in [0, 20, 40, 60, 80, 105, 125, 145] {
        source.capture(&mut timeline, ms(at));
    }
    let (deadline, now) = (ms(100), ms(150));

    let at = source.feed("main", Window::AtMs { at_ms: 0 });
    let selection = timeline.select_for_deadline(deadline, &at, now);
    assert_eq!(frame_ids(&selection), vec![5]);
    assert_eq!(frame_times(&selection), vec![ms(80)]);
    assert_eq!(deltas(&selection), vec![-20_000]);
    assert!(selection.missing.is_empty());

    for window in [
        Window::RangeMs { range_ms: [-100, 0], fps: 10.0 },
        Window::PrerollMs { preroll_ms: 100, fps: 10.0 },
    ] {
        let feed = source.feed("main", window);
        let selection = timeline.select_for_deadline(deadline, &feed, now);
        assert_eq!(frame_ids(&selection), vec![1, 5], "{window:?}");
        assert_eq!(frame_times(&selection), vec![ms(0), ms(80)], "{window:?}");
        assert_eq!(deltas(&selection), vec![0, -20_000], "{window:?}");
        assert!(selection.missing.is_empty(), "{window:?}");
        assert_within_bound(&selection, deadline);
    }

    // The half-period cell of an instant after the anchor is not served from
    // frames that were captured after the anchor.
    let ahead = source.feed("main", Window::RangeMs { range_ms: [-80, 20], fps: 10.0 });
    let selection = timeline.select_for_deadline(deadline, &ahead, now);
    assert_eq!(frame_ids(&selection), vec![2]);
    assert_eq!(deltas(&selection), vec![0]);
    assert_eq!(selection.missing, vec![missing_instant(1, ms(120), MissingReason::NotYet)]);
}

#[test]
fn a_request_made_before_its_anchor_is_bounded_by_now() {
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Capture::new(WIDE(), Scale::Device, 1.0, 1);
    source.every(&mut timeline, 0, 100, 10);
    let deadline = ms(100);
    let preroll = source.feed("main", Window::PrerollMs { preroll_ms: 50, fps: 20.0 });

    let early = timeline.select_for_deadline(deadline, &preroll, ms(60));
    assert_eq!((early.anchor_us, early.bound_us), (deadline, ms(60)));
    assert_eq!(frame_ids(&early), vec![6]);
    assert_eq!(early.missing, vec![missing_instant(1, ms(100), MissingReason::NotYet)]);

    let on_time = timeline.select_for_deadline(deadline, &preroll, ms(100));
    assert_eq!(on_time.bound_us, deadline);
    assert_eq!(frame_ids(&on_time), vec![6, 11]);
    assert!(on_time.missing.is_empty());

    // `select` anchors at now, which is the deadline here.
    let plain = timeline.select(&preroll, ms(100));
    assert_eq!(plain.anchor_us, plain.bound_us);
    assert_eq!(frame_ids(&plain), frame_ids(&on_time));
    assert_eq!(plain.missing, on_time.missing);
}

// ------------------------------------------- region, frame rate and scene

#[test]
fn a_roi_change_only_takes_frames_of_the_new_region() {
    let mut assembler = Assembler::new();
    let trigger = assembler.kernel.register(0, Rights::ALL).expect("trigger");
    let (left, right) = (roi(0, 0, 32, 24), roi(32, 0, 32, 24));
    let mut old = Capture::new(left, Scale::Device, 1.0, 1);
    let mut new = Capture::new(right, Scale::Device, 1.0, 101);
    old.every(&mut assembler.timeline, 0, 100, 20);
    new.every(&mut assembler.timeline, 120, 200, 20);

    let window = Window::RangeMs { range_ms: [-100, 0], fps: 20.0 };
    let source = |version| Source {
        trigger,
        version,
        feed_id: "main".to_owned(),
    };
    let before = old.feed("main", window);
    let first = serve(&mut assembler, source(1), &before, ms(100), ms(100));
    // The same feed id, now over another region.
    let after = new.feed("main", window);
    let second = serve(&mut assembler, source(2), &after, ms(200), ms(200));

    let blocks = assembler.observer.blocks();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].source, source(1));
    assert_eq!(blocks[0].geometry.map(|geometry| geometry.roi), Some(left));
    assert_eq!(blocks[0].time.frame_ids, vec![1, 3, 6]);
    assert_eq!(blocks[0].time.frame_us, vec![ms(0), ms(40), ms(100)]);
    assert_eq!(blocks[1].source, source(2));
    assert_eq!(blocks[1].geometry.map(|geometry| geometry.roi), Some(right));
    assert_eq!(blocks[1].time.frame_ids, vec![101, 102, 105]);
    assert_eq!(blocks[1].time.frame_us, vec![ms(120), ms(140), ms(200)]);
    assert!(blocks[1].missing.is_empty());
    assert_eq!(image_tags(&first), vec![6]);
    assert_eq!(image_tags(&second), vec![105]);

    let observer = &assembler.observer;
    assert_eq!(observer.by_roi(left).len(), 1);
    assert_eq!(observer.by_roi(right).len(), 1);
    assert_eq!(observer.by_source(&source(1)).len(), 1);
    assert_eq!(observer.by_source(&source(2)).len(), 1);
    assert_eq!(observer.by_feed("main").len(), 2);
    assert!(observer.mismatched().is_empty());
    assert_eq!(observer.with_frame_in(ms(0), ms(110)).len(), 1);
    assert_eq!(observer.with_frame_in(ms(120), ms(200)).len(), 1);
}

#[test]
fn frame_rate_changes_yield_the_expected_count_and_intervals() {
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Capture::new(WIDE(), Scale::Device, 1.0, 1);
    source.every(&mut timeline, 0, 200, 10);
    let now = ms(200);
    let window = |fps| Window::RangeMs { range_ms: [-200, 0], fps };

    // A 100 Hz source: every instant of these rates has a frame of its own.
    for (fps, expected) in [
        (5.0, vec![0, 200]),
        (10.0, vec![0, 100, 200]),
        (20.0, vec![0, 50, 100, 150, 200]),
        (25.0, vec![0, 40, 80, 120, 160, 200]),
        (50.0, vec![0, 20, 40, 60, 80, 100, 120, 140, 160, 180, 200]),
    ] {
        let selection = timeline.select(&source.feed("main", window(fps)), now);
        let times = frame_times(&selection);
        assert_eq!(times_ms(&times), expected, "{fps} fps");
        assert_eq!(selection.requested_fps, Some(fps), "{fps} fps");
        assert_fps(&selection, fps);
        assert!(selection.missing.is_empty() && !selection.truncated, "{fps} fps");
        assert!(deltas(&selection).iter().all(|delta| *delta == 0), "{fps} fps");
        let step = 1000 / fps as u64;
        assert!(gaps_ms(&times).iter().all(|gap| *gap == step), "{fps} fps");
    }

    // 30 fps on a 100 Hz source: seven instants, each takes its nearest frame.
    let selection = timeline.select(&source.feed("main", window(30.0)), now);
    let times = frame_times(&selection);
    assert_eq!(times_ms(&times), vec![0, 30, 70, 100, 130, 170, 200]);
    assert_eq!(gaps_ms(&times), vec![30, 40, 30, 30, 40, 30]);
    assert_eq!(deltas(&selection), vec![0, -3_333, 3_334, 1, -3_332, 3_335, 2]);
    assert_fps(&selection, 30.0);
    assert!(selection.missing.is_empty());

    // The same feed id under a new version: the count follows the new rate.
    let trigger = Kernel::new(1).register(0, Rights::ALL).expect("trigger");
    let mut observer = RequestObserver::new();
    for (version, fps, count) in [(1, 10.0, 3), (2, 20.0, 5)] {
        let feed = source.feed("main", window(fps));
        let selection = timeline.select(&feed, now);
        let source = Source {
            trigger,
            version,
            feed_id: "main".to_owned(),
        };
        observer.record(trigger, version, now, vec![Block::from_selection(source, &feed, &selection, None)]);
        assert_eq!(observer.blocks()[version as usize - 1].time.frame_ids.len(), count, "{fps} fps");
    }
    assert_eq!(observer.by_source(&Source { trigger, version: 1, feed_id: "main".to_owned() }).len(), 1);
    assert_eq!(observer.by_source(&Source { trigger, version: 2, feed_id: "main".to_owned() }).len(), 1);
    assert_eq!(observer.blocks()[0].time.frame_ids, vec![1, 11, 21]);
    assert_eq!(observer.blocks()[1].time.frame_ids, vec![1, 6, 11, 16, 21]);
}

#[test]
fn a_scene_change_keeps_the_old_scene_out() {
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    let mut source = Capture::new(WIDE(), Scale::Device, 1.0, 1);
    source.every(&mut timeline, 0, 100, 20);
    source.scene = 2;
    source.every(&mut timeline, 120, 200, 20);
    let now = ms(200);
    assert_eq!(timeline.scene(), Some(2));

    let range = source.feed("main", Window::RangeMs { range_ms: [-200, 0], fps: 10.0 });
    let selection = timeline.select(&range, now);
    assert_eq!(frame_ids(&selection), vec![7, 11]);
    assert_eq!(frame_times(&selection), vec![ms(120), ms(200)]);
    assert_eq!(deltas(&selection), vec![20_000, 0]);
    assert!(selection.frames.iter().all(|frame| frame.scene == 2));
    assert_eq!(selection.missing, vec![missing_instant(0, ms(0), MissingReason::SceneChanged)]);

    let latest = source.feed(
        "main",
        Window::Latest {
            count: 5,
            max_age_ms: 1000,
        },
    );
    let selection = timeline.select(&latest, now);
    assert_eq!(frame_ids(&selection), vec![7, 8, 9, 10, 11]);
    assert!(selection.frames.iter().all(|frame| frame.scene == 2));

    // A request for the picture as of 100 ms, sampled after the switch, does
    // not borrow a frame of the old scene.
    let at = source.feed("main", Window::AtMs { at_ms: 0 });
    let selection = timeline.select_for_deadline(ms(100), &at, now);
    assert!(selection.frames.is_empty());
    assert_eq!(selection.missing, vec![missing_instant(0, ms(100), MissingReason::SceneChanged)]);
}

#[test]
fn a_late_frame_takes_its_own_instant_and_leaves_finished_blocks_alone() {
    let mut assembler = Assembler::new();
    let trigger = assembler.kernel.register(0, Rights::ALL).expect("trigger");
    let mut source = Capture::new(WIDE(), Scale::Device, 1.0, 1);
    source.every(&mut assembler.timeline, 0, 80, 40);
    // Instants 0, 40, 80, 120 and 160 ms; nothing was captured after 80 ms.
    let feed = source.feed("main", Window::PrerollMs { preroll_ms: 160, fps: 25.0 });
    let source_of = |version| Source {
        trigger,
        version,
        feed_id: "main".to_owned(),
    };

    let first = serve(&mut assembler, source_of(1), &feed, ms(160), ms(160));
    assert_eq!(image_tags(&first), vec![3]);
    assert_eq!(assembler.observer.blocks()[0].time.frame_ids, vec![1, 2, 3]);
    assert_eq!(
        assembler.observer.blocks()[0].missing,
        vec![
            missing_instant(3, ms(120), MissingReason::Gap),
            missing_instant(4, ms(160), MissingReason::Gap),
        ]
    );

    // A frame captured at 120 ms arrives after the request was served.
    source.capture(&mut assembler.timeline, ms(120));
    // The recorded block is a copy: it still says what it said.
    assert_eq!(assembler.observer.blocks()[0].time.frame_ids, vec![1, 2, 3]);
    assert_eq!(assembler.observer.blocks()[0].missing.len(), 2);

    // Sampling the same window again: the late frame fills its own instant only.
    let selection = assembler.timeline.select_for_deadline(ms(160), &feed, ms(200));
    assert_eq!(frame_ids(&selection), vec![1, 2, 3, 4]);
    assert_eq!(deltas(&selection), vec![0, 0, 0, 0]);
    assert_eq!(selection.missing, vec![missing_instant(4, ms(160), MissingReason::Gap)]);

    // A late frame of an older scene is stored at its own time and changes nothing.
    source.scene = 0;
    source.capture(&mut assembler.timeline, ms(100));
    assert_eq!(assembler.timeline.scene(), Some(1));
    let selection = assembler.timeline.select_for_deadline(ms(160), &feed, ms(200));
    assert_eq!(frame_ids(&selection), vec![1, 2, 3, 4]);

    // A late frame captured after the anchor belongs to a later request.
    source.scene = 1;
    source.capture(&mut assembler.timeline, ms(170));
    let selection = assembler.timeline.select_for_deadline(ms(160), &feed, ms(200));
    assert_eq!(frame_ids(&selection), vec![1, 2, 3, 4]);
    assert_eq!(selection.missing, vec![missing_instant(4, ms(160), MissingReason::Gap)]);

    // A frame captured exactly at the anchor is part of the request.
    source.capture(&mut assembler.timeline, ms(160));
    let selection = assembler.timeline.select_for_deadline(ms(160), &feed, ms(200));
    assert_eq!(frame_ids(&selection), vec![1, 2, 3, 4, 7]);
    assert!(selection.missing.is_empty());

    // `latest` is not anchored: it takes the newest frame available.
    let latest = source.feed(
        "main",
        Window::Latest {
            count: 1,
            max_age_ms: 1000,
        },
    );
    let selection = assembler.timeline.select_at(&latest, ms(160), ms(200));
    assert_eq!(frame_ids(&selection), vec![6]);
    assert_eq!(frame_times(&selection), vec![ms(170)]);
}

// ------------------------------------------------------ cross-Trigger

#[test]
fn two_triggers_with_one_feed_id_stay_isolated() {
    let mut assembler = Assembler::new();
    let wide_trigger = assembler.kernel.register(0, Rights::ALL).expect("trigger A");
    let narrow_trigger = assembler.kernel.register(1, Rights::FIRE | Rights::VIEW).expect("trigger B");
    assembler.timeline.set_viewport(WIDE(), 2.0);
    // Both Triggers call their feed "main". A reads 64 x 48 device pixels of
    // the whole region; B reads 16 x 12 CSS pixels of a region inside it.
    let mut wide = Capture::new(WIDE(), Scale::Device, 2.0, 1);
    let mut narrow = Capture::new(NARROW(), Scale::Css, 2.0, 1001);
    wide.every(&mut assembler.timeline, 0, 400, 25);
    narrow.every(&mut assembler.timeline, 0, 400, 50);

    let source = |trigger, version| Source {
        trigger,
        version,
        feed_id: "main".to_owned(),
    };
    let formats = vec![Format::Raw, Format::Glyph];
    let narrow_feed = FeedSpec {
        formats: formats.clone(),
        ..narrow.feed(
            "main",
            Window::PrerollMs {
                preroll_ms: 200,
                fps: 5.0,
            },
        )
    };

    // Round 1. A is prepared first and B second; the encodes complete in
    // reverse, so B's request is handed over before A's.
    let wide_v1 = FeedSpec {
        formats: formats.clone(),
        ..wide.feed(
            "main",
            Window::PrerollMs {
                preroll_ms: 200,
                fps: 10.0,
            },
        )
    };
    assert!(assembler.prepare(source(wide_trigger, 1), &wide_v1, ms(200), ms(200)));
    assert!(assembler.prepare(source(narrow_trigger, 1), &narrow_feed, ms(200), ms(200)));
    let round1 = assembler.complete(&[1, 0], ms(200));
    assert_eq!(
        round1.iter().map(|delivered| delivered.trigger).collect::<Vec<_>>(),
        vec![narrow_trigger, wide_trigger]
    );

    let requests = assembler.observer.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!((requests[0].trigger, requests[0].version), (narrow_trigger, 1));
    assert_eq!((requests[1].trigger, requests[1].version), (wide_trigger, 1));

    let b1 = &requests[0].blocks[0];
    assert_eq!(b1.source, source(narrow_trigger, 1));
    assert_eq!(
        b1.geometry,
        Some(Geometry {
            roi: NARROW(),
            scale: Scale::Css,
            dpr: Some(2.0),
            pixels: (16, 12),
        })
    );
    assert_eq!(b1.time.frame_ids, vec![1001, 1005]);
    assert_eq!(b1.time.frame_us, vec![ms(0), ms(200)]);
    assert_eq!(
        (b1.time.window, b1.time.anchor_us, b1.time.bound_us, b1.time.now_us),
        (WindowKind::PrerollMs, ms(200), ms(200), ms(200))
    );
    assert_eq!(b1.scene, Some(1));
    assert!(b1.missing.is_empty() && !b1.truncated);
    assert_eq!(
        b1.images.iter().map(|image| image.format).collect::<Vec<_>>(),
        vec![Encoding::Raw, Encoding::Glyph]
    );
    assert!(b1.images.iter().all(|image| (image.width, image.height, image.bytes) == (16, 12, 768)));
    assert!(b1.images.iter().all(|image| (image.quality, image.detail) == (90, Detail::High)));
    assert_eq!(image_tags(&round1[0]), vec![1005, 1005]);
    assert!(round1[0].images.iter().all(|(_, image)| (image.width, image.height) == (16, 12)));

    let a1 = &requests[1].blocks[0];
    assert_eq!(a1.source, source(wide_trigger, 1));
    assert_eq!(
        a1.geometry,
        Some(Geometry {
            roi: WIDE(),
            scale: Scale::Device,
            dpr: Some(2.0),
            pixels: (64, 48),
        })
    );
    assert_eq!(a1.time.frame_ids, vec![1, 5, 9]);
    assert_eq!(a1.time.frame_us, vec![ms(0), ms(100), ms(200)]);
    assert!(a1.missing.is_empty() && !a1.truncated);
    assert!(a1.images.iter().all(|image| (image.width, image.height, image.bytes) == (64, 48, 12_288)));
    assert_eq!(image_tags(&round1[1]), vec![9, 9]);

    // Round 2. A's frame rate changes (version 2); B is prepared, then loses
    // the right to view while its encode is in flight.
    let wide_v2 = FeedSpec {
        formats,
        ..wide.feed(
            "main",
            Window::PrerollMs {
                preroll_ms: 200,
                fps: 5.0,
            },
        )
    };
    assert!(assembler.prepare(source(wide_trigger, 2), &wide_v2, ms(400), ms(400)));
    assert!(assembler.prepare(source(narrow_trigger, 1), &narrow_feed, ms(400), ms(400)));
    assert!(assembler.kernel.revoke(None, narrow_trigger, Rights::VIEW, |_, _, _| true));
    assert!(!assembler.kernel.permits(narrow_trigger, Rights::VIEW));
    assert!(assembler.kernel.permits(wide_trigger, Rights::VIEW));
    let round2 = assembler.complete(&[1, 0], ms(400));
    assert_eq!(
        round2.iter().map(|delivered| delivered.trigger).collect::<Vec<_>>(),
        vec![wide_trigger]
    );
    assert_eq!(assembler.observer.requests_of(narrow_trigger).len(), 1);
    let a2 = &assembler.observer.requests()[2].blocks[0];
    assert_eq!(a2.source, source(wide_trigger, 2));
    assert_eq!(a2.time.frame_ids, vec![9, 17]);
    assert_eq!(a2.time.frame_us, vec![ms(200), ms(400)]);
    assert_eq!(image_tags(&round2[0]), vec![17, 17]);

    // Round 3. The scene changes; the revoked Trigger is not served at all.
    wide.scene = 2;
    wide.every(&mut assembler.timeline, 425, 600, 25);
    assert!(!assembler.prepare(source(narrow_trigger, 1), &narrow_feed, ms(600), ms(600)));
    assert!(assembler.prepare(source(wide_trigger, 2), &wide_v2, ms(600), ms(600)));
    let round3 = assembler.complete(&[0], ms(600));
    assert_eq!(round3.len(), 1);
    let a3 = &assembler.observer.requests()[3].blocks[0];
    assert_eq!(a3.scene, Some(2));
    assert_eq!(a3.time.frame_ids, vec![18, 25]);
    assert_eq!(a3.time.frame_us, vec![ms(425), ms(600)]);
    assert!(a3.missing.is_empty());
    assert_eq!(image_tags(&round3[0]), vec![25, 25]);

    // Every block belongs to the Trigger that asked for it and covers only
    // that Trigger's region.
    let observer = &assembler.observer;
    assert_eq!(observer.len(), 4);
    assert!(observer.mismatched().is_empty());
    assert_eq!(observer.by_trigger(wide_trigger).len(), 3);
    assert_eq!(observer.by_trigger(narrow_trigger).len(), 1);
    assert_eq!(observer.by_feed("main").len(), 4);
    assert_eq!(observer.by_source(&source(narrow_trigger, 1)).len(), 1);
    assert_eq!(observer.by_source(&source(wide_trigger, 1)).len(), 1);
    assert_eq!(observer.by_source(&source(wide_trigger, 2)).len(), 2);
    assert_eq!(observer.anchored_at(ms(200)).len(), 2);
    assert_eq!(observer.anchored_at(ms(400)).len(), 1);
    assert_eq!(observer.anchored_at(ms(600)).len(), 1);
    assert_eq!(observer.with_frame_in(ms(0), ms(400)).len(), 3);
    assert_eq!(observer.with_frame_in(ms(201), ms(600)).len(), 2);
    assert_eq!(observer.by_roi(NARROW()).len(), 1);
    assert_eq!(observer.by_roi(WIDE()).len(), 3);
    assert!(observer.exposed_outside(narrow_trigger, NARROW()).is_empty());
    assert!(observer.exposed_outside(wide_trigger, WIDE()).is_empty());
    assert_eq!(observer.outside(NARROW()).len(), 3);
    assert_eq!(observer.within(WIDE()).len(), 4);
    for block in observer.blocks() {
        assert!(block.time.frame_us.iter().all(|&at| at <= block.time.bound_us));
        let wide_reader = block.source.trigger == wide_trigger;
        assert!(block.time.frame_ids.iter().all(|id| (*id < 1000) == wide_reader));
    }
}

#[test]
fn containment_does_not_expose_the_large_region_to_the_small_reader() {
    let mut assembler = Assembler::new();
    let large_reader = assembler.kernel.register(0, Rights::ALL).expect("large reader");
    let small_reader = assembler.kernel.register(1, Rights::FIRE | Rights::VIEW).expect("small reader");
    let peer = assembler.kernel.register(2, Rights::FIRE | Rights::VIEW).expect("peer of the large reader");
    assembler.timeline.set_viewport(WIDE(), 2.0);
    let mut wide = Capture::new(WIDE(), Scale::Device, 2.0, 1);
    let mut narrow = Capture::new(NARROW(), Scale::Css, 2.0, 101);
    wide.every(&mut assembler.timeline, 0, 100, 20);
    narrow.every(&mut assembler.timeline, 0, 100, 20);

    let window = Window::PrerollMs {
        preroll_ms: 100,
        fps: 20.0,
    };
    let source = |trigger| Source {
        trigger,
        version: 1,
        feed_id: "main".to_owned(),
    };
    let wide_feed = wide.feed("main", window);
    let narrow_feed = narrow.feed("main", window);
    // The small reader's region lies inside the large reader's region.
    assert!(assembler.prepare(source(large_reader), &wide_feed, ms(100), ms(100)));
    assert!(assembler.prepare(source(small_reader), &narrow_feed, ms(100), ms(100)));
    assert!(assembler.prepare(source(peer), &wide_feed, ms(100), ms(100)));
    let delivered = assembler.complete(&[0, 1, 2], ms(100));
    assert_eq!(delivered.len(), 3);

    let observer = &assembler.observer;
    let small = &observer.by_trigger(small_reader)[0];
    assert_eq!(
        small.geometry,
        Some(Geometry {
            roi: NARROW(),
            scale: Scale::Css,
            dpr: Some(2.0),
            pixels: (16, 12),
        })
    );
    assert_eq!(small.time.frame_ids, vec![101, 103, 106]);
    assert!(observer.exposed_outside(small_reader, NARROW()).is_empty());
    assert_eq!(observer.within(NARROW()).len(), 1);
    assert_eq!(observer.outside(NARROW()).len(), 2);
    assert_eq!(image_tags(&delivered[1]), vec![106]);
    assert!(delivered[1].images.iter().all(|(_, image)| (image.width, image.height) == (16, 12)));

    // Two readers of the same region share the stored frames.
    let large = &observer.by_trigger(large_reader)[0];
    let same = &observer.by_trigger(peer)[0];
    assert_eq!(large.time.frame_ids, vec![1, 3, 6]);
    assert_eq!(same.time.frame_ids, large.time.frame_ids);
    assert_eq!(image_tags(&delivered[0]), vec![6]);
    assert_eq!(image_tags(&delivered[2]), vec![6]);
    assert_eq!(assembler.timeline.stats().frames, 12);
    assert!(observer.mismatched().is_empty());
}

#[test]
fn a_container_keyed_by_feed_id_alone_is_caught_by_the_observer() {
    // Negative control for the observer, not a host behaviour: prepared
    // blocks kept under the feed id alone hand one Trigger the other
    // Trigger's region when the encodes complete in reverse.
    let mut timeline = Timeline::new(1 << 20, 5_000_000);
    timeline.set_viewport(WIDE(), 2.0);
    let mut wide = Capture::new(WIDE(), Scale::Device, 2.0, 1);
    let mut narrow = Capture::new(NARROW(), Scale::Css, 2.0, 101);
    wide.every(&mut timeline, 0, 100, 50);
    narrow.every(&mut timeline, 0, 100, 50);
    let mut kernel = Kernel::new(2);
    let wide_trigger = kernel.register(0, Rights::ALL).expect("trigger A");
    let narrow_trigger = kernel.register(1, Rights::FIRE | Rights::VIEW).expect("trigger B");
    let now = ms(100);
    let window = Window::PrerollMs {
        preroll_ms: 100,
        fps: 2.0,
    };
    let wide_feed = wide.feed("main", window);
    let narrow_feed = narrow.feed("main", window);
    let source = |trigger| Source {
        trigger,
        version: 1,
        feed_id: "main".to_owned(),
    };
    let dpr = timeline.device_pixel_ratio();
    let wide_selection = timeline.select_for_deadline(now, &wide_feed, now);
    let narrow_selection = timeline.select_for_deadline(now, &narrow_feed, now);

    // B's encode finishes first, A's replaces it under the same key.
    let mut prepared: HashMap<&str, Block> = HashMap::new();
    prepared.insert(
        "main",
        Block::from_selection(source(narrow_trigger), &narrow_feed, &narrow_selection, dpr),
    );
    prepared.insert("main", Block::from_selection(source(wide_trigger), &wide_feed, &wide_selection, dpr));

    // B's round reads its feed from the container.
    let mut observer = RequestObserver::new();
    observer.record(narrow_trigger, 1, now, vec![prepared["main"].clone()]);

    // The block in B's request names A as its source and covers A's region.
    let leaked = observer.mismatched();
    assert_eq!(leaked.len(), 1);
    assert_eq!(leaked[0].source, source(wide_trigger));
    assert_eq!(leaked[0].geometry.map(|geometry| geometry.roi), Some(WIDE()));
    assert_eq!(observer.requests_of(narrow_trigger)[0].blocks[0].source, source(wide_trigger));
    assert_eq!(observer.outside(NARROW()).len(), 1);
    assert_eq!(observer.within(NARROW()).len(), 0);
}

// ------------------------------------------------- missing and truncation

#[test]
fn missing_and_truncation_marks_reach_the_observer() {
    let mut assembler = Assembler::new();
    let trigger = assembler.kernel.register(0, Rights::ALL).expect("trigger");
    let mut source = Capture::new(WIDE(), Scale::Device, 1.0, 1);
    source.every(&mut assembler.timeline, 0, 80, 40);
    let source_of = |feed_id: &str| Source {
        trigger,
        version: 1,
        feed_id: feed_id.to_owned(),
    };
    // Instants 0, 40, 80 and 120 ms.
    let window = Window::PrerollMs {
        preroll_ms: 120,
        fps: 25.0,
    };

    // A gap in the window.
    let gappy = source.feed("gappy", window);
    serve(&mut assembler, source_of("gappy"), &gappy, ms(120), ms(120));
    // The budget cuts the oldest frame.
    let budgeted = source.feed("budgeted", window).with_budget(Some(2), None);
    serve(&mut assembler, source_of("budgeted"), &budgeted, ms(120), ms(120));
    // A region that was never captured.
    let empty = Capture::new(roi(64, 0, 32, 24), Scale::Device, 1.0, 1).feed("empty", window);
    serve(&mut assembler, source_of("empty"), &empty, ms(120), ms(120));

    let observer = &assembler.observer;
    assert_eq!(observer.len(), 3);

    let gappy = &observer.by_feed("gappy")[0];
    assert_eq!(gappy.time.frame_ids, vec![1, 2, 3]);
    assert_eq!(gappy.missing, vec![missing_instant(3, ms(120), MissingReason::Gap)]);
    assert!(!gappy.truncated);
    assert_eq!(gappy.frame_count(), 3);

    let budgeted = &observer.by_feed("budgeted")[0];
    assert_eq!(budgeted.time.frame_ids, vec![2, 3]);
    assert!(budgeted.truncated);
    assert_eq!(
        budgeted.missing,
        vec![
            missing_instant(0, ms(0), MissingReason::Budget),
            missing_instant(3, ms(120), MissingReason::Gap),
        ]
    );

    let empty = &observer.by_feed("empty")[0];
    assert_eq!(empty.geometry, None);
    assert!(empty.images.is_empty());
    assert!(empty.time.frame_ids.is_empty() && empty.time.frame_us.is_empty());
    assert_eq!(
        empty.missing,
        (0..4)
            .map(|index| missing_instant(index, ms(40 * index as u64), MissingReason::NoFrame))
            .collect::<Vec<_>>()
    );
    assert_eq!(observer.by_roi(WIDE()).len(), 2);
}
