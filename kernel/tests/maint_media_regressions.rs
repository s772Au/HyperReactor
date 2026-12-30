//! Regression tests for the media/frame audit (maint-media).
use hyperreactor_kernel::{
    media::{
        encode::{EncodeParams, EncodeRequest, Encoding, encode},
        frame::{FrameView, InteractionEvent, InteractionKind, StoredFrame},
        timeline::{DropReason, FeedSpec, PushOutcome, Scale, Timeline, Window},
    },
    roi::Roi,
};

const BASE: u64 = 1_000_000;
const BYTES: usize = 4 * 3 * 4;

fn area() -> Roi {
    Roi::new(0, 0, 4, 3).expect("valid roi")
}

fn frame(id: u64, captured_us: u64, sequence: u64, scene: u64) -> StoredFrame {
    StoredFrame {
        id,
        width: 4,
        height: 3,
        pixels: vec![(id % 251) as u8; BYTES],
        encoded: false,
        captured_us,
        sequence,
        scene,
        geometry: area(),
    }
}

#[test]
fn rejected_push_does_not_evict_frames_when_pinned_frames_fill_capacity() {
    // Capacity holds four tiny frames. Three pinned frames leave room for one
    // more frame only; a frame too large beside the pinned set must be refused
    // without evicting the unpinned frame that is still stored.
    let mut timeline = Timeline::new(4 * BYTES, 1_000_000);
    for id in 1..=4u64 {
        assert_eq!(
            timeline.push(frame(id, BASE + id * 1000, id, 1)),
            PushOutcome::Stored { evicted: vec![] }
        );
    }
    assert!(timeline.pin(1) && timeline.pin(2) && timeline.pin(3));
    let big = StoredFrame {
        width: 8,
        height: 3,
        pixels: vec![7; 8 * 3 * 4],
        geometry: Roi::new(0, 0, 8, 3).expect("valid roi"),
        ..frame(5, BASE + 5000, 5, 1)
    };
    assert_eq!(
        timeline.push(big),
        PushOutcome::Dropped(DropReason::AllPinned)
    );
    let stats = timeline.stats();
    assert_eq!(stats.frames, 4, "no frame may be lost to a refused push");
    assert_eq!(stats.evicted, 0);
    assert!(timeline.get(4).is_some(), "the unpinned frame must remain stored");
}

#[test]
fn equal_timestamp_older_sequence_frame_does_not_replace_the_current_scene() {
    let mut timeline = Timeline::new(1 << 20, 10_000_000);
    // Newest by the storage order (captured_us, sequence, id): scene 7.
    assert!(matches!(
        timeline.push(frame(2, BASE, 5, 7)),
        PushOutcome::Stored { .. }
    ));
    // Same timestamp but a smaller sequence is older in that order; it must
    // not take over the current scene even though it arrives later.
    assert!(matches!(
        timeline.push(frame(1, BASE, 4, 3)),
        PushOutcome::Stored { .. }
    ));
    assert_eq!(timeline.scene(), Some(7));
    let feed = FeedSpec::new("f", Scale::Device, Window::Latest { count: 1, max_age_ms: 1000 }).with_roi(area());
    let selection = timeline.select(&feed, BASE);
    assert_eq!(selection.scene, Some(7));
    assert_eq!(
        selection.frames.iter().map(|frame| frame.id).collect::<Vec<_>>(),
        vec![2]
    );
}

#[test]
fn glyph_voice_span_ending_before_the_window_start_clamps_without_underflow() {
    // Latest frame at 2_000_000 us with the default 1 s glyph window starts at
    // 1_000_000 us. A visible voice event whose until_us lies before the
    // window start must still draw its at-least-one-pixel span.
    let pixels = vec![10u8; 32 * 4 * 4];
    let latest = FrameView::new(32, 4, &pixels, 2_000_000, 1).expect("valid frame");
    let events = [InteractionEvent {
        kind: InteractionKind::Voice,
        at_us: 1_500_000,
        x: 0,
        y: 0,
        text: None,
        until_us: Some(400_000),
    }];
    let image = encode(&EncodeRequest {
        frames: &[latest],
        format: Encoding::Glyph,
        params: EncodeParams::default(),
        events: &events,
    })
    .expect("a voice span ending before the window must not abort encoding");
    let voice = image
        .annotations
        .iter()
        .find(|annotation| annotation.kind == "glyph_voice")
        .expect("voice annotation");
    let bbox = voice.bbox.expect("voice bbox");
    assert_eq!(bbox.dimensions(), (1, 3), "at least one pixel wide");
    assert_eq!(
        bbox.desktop(0, 0),
        Some((16, 0)),
        "x_start = floor((1_500_000 - 1_000_000) * 32 / 1_000_000)"
    );
}
#[test]
fn evicted_or_expired_newest_frame_does_not_let_a_late_old_scene_take_over() {
    // Capacity holds three 4x3 frames. A is pinned, B is the newest pushed
    // frame (scene 2), C arrives late with an older timestamp and is two frames
    // large, so B is evicted. scene() must remain 2 (newest ever pushed), not
    // flip back to the older scene even though C lands at the tail.
    let mut timeline = Timeline::new(3 * BYTES, 1_000_000);
    assert_eq!(timeline.push(frame(1, BASE + 1000, 1, 1)), PushOutcome::Stored { evicted: vec![] });
    assert!(timeline.pin(1));
    assert_eq!(timeline.push(frame(2, BASE + 2000, 2, 2)), PushOutcome::Stored { evicted: vec![] });
    assert_eq!(timeline.scene(), Some(2));
    let late = StoredFrame {
        width: 8,
        height: 3,
        pixels: vec![9; 2 * BYTES],
        geometry: Roi::new(0, 0, 8, 3).expect("valid roi"),
        ..frame(3, BASE + 1500, 3, 1)
    };
    assert_eq!(timeline.push(late), PushOutcome::Stored { evicted: vec![2] });
    assert_eq!(timeline.scene(), Some(2), "evicting the newest frame must not revive an old scene");
    let feed = FeedSpec::new("f", Scale::Device, Window::Latest { count: 2, max_age_ms: 1000 }).with_roi(area());
    let selection = timeline.select(&feed, BASE + 2000);
    assert_eq!(selection.scene, Some(2));
    assert!(selection.frames.iter().all(|frame| frame.scene == 2), "old-scene pinned frames stay ineligible while the latest pushed scene is 2");

    // Expire removes the remaining unpinned frame; a later old-scene frame still
    // must not set the scene back.
    let expired = timeline.expire(BASE + 10_000_000);
    assert!(expired.contains(&3));
    assert_eq!(timeline.scene(), Some(2));
    assert_eq!(timeline.push(frame(4, BASE + 1200, 4, 1)), PushOutcome::Stored { evicted: vec![] });
    assert_eq!(timeline.scene(), Some(2), "expiry must not let a late older frame take over");
}
