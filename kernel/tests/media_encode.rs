//! Integration tests for the nine video-to-image encodings (task T-V1).
//! Every expectation is derived from `docs/ENCODINGS.md`, not from running the code.
use hyperreactor_kernel::media::encode::{
    BoxStyle, BoxesLayout, BoxesParams, EncodeError, EncodeParams, EncodeRequest, Encoding, FONT_5X7,
    FlowParams, GlyphParams, GridParams, RankParams, RankWeights, RgbParams, SlitAxis, SlitParams,
    SlitPosition, TrailParams, encode, synthetic, text_width,
};
use hyperreactor_kernel::media::frame::{
    Annotation, EncodedImage, FrameView, InteractionEvent, InteractionKind,
};

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const PERIOD_US: u64 = 33_333;

fn run(scene: &synthetic::Scene, format: Encoding, params: EncodeParams) -> Result<EncodedImage, EncodeError> {
    let views = scene.views();
    encode(&scene.request(&views, format, params))
}

fn px(image: &EncodedImage, x: u32, y: u32) -> [u8; 4] {
    let i = (y as usize * image.width as usize + x as usize) * 4;
    image.pixels[i..i + 4].try_into().unwrap()
}

fn frame_px(frame: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = (y as usize * width as usize + x as usize) * 4;
    frame[i..i + 4].try_into().unwrap()
}

fn gray(rgb: [u8; 4]) -> u8 {
    ((77 * u32::from(rgb[0]) + 150 * u32::from(rgb[1]) + 29 * u32::from(rgb[2])) >> 8) as u8
}

fn rect(note: &Annotation) -> (i32, i32, u32, u32) {
    let roi = note.bbox.expect("annotation has a bbox");
    let (x, y) = roi.desktop(0, 0).unwrap();
    let (w, h) = roi.dimensions();
    (x, y, w, h)
}

fn of_kind<'a>(image: &'a EncodedImage, kind: &str) -> Vec<&'a Annotation> {
    image.annotations.iter().filter(|a| a.kind == kind).collect()
}

/// Signed integer that follows `key` in a label, for example `dx=+10`.
fn number(label: &str, key: &str) -> i64 {
    let start = label.find(key).unwrap_or_else(|| panic!("{key} missing in {label:?}")) + key.len();
    let rest = &label[start..];
    let end = rest.find(' ').unwrap_or(rest.len());
    rest[..end]
        .parse()
        .unwrap_or_else(|_| panic!("no integer after {key} in {label:?}"))
}

fn motion() -> synthetic::Scene {
    synthetic::horizontal_motion(WIDTH, HEIGHT, 8, 10, PERIOD_US)
}

fn solid(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let mut frame = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..width * height {
        frame.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    frame
}

fn paint(frame: &mut [u8], width: u32, x0: u32, y0: u32, x1: u32, y1: u32, rgb: [u8; 3]) {
    for y in y0..y1 {
        for x in x0..x1 {
            let i = (y as usize * width as usize + x as usize) * 4;
            frame[i..i + 3].copy_from_slice(&rgb);
        }
    }
}

fn scene_of(width: u32, height: u32, frames: Vec<Vec<u8>>, period_us: u64) -> synthetic::Scene {
    synthetic::Scene {
        width,
        height,
        times_us: (0..frames.len() as u64).map(|k| k * period_us).collect(),
        frames,
        events: Vec::new(),
    }
}

fn event(
    kind: InteractionKind,
    at_ms: u64,
    x: i32,
    y: i32,
    text: Option<&str>,
    until_ms: Option<u64>,
) -> InteractionEvent {
    InteractionEvent {
        kind,
        at_us: at_ms * 1000,
        x,
        y,
        text: text.map(str::to_owned),
        until_us: until_ms.map(|ms| ms * 1000),
    }
}

fn invalid(name: &'static str, result: Result<EncodedImage, EncodeError>) {
    assert!(
        matches!(result, Err(EncodeError::InvalidParam { name: found, .. }) if found == name),
        "expected invalid {name}, got {result:?}"
    );
}

/// The error of a call that must fail; keeps failure output short.
fn error(result: Result<EncodedImage, EncodeError>) -> EncodeError {
    match result {
        Ok(image) => panic!("expected an error, got a {}x{} image", image.width, image.height),
        Err(error) => error,
    }
}

// ---------------------------------------------------------------------------
// raw
// ---------------------------------------------------------------------------

#[test]
fn raw_copies_the_latest_frame_verbatim() {
    let scene = motion();
    let image = run(&scene, Encoding::Raw, EncodeParams::default()).unwrap();
    assert_eq!((image.width, image.height), (WIDTH, HEIGHT));
    assert_eq!(image.pixels, scene.frames[7]);
    assert_eq!(image.annotations.len(), 1);
    let base = &image.annotations[0];
    assert_eq!(base.kind, "base");
    assert!(base.clickable);
    assert_eq!(rect(base), (0, 0, WIDTH, HEIGHT));
    assert!(base.label.contains("seq=7"));
    assert!(base.label.contains("+0.233s"));
}

#[test]
fn raw_keeps_alpha_and_ignores_earlier_frames() {
    let mut scene = synthetic::still(WIDTH, HEIGHT, 2, PERIOD_US);
    for pixel in scene.frames[1].chunks_exact_mut(4) {
        pixel[3] = 7;
    }
    let image = run(&scene, Encoding::Raw, EncodeParams::default()).unwrap();
    assert_eq!(image.pixels, scene.frames[1]);
    assert!(image.pixels.chunks_exact(4).all(|p| p[3] == 7));
    assert!(image.annotations[0].label.contains("seq=1"));
}

#[test]
fn raw_rejects_empty_and_malformed_frames() {
    let empty: Vec<FrameView<'_>> = Vec::new();
    let request = EncodeRequest {
        frames: &empty,
        format: Encoding::Raw,
        params: EncodeParams::default(),
        events: &[],
    };
    assert_eq!(encode(&request), Err(EncodeError::NoFrames));

    let short = [0u8; 8 * 8 * 4 - 1];
    let bad = [FrameView {
        width: 8,
        height: 8,
        pixels: &short,
        captured_us: 0,
        sequence: 0,
    }];
    let request = EncodeRequest {
        frames: &bad,
        format: Encoding::Raw,
        params: EncodeParams::default(),
        events: &[],
    };
    assert!(matches!(encode(&request), Err(EncodeError::InvalidFrame { index: 0, .. })));

    let zero = [FrameView {
        width: 0,
        height: 8,
        pixels: &[],
        captured_us: 0,
        sequence: 0,
    }];
    let request = EncodeRequest {
        frames: &zero,
        format: Encoding::Raw,
        params: EncodeParams::default(),
        events: &[],
    };
    assert!(matches!(encode(&request), Err(EncodeError::InvalidFrame { index: 0, .. })));
}

// ---------------------------------------------------------------------------
// flow
// ---------------------------------------------------------------------------

#[test]
fn flow_and_scroll_guard_reject_near_ties_in_either_search_order() {
    // One lattice point. Its old window is black. Only the two windows at
    // ±search are black in the new frame, apart from one sampled gray pixel
    // in each. Every other offset costs at least one white pixel.
    for (format, radius, search, margin, kind) in [
        (Encoding::Trail, 8, 18, 78u8, "scroll_guard"),
        (Encoding::Flow, 4, 10, 24u8, "flow_arrow"),
    ] {
        let size = 2 * (radius + search) + 1;
        let center = radius + search;
        for best_first in [true, false] {
            for (best, gap) in [(0, 0), (0, 1), (0, margin), (0, margin + 1), (7, margin), (7, margin + 1)] {
                let before = solid(size, size, [0; 3]);
                let mut latest = solid(size, size, [255; 3]);
                for y in [radius, size - radius - 1] {
                    paint(&mut latest, size, center - radius, y - radius,
                        center + radius + 1, y + radius + 1, [0; 3]);
                    let cost = if (y > center) == best_first { best + gap } else { best };
                    paint(&mut latest, size, center, y, center + 1, y + 1, [cost; 3]);
                }
                let scene = scene_of(size, size, vec![before.clone(), before, latest], PERIOD_US);
                let mut params = EncodeParams::default();
                params.flow.search_radius_px = search;
                params.trail.scroll_search_px = search;
                let image = run(&scene, format, params).unwrap();
                let markers = of_kind(&image, kind);
                assert_eq!(markers.len(), usize::from(gap > margin),
                    "{kind}, best_first={best_first}, best={best}, gap={gap}");
                if gap > margin && format == Encoding::Flow {
                    let dy = i64::from(search) * if best_first { -1 } else { 1 };
                    assert_eq!(number(&markers[0].label, "dy="), dy);
                }
            }
        }
    }
}

#[test]
fn flow_arrows_point_along_constant_horizontal_motion() {
    let scene = motion();
    let image = run(&scene, Encoding::Flow, EncodeParams::default()).unwrap();
    assert_eq!((image.width, image.height), (WIDTH, HEIGHT));
    let arrows = of_kind(&image, "flow_arrow");
    // The 96 px object covers x 140..236 in frame 6 and x 150..246 in frame 7, so the
    // 24 px lattice (first point 4 + 15 = 19) matches exactly at x = 139, 163, 187, 211,
    // 235 and y = 139, 163, 187, 211. The static bars match nothing.
    let expected: Vec<(i32, i32)> = (0..4)
        .flat_map(|row| (0..5).map(move |column| (139 + 24 * column, 139 + 24 * row)))
        .collect();
    let mut origins = Vec::new();
    for arrow in &arrows {
        assert!(!arrow.clickable);
        assert_eq!(number(&arrow.label, "dx="), 10);
        assert_eq!(number(&arrow.label, "dy="), 0);
        assert!(arrow.label.contains("v=300.0px/s"), "{}", arrow.label);
        let (x, y, w, h) = rect(arrow);
        assert_eq!((w, h), (15, 5));
        let (sx, sy) = (x + 2, y + 2);
        origins.push((sx, sy));
        assert_eq!(px(&image, sx as u32, sy as u32), [0, 255, 255, 255]);
        assert_eq!(px(&image, (sx + 5) as u32, sy as u32), [255, 80, 0, 255]);
        assert_eq!(px(&image, (sx + 10) as u32, sy as u32), [255, 80, 0, 255]);
        let beyond = frame_px(&scene.frames[7], WIDTH, (sx + 11) as u32, sy as u32);
        assert_eq!(px(&image, (sx + 11) as u32, sy as u32), beyond);
    }
    assert_eq!(origins, expected);
    let base = &image.annotations[0];
    assert_eq!(base.kind, "base");
    assert!(base.clickable);
}

#[test]
fn flow_arrow_scale_budget_and_lattice() {
    let scene = motion();
    let scaled = EncodeParams {
        flow: FlowParams {
            arrow_scale: 2.0,
            ..FlowParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Flow, scaled).unwrap();
    let arrows = of_kind(&image, "flow_arrow");
    assert_eq!(arrows.len(), 20);
    for arrow in &arrows {
        let (x, y, w, h) = rect(arrow);
        assert_eq!((w, h), (25, 5));
        assert_eq!(number(&arrow.label, "dx="), 10);
        assert_eq!(px(&image, (x + 2 + 15) as u32, (y + 2) as u32), [255, 80, 0, 255]);
    }
    assert!(arrows[0].label.contains("(139,139)->(159,139)"));
    // The label reports the measured displacement and its speed, not the drawn length.
    assert!(arrows[0].label.contains("dx=+10 dy=+0 v=300.0px/s scale=2.00"));

    // A scale below one shortens the drawn arrow; the label still reports the real speed.
    let short = EncodeParams {
        flow: FlowParams {
            arrow_scale: 0.2,
            ..FlowParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Flow, short).unwrap();
    let arrows = of_kind(&image, "flow_arrow");
    assert_eq!(arrows.len(), 20);
    for arrow in &arrows {
        let (x, y, w, h) = rect(arrow);
        assert_eq!((w, h), (7, 5));
        assert_eq!(number(&arrow.label, "dx="), 10);
        assert!(arrow.label.contains("v=300.0px/s scale=0.20"), "{}", arrow.label);
        // A 2 px arrow is entirely covered by its origin dot.
        assert_eq!(px(&image, (x + 4) as u32, (y + 2) as u32), [0, 255, 255, 255]);
    }
    assert!(arrows[0].label.contains("(139,139)->(141,139)"));

    let budget = EncodeParams {
        flow: FlowParams {
            max_arrows: 3,
            ..FlowParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Flow, budget).unwrap();
    let arrows = of_kind(&image, "flow_arrow");
    let origins: Vec<(i32, i32)> = arrows.iter().map(|a| (rect(a).0 + 2, rect(a).1 + 2)).collect();
    // All arrows are 10 px long, so the first three in scan order survive.
    assert_eq!(origins, vec![(139, 139), (163, 139), (187, 139)]);

    let coarse = EncodeParams {
        flow: FlowParams {
            grid_step_px: 48,
            ..FlowParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Flow, coarse).unwrap();
    let origins: Vec<(i32, i32)> = of_kind(&image, "flow_arrow")
        .iter()
        .map(|a| (rect(a).0 + 2, rect(a).1 + 2))
        .collect();
    assert_eq!(origins, vec![(163, 163), (211, 163), (163, 211), (211, 211)]);

    let still = EncodeParams {
        flow: FlowParams {
            min_motion_px: 16,
            ..FlowParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Flow, still).unwrap();
    assert_eq!(of_kind(&image, "flow_arrow").len(), 0);
    assert_eq!(image.pixels, scene.frames[7]);
}

#[test]
fn flow_rejects_short_input_and_bad_params() {
    let one = synthetic::still(WIDTH, HEIGHT, 1, PERIOD_US);
    assert_eq!(
        error(run(&one, Encoding::Flow, EncodeParams::default())),
        EncodeError::TooFewFrames {
            format: Encoding::Flow,
            needed: 2,
            got: 1
        }
    );
    let scene = motion();
    let cases = [
        (
            FlowParams {
                grid_step_px: 0,
                ..FlowParams::default()
            },
            "flow.grid_step_px",
        ),
        (
            FlowParams {
                match_radius_px: 0,
                ..FlowParams::default()
            },
            "flow.match_radius_px",
        ),
        (
            FlowParams {
                search_radius_px: 65,
                ..FlowParams::default()
            },
            "flow.search_radius_px",
        ),
        (
            FlowParams {
                arrow_scale: f32::NAN,
                ..FlowParams::default()
            },
            "flow.arrow_scale",
        ),
        (
            FlowParams {
                max_arrows: 4097,
                ..FlowParams::default()
            },
            "flow.max_arrows",
        ),
        (
            FlowParams {
                min_motion_px: 65,
                ..FlowParams::default()
            },
            "flow.min_motion_px",
        ),
    ];
    for (flow, name) in cases {
        invalid(name, run(&scene, Encoding::Flow, EncodeParams { flow, ..EncodeParams::default() }));
    }
}

// ---------------------------------------------------------------------------
// rgb
// ---------------------------------------------------------------------------

#[test]
fn rgb_packs_first_middle_last_gray_into_channels() {
    let scene = motion();
    let image = run(&scene, Encoding::Rgb, EncodeParams::default()).unwrap();
    assert_eq!((image.width, image.height), (WIDTH, HEIGHT));
    // Eight frames: first, middle (8 / 2 = 4) and last.
    for (x, y) in [(10, 10), (300, 180), (139, 139), (163, 163), (600, 350), (250, 150), (0, 0)] {
        let got = px(&image, x, y);
        assert_eq!(got[0], gray(frame_px(&scene.frames[0], WIDTH, x, y)), "R at {x},{y}");
        assert_eq!(got[1], gray(frame_px(&scene.frames[4], WIDTH, x, y)), "G at {x},{y}");
        assert_eq!(got[2], gray(frame_px(&scene.frames[7], WIDTH, x, y)), "B at {x},{y}");
        assert_eq!(got[3], 255);
    }
    // The flat background never changes: R = G = B.
    for y in [5, 100, 320] {
        for x in (0..WIDTH).step_by(7) {
            let p = px(&image, x, y);
            assert_eq!((p[0], p[1]), (p[1], p[2]), "static pixel {x},{y}");
        }
    }
    // The object covers x 80..176 in frame 0, 120..216 in frame 4 and 150..246 in frame 7.
    let only_first = px(&image, 90, 150);
    assert_ne!(only_first[0], only_first[1]);
    assert_eq!(only_first[1], only_first[2]);
    let only_last = px(&image, 240, 150);
    assert_eq!(only_last[0], only_last[1]);
    assert_ne!(only_last[1], only_last[2]);
    let base = &image.annotations[0];
    assert!(base.clickable);
    assert!(base.label.contains("R=seq 0 (+0.000s)"));
    assert!(base.label.contains("G=seq 4 (+0.133s)"));
    assert!(base.label.contains("B=seq 7 (+0.233s)"));
}

#[test]
fn rgb_middle_pick_and_gray_weights() {
    let scene = synthetic::horizontal_motion(WIDTH, HEIGHT, 4, 40, PERIOD_US);
    let image = run(&scene, Encoding::Rgb, EncodeParams::default()).unwrap();
    // Four frames: the middle pick is 4 / 2 = 2.
    let p = px(&image, 300, 180);
    assert_eq!(p[1], gray(frame_px(&scene.frames[2], WIDTH, 300, 180)));
    assert!(image.annotations[0].label.contains("G=seq 2"));

    // Coloured frames make the gray weights observable.
    let mut frames = Vec::new();
    for k in 0..3u8 {
        let mut frame = vec![0u8; 4 * 4 * 4];
        for (i, pixel) in frame.chunks_exact_mut(4).enumerate() {
            let i = i as u8;
            pixel.copy_from_slice(&[10 * k + 7 * i, 200 - 3 * k, 50 + 9 * k + i, 255]);
        }
        frames.push(frame);
    }
    let scene = scene_of(4, 4, frames, 1000);
    let params = EncodeParams {
        rgb: RgbParams {
            gray_weights: [54, 183, 19],
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Rgb, params).unwrap();
    for y in 0..4 {
        for x in 0..4 {
            let (first, middle, last) = (
                frame_px(&scene.frames[0], 4, x, y),
                frame_px(&scene.frames[1], 4, x, y),
                frame_px(&scene.frames[2], 4, x, y),
            );
            let weight = |c: [u8; 4]| ((54 * u32::from(c[0]) + 183 * u32::from(c[1]) + 19 * u32::from(c[2])) >> 8) as u8;
            assert_eq!(px(&image, x, y), [weight(first), weight(middle), weight(last), 255]);
        }
    }
}

#[test]
fn rgb_requires_three_frames_and_sane_weights() {
    let two = synthetic::still(WIDTH, HEIGHT, 2, PERIOD_US);
    assert_eq!(
        error(run(&two, Encoding::Rgb, EncodeParams::default())),
        EncodeError::TooFewFrames {
            format: Encoding::Rgb,
            needed: 3,
            got: 2
        }
    );
    let params = EncodeParams {
        rgb: RgbParams {
            gray_weights: [77, 150, 30],
        },
        ..EncodeParams::default()
    };
    invalid("rgb.gray_weights", run(&motion(), Encoding::Rgb, params));
}

// ---------------------------------------------------------------------------
// rank
// ---------------------------------------------------------------------------

/// Documented rank formula: `floor(128 + D * 2 / sum|alpha| + 0.5)` clamped to 0..=255.
fn rank_value(scene: &synthetic::Scene, first: usize, alphas: &[f64], x: u32, y: u32, channel: usize) -> u8 {
    let norm: f64 = alphas.iter().map(|a| a.abs()).sum();
    let mut sum = 0.0f64;
    for (k, alpha) in alphas.iter().enumerate() {
        sum += alpha * f64::from(frame_px(&scene.frames[first + k], scene.width, x, y)[channel]);
    }
    (128.0 + sum * 2.0 / norm + 0.5).floor().clamp(0.0, 255.0) as u8
}

#[test]
fn rank_linear_weights_bright_leading_edge_dark_trailing_edge() {
    let scene = motion();
    let image = run(&scene, Encoding::Rank, EncodeParams::default()).unwrap();
    assert_eq!((image.width, image.height), (WIDTH, HEIGHT));
    // T = 8: alpha = -7, -5, -3, -1, 1, 3, 5, 7 and sum|alpha| = 32.
    let alphas = [-7.0, -5.0, -3.0, -1.0, 1.0, 3.0, 5.0, 7.0];
    for y in (0..HEIGHT).step_by(5) {
        for x in (0..WIDTH).step_by(5) {
            let got = px(&image, x, y);
            for (channel, &value) in got.iter().take(3).enumerate() {
                assert_eq!(
                    value,
                    rank_value(&scene, 0, &alphas, x, y, channel),
                    "{x},{y} ch {channel}"
                );
            }
            assert_eq!(got[3], 255);
        }
    }
    // Static background and static bars cancel to mid-gray.
    assert_eq!(px(&image, 10, 10), [128, 128, 128, 255]);
    assert_eq!(px(&image, 300, 75), [128, 128, 128, 255]);
    // x = 240 is object only in the last frame (leading edge): bright.
    let leading = px(&image, 240, 150)[0];
    assert!(leading > 148, "leading edge {leading}");
    // x = 85 is object only in the first frame (trailing edge): dark.
    let trailing = px(&image, 85, 150)[0];
    assert!(trailing < 108, "trailing edge {trailing}");
    // Exact hand check: frames 0..6 are background (R = 24) with weights summing to -7,
    // so D = 7 * 107 - 7 * 24 = 581 and 128 + 581 * 2 / 32 = 164.3125.
    let v = frame_px(&scene.frames[7], WIDTH, 240, 150)[0];
    assert_eq!(v, 107);
    assert_eq!(px(&image, 240, 150)[0], (128.0 + (7.0 * f64::from(v) - 7.0 * 24.0) / 16.0 + 0.5).floor() as u8);
    assert_eq!(px(&image, 240, 150)[0], 164);
    let base = &image.annotations[0];
    assert!(!base.clickable);
    assert!(base.label.contains("8 frames"));
}

#[test]
fn rank_window_and_custom_weights() {
    let scene = motion();
    let window = EncodeParams {
        rank: RankParams {
            frames: 3,
            ..RankParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Rank, window).unwrap();
    // Only frames 5, 6 and 7 take part: alpha = -1, 0, 1.
    for (x, y) in [(10, 10), (135, 150), (145, 150), (200, 150), (235, 150), (240, 150), (300, 75)] {
        assert_eq!(px(&image, x, y)[0], rank_value(&scene, 5, &[-1.0, 0.0, 1.0], x, y, 0), "{x},{y}");
    }
    assert_eq!(px(&image, 10, 10), [128, 128, 128, 255]);
    assert!(px(&image, 145, 150)[0] < 128);
    assert!(px(&image, 240, 150)[0] > 128);
    assert!(image.annotations[0].label.contains("3 frames (seq 5..7)"));

    let custom = EncodeParams {
        rank: RankParams {
            frames: 3,
            weights: RankWeights::Custom(vec![-2.0, 0.5, 1.5]),
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Rank, custom).unwrap();
    for (x, y) in [(10, 10), (145, 150), (200, 150), (240, 150)] {
        assert_eq!(px(&image, x, y)[0], rank_value(&scene, 5, &[-2.0, 0.5, 1.5], x, y, 0), "{x},{y}");
    }
    assert_eq!(px(&image, 10, 10), [128, 128, 128, 255]);

    // Identical frames cancel for any weights.
    let still = synthetic::still(WIDTH, HEIGHT, 4, PERIOD_US);
    let image = run(&still, Encoding::Rank, EncodeParams::default()).unwrap();
    assert!(image.pixels.chunks_exact(4).all(|p| p == [128, 128, 128, 255]));
}

#[test]
fn rank_rejects_bad_windows_and_weights() {
    let scene = motion();
    let too_long = EncodeParams {
        rank: RankParams {
            frames: 9,
            ..RankParams::default()
        },
        ..EncodeParams::default()
    };
    assert_eq!(
        error(run(&scene, Encoding::Rank, too_long)),
        EncodeError::TooFewFrames {
            format: Encoding::Rank,
            needed: 9,
            got: 8
        }
    );
    let single = EncodeParams {
        rank: RankParams {
            frames: 1,
            ..RankParams::default()
        },
        ..EncodeParams::default()
    };
    invalid("rank.frames", run(&scene, Encoding::Rank, single));
    let one = synthetic::still(WIDTH, HEIGHT, 1, PERIOD_US);
    assert_eq!(
        error(run(&one, Encoding::Rank, EncodeParams::default())),
        EncodeError::TooFewFrames {
            format: Encoding::Rank,
            needed: 2,
            got: 1
        }
    );
    let bad = [
        vec![-1.0, 1.0],           // wrong length
        vec![-1.0, 2.0, 0.0],      // not non-decreasing
        vec![1.0, 0.0, -1.0],      // decreasing
        vec![0.0, 0.0, 0.0],       // never crosses zero
        vec![-1.0, f32::NAN, 1.0], // not finite
        vec![-1.0, 1.0, 1.0],      // sum is 1
    ];
    for weights in bad {
        let params = EncodeParams {
            rank: RankParams {
                frames: 3,
                weights: RankWeights::Custom(weights.clone()),
            },
            ..EncodeParams::default()
        };
        invalid("rank.weights", run(&scene, Encoding::Rank, params));
    }
    // A window of exactly two frames is fine.
    let two = synthetic::still(WIDTH, HEIGHT, 2, PERIOD_US);
    let image = run(&two, Encoding::Rank, EncodeParams::default()).unwrap();
    assert_eq!(px(&image, 10, 10), [128, 128, 128, 255]);
}

// ---------------------------------------------------------------------------
// slit
// ---------------------------------------------------------------------------

#[test]
fn slit_band_is_a_time_ordered_column_slice() {
    // 64 frames at 16 Hz, content moving down 12 px per frame.
    let scene = synthetic::vertical_scroll(WIDTH, HEIGHT, 64, 12, 62_500);
    let image = run(&scene, Encoding::Slit, EncodeParams::default()).unwrap();
    assert_eq!((image.width, image.height), (WIDTH + 64, HEIGHT));
    let row = WIDTH as usize * 4;
    assert_eq!(&image.pixels[..row], &scene.frames[63][..row]);
    // Everything changes, so the line is the frame centre: x = 639 / 2 = 319.
    for column in 0..64u32 {
        for y in [0u32, 50, 179, 300, 359] {
            assert_eq!(
                px(&image, WIDTH + column, y),
                frame_px(&scene.frames[column as usize], WIDTH, 319, y),
                "column {column} row {y}"
            );
        }
    }
    // Slope: one column later the content sits 12 px lower.
    for column in 0..63u32 {
        for y in 0..HEIGHT - 12 {
            assert_eq!(
                px(&image, WIDTH + column + 1, y + 12),
                px(&image, WIDTH + column, y),
                "column {column} row {y}"
            );
        }
    }
    let base = &image.annotations[0];
    assert!(base.clickable);
    assert_eq!(rect(base), (0, 0, WIDTH, HEIGHT));
    let band = &image.annotations[1];
    assert_eq!(band.kind, "slit_band");
    assert!(!band.clickable);
    assert_eq!(rect(band), (WIDTH as i32, 0, 64, HEIGHT));
    assert!(band.label.contains("line at 319"));
    assert!(band.label.contains("0 missing"));
}

#[test]
fn slit_direction_position_rate_and_width() {
    let scene = synthetic::vertical_scroll(WIDTH, HEIGHT, 64, 12, 62_500);

    // X-T: the band goes below and holds the horizontal line y = 359 / 2 = 179.
    let xt = EncodeParams {
        slit: SlitParams {
            axis: SlitAxis::XT,
            ..SlitParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Slit, xt).unwrap();
    assert_eq!((image.width, image.height), (WIDTH, HEIGHT + 64));
    for r in 0..64u32 {
        for x in [0u32, 100, 319, 639] {
            assert_eq!(px(&image, x, HEIGHT + r), frame_px(&scene.frames[r as usize], WIDTH, x, 179));
        }
    }
    assert_eq!(rect(&image.annotations[1]), (0, HEIGHT as i32, WIDTH, 64));
    assert!(image.annotations[1].label.contains("line at 179"));

    // Fixed line position, clamped to the frame.
    let fixed = EncodeParams {
        slit: SlitParams {
            position: SlitPosition::Fixed(100),
            ..SlitParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Slit, fixed).unwrap();
    for column in 0..64u32 {
        assert_eq!(
            px(&image, WIDTH + column, 200),
            frame_px(&scene.frames[column as usize], WIDTH, 100, 200)
        );
    }
    assert!(image.annotations[1].label.contains("line at 100"));
    let beyond = EncodeParams {
        slit: SlitParams {
            position: SlitPosition::Fixed(5000),
            ..SlitParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Slit, beyond).unwrap();
    assert!(image.annotations[1].label.contains("line at 639"));

    // 32 Hz slots on 16 Hz frames: frame k lands in slot 2k, odd slots stay empty.
    let fast = EncodeParams {
        slit: SlitParams {
            sample_rate_hz: 32,
            ..SlitParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Slit, fast).unwrap();
    for k in 0..32u32 {
        assert_eq!(
            px(&image, WIDTH + 2 * k, 179),
            frame_px(&scene.frames[k as usize], WIDTH, 319, 179)
        );
        assert_eq!(px(&image, WIDTH + 2 * k + 1, 179), [255, 0, 255, 255]);
    }
    assert!(image.annotations[1].label.contains("32 missing"));

    // A narrower band keeps the first slots only.
    let narrow = EncodeParams {
        slit: SlitParams {
            band_px: 16,
            ..SlitParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Slit, narrow).unwrap();
    assert_eq!((image.width, image.height), (WIDTH + 16, HEIGHT));
    assert_eq!(px(&image, WIDTH + 15, 179), frame_px(&scene.frames[15], WIDTH, 319, 179));

    // A jump between two static states is a vertical fault at the jump column.
    let mut frames = vec![solid(WIDTH, HEIGHT, [30, 30, 30]); 8];
    for frame in frames.iter_mut().skip(4) {
        paint(frame, WIDTH, 200, 100, 440, 260, [200, 200, 200]);
    }
    let scene = scene_of(WIDTH, HEIGHT, frames, 62_500);
    let image = run(&scene, Encoding::Slit, EncodeParams::default()).unwrap();
    // Only x 200..440 changes, so the line is x = (200 + 439) / 2 = 319.
    for column in 0..4u32 {
        for y in [0u32, 150, 359] {
            assert_eq!(px(&image, WIDTH + column, y), [30, 30, 30, 255]);
        }
    }
    for column in 4..8u32 {
        assert_eq!(px(&image, WIDTH + column, 150), [200, 200, 200, 255]);
        assert_eq!(px(&image, WIDTH + column, 10), [30, 30, 30, 255]);
    }
}

#[test]
fn slit_static_band_is_flat_and_bad_params_are_rejected() {
    let scene = synthetic::still(WIDTH, HEIGHT, 8, 62_500);
    let image = run(&scene, Encoding::Slit, EncodeParams::default()).unwrap();
    // Nothing changes: the line is the frame centre and every filled column is identical.
    for column in 0..8u32 {
        for y in (0..HEIGHT).step_by(13) {
            assert_eq!(px(&image, WIDTH + column, y), frame_px(&scene.frames[7], WIDTH, 319, y));
        }
    }
    assert_eq!(px(&image, WIDTH + 8, 10), [255, 0, 255, 255]);
    assert_eq!(px(&image, WIDTH + 63, 359), [255, 0, 255, 255]);
    assert!(image.annotations[1].label.contains("56 missing"));

    for (slit, name) in [
        (
            SlitParams {
                band_px: 0,
                ..SlitParams::default()
            },
            "slit.band_px",
        ),
        (
            SlitParams {
                band_px: 513,
                ..SlitParams::default()
            },
            "slit.band_px",
        ),
        (
            SlitParams {
                sample_rate_hz: 0,
                ..SlitParams::default()
            },
            "slit.sample_rate_hz",
        ),
    ] {
        invalid(name, run(&scene, Encoding::Slit, EncodeParams { slit, ..EncodeParams::default() }));
    }
    let one = synthetic::still(WIDTH, HEIGHT, 1, PERIOD_US);
    assert!(matches!(
        run(&one, Encoding::Slit, EncodeParams::default()),
        Err(EncodeError::TooFewFrames { needed: 2, got: 1, .. })
    ));
}

// ---------------------------------------------------------------------------
// boxes
// ---------------------------------------------------------------------------

#[test]
fn boxes_overlay_numbers_changes_in_time_order() {
    // The button turns blue between frames 3 and 4, the tooltip appears between 5 and 6.
    let scene = synthetic::pointer(WIDTH, HEIGHT);
    let latest = &scene.frames[9];
    let image = run(&scene, Encoding::Boxes, EncodeParams::default()).unwrap();
    assert_eq!((image.width, image.height), (WIDTH, HEIGHT));
    let boxes = of_kind(&image, "change_box");
    assert_eq!(boxes.len(), 2);
    assert_eq!(rect(boxes[0]), (192, 96, 192, 96));
    assert_eq!(rect(boxes[1]), (384, 256, 64, 64));
    assert!(boxes[0].label.contains("change [1] at +0.400s"));
    assert!(boxes[1].label.contains("change [2] at +0.600s"));
    assert!(boxes.iter().all(|b| !b.clickable));
    let labels = of_kind(&image, "change_label");
    assert_eq!(rect(labels[0]), (192, 85, 21, 11));
    assert_eq!(rect(labels[1]), (384, 245, 21, 11));
    assert!(labels.iter().all(|l| !l.clickable));

    // [1] dashed orange: 4 px on, 4 px off, 2 px thick.
    assert_eq!(px(&image, 192, 96), [255, 80, 0, 255]);
    assert_eq!(px(&image, 192, 97), [255, 80, 0, 255]);
    assert_eq!(px(&image, 196, 96), frame_px(latest, WIDTH, 196, 96));
    assert_eq!(px(&image, 200, 96), [255, 80, 0, 255]);
    assert_eq!(px(&image, 192, 98), [255, 80, 0, 255]);
    assert_eq!(px(&image, 192, 100), frame_px(latest, WIDTH, 192, 100));
    assert_eq!(px(&image, 192, 104), [255, 80, 0, 255]);
    // [2] solid yellow, 2 px thick.
    assert_eq!(px(&image, 384, 256), [255, 230, 0, 255]);
    assert_eq!(px(&image, 385, 257), [255, 230, 0, 255]);
    assert_eq!(px(&image, 386, 258), frame_px(latest, WIDTH, 386, 258));
    // The picture inside the boxes is untouched.
    assert_eq!(px(&image, 280, 150), frame_px(latest, WIDTH, 280, 150));
    assert_eq!(px(&image, 400, 280), frame_px(latest, WIDTH, 400, 280));
    // Label plate: black with a white "[".
    assert_eq!(px(&image, 192, 85), [0, 0, 0, 255]);
    assert_eq!(px(&image, 196, 87), [255, 255, 255, 255]);
    let base = &image.annotations[0];
    assert!(base.clickable);
    assert_eq!(rect(base), (0, 0, WIDTH, HEIGHT));
}

#[test]
fn boxes_ribbon_layout_splitting_and_label_avoidance() {
    let scene = synthetic::pointer(WIDTH, HEIGHT);
    let ribbon = EncodeParams {
        boxes: BoxesParams {
            layout: BoxesLayout::Ribbon,
            ..BoxesParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Boxes, ribbon).unwrap();
    // One row of 96 px cells with 4 px gaps: 4 + 96 + 4 = 104 px below the frame.
    assert_eq!((image.width, image.height), (WIDTH, 464));
    let main = WIDTH as usize * HEIGHT as usize * 4;
    assert_eq!(&image.pixels[..main], &scene.frames[9][..main]);
    let thumbs = of_kind(&image, "change_thumb");
    assert_eq!(rect(thumbs[0]), (4, 364, 96, 96));
    assert_eq!(rect(thumbs[1]), (104, 364, 96, 96));
    assert!(thumbs.iter().all(|t| !t.clickable));
    let regions = of_kind(&image, "change_region");
    assert_eq!(rect(regions[0]), (192, 96, 192, 96));
    assert_eq!(rect(regions[1]), (384, 256, 64, 64));
    assert!(regions.iter().all(|r| r.clickable));
    // Thumbnail 1: 192 px square around (288, 144) from frame 4, halved.
    assert_eq!(px(&image, 4 + 44, 364 + 51), frame_px(&scene.frames[4], WIDTH, 280, 150));
    assert_eq!(px(&image, 4 + 44, 364 + 51), [40, 110, 230, 255]);
    // Thumbnail 2: 64 px square around (416, 288) from frame 6, scaled to 96 px.
    assert_eq!(px(&image, 104 + 48, 364 + 48), frame_px(&scene.frames[6], WIDTH, 416, 288));
    // The label plate covers the top-left corner, so the border is checked further down.
    assert_eq!(px(&image, 4, 364), [0, 0, 0, 255]);
    assert_eq!(px(&image, 4, 380), [255, 80, 0, 255]);
    assert_eq!(px(&image, 104, 380), [255, 230, 0, 255]);
    assert_eq!(px(&image, 204, 460), [0, 0, 0, 255]);

    // Two far-apart squares change in the same frame pair.
    let mut frames = vec![solid(200, 120, [60, 60, 60]); 2];
    paint(&mut frames[1], 200, 10, 10, 30, 30, [200, 200, 200]);
    paint(&mut frames[1], 200, 160, 80, 180, 100, [200, 200, 200]);
    let scene = scene_of(200, 120, frames, 100_000);
    let image = run(&scene, Encoding::Boxes, EncodeParams::default()).unwrap();
    let boxes = of_kind(&image, "change_box");
    assert_eq!(boxes.len(), 2);
    assert_eq!(rect(boxes[0]), (0, 0, 32, 32));
    // The square covers rows 80..100, which touches tile rows 2 (64..96) and 3 (96..128).
    assert_eq!(rect(boxes[1]), (160, 64, 32, 56));
    let joined = EncodeParams {
        boxes: BoxesParams {
            split_regions: false,
            ..BoxesParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Boxes, joined).unwrap();
    let boxes = of_kind(&image, "change_box");
    assert_eq!(boxes.len(), 1);
    assert_eq!(rect(boxes[0]), (0, 0, 192, 120));

    // A square that changes twice: the second box is inset and its label moves away.
    let mut frames = vec![solid(200, 120, [60, 60, 60]); 3];
    paint(&mut frames[0], 200, 40, 40, 80, 80, [20, 20, 20]);
    paint(&mut frames[1], 200, 40, 40, 80, 80, [240, 240, 240]);
    paint(&mut frames[2], 200, 40, 40, 80, 80, [20, 20, 20]);
    let scene = scene_of(200, 120, frames, 100_000);
    let image = run(&scene, Encoding::Boxes, EncodeParams::default()).unwrap();
    let boxes = of_kind(&image, "change_box");
    assert_eq!(rect(boxes[0]), (32, 32, 64, 64));
    assert_eq!(rect(boxes[1]), (34, 34, 60, 60));
    let labels = of_kind(&image, "change_label");
    assert_eq!(rect(labels[0]), (32, 21, 21, 11));
    assert_eq!(rect(labels[1]), (34, 94, 21, 11));
    assert_eq!(px(&image, 32, 32), [255, 80, 0, 255]);
    assert_eq!(px(&image, 36, 32), frame_px(&scene.frames[2], 200, 36, 32));
    assert_eq!(px(&image, 34, 34), [255, 230, 0, 255]);
    assert_eq!(px(&image, 40, 40), [20, 20, 20, 255]);
}

#[test]
fn boxes_window_styles_budget_and_errors() {
    let scene = synthetic::pointer(WIDTH, HEIGHT);
    // Last frame at 900 ms: a 350 ms window keeps the change at 600 ms only.
    let recent = EncodeParams {
        boxes: BoxesParams {
            window_ms: 350,
            ..BoxesParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Boxes, recent).unwrap();
    let boxes = of_kind(&image, "change_box");
    assert_eq!(boxes.len(), 1);
    assert_eq!(rect(boxes[0]), (384, 256, 64, 64));
    // Renumbered to [1], so it wears the first style again.
    assert_eq!(px(&image, 384, 256), [255, 80, 0, 255]);

    let none = EncodeParams {
        boxes: BoxesParams {
            window_ms: 1,
            ..BoxesParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Boxes, none).unwrap();
    assert_eq!(image.annotations.len(), 1);
    assert_eq!(image.pixels, scene.frames[9]);

    let cyan = EncodeParams {
        boxes: BoxesParams {
            styles: vec![BoxStyle::CYAN],
            ..BoxesParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Boxes, cyan).unwrap();
    assert_eq!(px(&image, 192, 96), [0, 255, 255, 255]);
    assert_eq!(px(&image, 384, 256), [0, 255, 255, 255]);

    let budget = EncodeParams {
        boxes: BoxesParams {
            max_boxes: 1,
            ..BoxesParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Boxes, budget).unwrap();
    let boxes = of_kind(&image, "change_box");
    assert_eq!(boxes.len(), 1);
    assert_eq!(rect(boxes[0]), (384, 256, 64, 64));
    assert!(boxes[0].label.contains("change [1]"));

    for (boxes, name) in [
        (
            BoxesParams {
                window_ms: 0,
                ..BoxesParams::default()
            },
            "boxes.window_ms",
        ),
        (
            BoxesParams {
                styles: Vec::new(),
                ..BoxesParams::default()
            },
            "boxes.styles",
        ),
        (
            BoxesParams {
                max_boxes: 0,
                ..BoxesParams::default()
            },
            "boxes.max_boxes",
        ),
        (
            BoxesParams {
                tile_px: 7,
                ..BoxesParams::default()
            },
            "boxes.tile_px",
        ),
        (
            BoxesParams {
                thumb_px: 15,
                ..BoxesParams::default()
            },
            "boxes.thumb_px",
        ),
    ] {
        invalid(name, run(&scene, Encoding::Boxes, EncodeParams { boxes, ..EncodeParams::default() }));
    }
}

// ---------------------------------------------------------------------------
// glyph
// ---------------------------------------------------------------------------

/// Two identical dark frames one second apart, with one event of every kind.
fn glyph_scene() -> synthetic::Scene {
    let frames = vec![solid(320, 200, [10, 10, 10]); 2];
    let events = vec![
        event(InteractionKind::Move, 0, 20, 20, None, None),
        event(InteractionKind::Move, 500, 60, 20, None, None),
        event(InteractionKind::Hover, 600, 100, 40, None, None),
        event(InteractionKind::Click, 700, 150, 40, None, None),
        event(InteractionKind::DoubleClick, 800, 220, 40, None, None),
        event(InteractionKind::Key, 900, 40, 100, Some("Enter"), None),
        event(InteractionKind::Text, 950, 40, 100, Some("hi"), None),
        event(InteractionKind::Voice, 100, 0, 0, None, Some(400)),
        event(InteractionKind::Voice, 900, 0, 0, None, None),
        event(InteractionKind::Click, 1500, 150, 40, None, None), // after the frame
    ];
    synthetic::Scene {
        width: 320,
        height: 200,
        frames,
        times_us: vec![0, 1_000_000],
        events,
    }
}

fn glyph_params(glyph: GlyphParams) -> EncodeParams {
    EncodeParams {
        glyph,
        ..EncodeParams::default()
    }
}

#[test]
fn glyph_draws_each_event_kind_at_its_position() {
    let scene = glyph_scene();
    let image = run(&scene, Encoding::Glyph, EncodeParams::default()).unwrap();
    let bg = [10, 10, 10, 255];
    assert_eq!((image.width, image.height), (320, 200));
    assert_eq!(image.annotations.len(), 10);
    assert!(image.annotations[0].clickable);
    assert!(image.annotations[1..].iter().all(|a| !a.clickable));
    let kinds: Vec<&str> = image.annotations[1..].iter().map(|a| a.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "glyph_move",
            "glyph_voice",
            "glyph_move",
            "glyph_hover",
            "glyph_click",
            "glyph_double_click",
            "glyph_key",
            "glyph_voice",
            "glyph_text"
        ]
    );

    // Move breadcrumbs: radius 2, orange, alpha 64 (1 s old) and 159 (0.5 s old).
    let blend = |alpha: u32| {
        [
            ((10 * (256 - alpha) + 255 * alpha + 128) / 256) as u8,
            ((10 * (256 - alpha) + 168 * alpha + 128) / 256) as u8,
            ((10 * (256 - alpha) + 128) / 256) as u8,
            255,
        ]
    };
    assert_eq!(px(&image, 20, 20), blend(64));
    assert_eq!(px(&image, 20, 20), [71, 50, 8, 255]);
    assert_eq!(px(&image, 22, 20), blend(64));
    assert_eq!(px(&image, 23, 20), bg);
    assert_eq!(px(&image, 60, 20), blend(159));
    assert_eq!(px(&image, 60, 20), [162, 108, 4, 255]);
    assert_eq!(rect(&image.annotations[1]), (18, 18, 5, 5));

    // Hover: dashed 25 px frame, 3 px on / 3 px off.
    assert_eq!(px(&image, 88, 28), [0, 200, 60, 255]);
    assert_eq!(px(&image, 91, 28), bg);
    assert_eq!(px(&image, 94, 28), [0, 200, 60, 255]);
    assert_eq!(px(&image, 88, 31), bg);
    assert_eq!(px(&image, 88, 34), [0, 200, 60, 255]);
    assert_eq!(px(&image, 112, 52), [0, 200, 60, 255]);
    assert_eq!(px(&image, 100, 40), bg);

    // Click: one solid red ring, squared radius 25..=49.
    assert_eq!(px(&image, 155, 40), [255, 0, 0, 255]);
    assert_eq!(px(&image, 157, 40), [255, 0, 0, 255]);
    assert_eq!(px(&image, 154, 40), bg);
    assert_eq!(px(&image, 158, 40), bg);
    assert_eq!(px(&image, 150, 40), bg);

    // Double click: two concentric rings, squared radius 25..=49 and 100..=144.
    assert_eq!(px(&image, 226, 40), [255, 0, 0, 255]);
    assert_eq!(px(&image, 229, 40), bg);
    assert_eq!(px(&image, 230, 40), [255, 0, 0, 255]);
    assert_eq!(px(&image, 232, 40), [255, 0, 0, 255]);
    assert_eq!(px(&image, 233, 40), bg);

    // Key badge "[Enter]" right of the anchor, text badge stacked below it.
    let key = of_kind(&image, "glyph_key")[0];
    assert_eq!(rect(key), (52, 95, 45, 11));
    assert_eq!(px(&image, 52, 95), [0, 0, 0, 255]);
    assert_eq!(px(&image, 96, 105), [0, 0, 0, 255]);
    assert_eq!(px(&image, 56, 97), [255, 255, 255, 255]);
    assert_eq!(px(&image, 60, 97), [255, 255, 255, 255]);
    assert_eq!(px(&image, 60, 96), [0, 0, 0, 255]);
    assert_eq!(px(&image, 46, 100), [255, 255, 255, 255]);
    let text = of_kind(&image, "glyph_text")[0];
    assert_eq!(rect(text), (52, 106, 63, 11));
    assert_eq!(px(&image, 52, 106), [0, 0, 0, 255]);
    assert_eq!(px(&image, 45, 103), [255, 255, 255, 255]);

    // Voice bar: 3 px at the top, time runs left (1 s ago) to right (now).
    assert_eq!(px(&image, 10, 1), [48, 48, 48, 255]);
    assert_eq!(px(&image, 31, 1), [48, 48, 48, 255]);
    assert_eq!(px(&image, 32, 1), [0, 220, 0, 255]);
    assert_eq!(px(&image, 127, 2), [0, 220, 0, 255]);
    assert_eq!(px(&image, 128, 1), [48, 48, 48, 255]);
    assert_eq!(px(&image, 287, 1), [48, 48, 48, 255]);
    assert_eq!(px(&image, 288, 1), [0, 220, 0, 255]);
    assert_eq!(px(&image, 319, 2), [255, 255, 255, 255]);
    assert_eq!(px(&image, 100, 3), bg);
    let voices = of_kind(&image, "glyph_voice");
    assert_eq!(rect(voices[0]), (32, 0, 96, 3));
    assert_eq!(rect(voices[1]), (288, 0, 32, 3));
    assert!(voices[0].label.contains("-0.900s to -0.600s"));
    assert!(voices[1].label.contains("-0.100s to now"));

    // The click that happens after the frame is not drawn: one click glyph remains.
    let clicks = of_kind(&image, "glyph_click");
    assert_eq!(clicks.len(), 1);
    assert!(clicks[0].label.contains("left click at (150,40) -0.300s"));
    assert_eq!(px(&image, 300, 180), bg);
}

#[test]
fn glyph_visibility_filters_and_window() {
    let scene = glyph_scene();
    let hidden = run(
        &scene,
        Encoding::Glyph,
        glyph_params(GlyphParams {
            show_click: false,
            ..GlyphParams::default()
        }),
    )
    .unwrap();
    assert_eq!(hidden.annotations.len(), 8);
    assert!(of_kind(&hidden, "glyph_click").is_empty());
    assert!(of_kind(&hidden, "glyph_double_click").is_empty());
    assert!(hidden.pixels.chunks_exact(4).all(|p| p != [255, 0, 0, 255]));
    assert_eq!(px(&hidden, 156, 40), [10, 10, 10, 255]);
    assert_eq!(px(&hidden, 226, 40), [10, 10, 10, 255]);

    let none = run(
        &scene,
        Encoding::Glyph,
        glyph_params(GlyphParams {
            show_move: false,
            show_click: false,
            show_hover: false,
            show_keys: false,
            show_voice: false,
            ..GlyphParams::default()
        }),
    )
    .unwrap();
    assert_eq!(none.annotations.len(), 1);
    assert_eq!(none.pixels, scene.frames[1]);

    // A 500 ms window drops the first move, the first voice span and nothing else.
    let recent = run(
        &scene,
        Encoding::Glyph,
        glyph_params(GlyphParams {
            window_ms: 500,
            ..GlyphParams::default()
        }),
    )
    .unwrap();
    assert_eq!(recent.annotations.len(), 8);
    assert_eq!(px(&recent, 20, 20), [10, 10, 10, 255]);
    assert_eq!(px(&recent, 60, 20), [71, 50, 8, 255]);
    assert_eq!(rect(&of_kind(&recent, "glyph_voice")[0]), (256, 0, 64, 3));

    let instant = run(
        &scene,
        Encoding::Glyph,
        glyph_params(GlyphParams {
            window_ms: 1,
            ..GlyphParams::default()
        }),
    )
    .unwrap();
    assert_eq!(instant.annotations.len(), 1);
    assert_eq!(instant.pixels, scene.frames[1]);
}

#[test]
fn glyph_skips_off_screen_events_and_validates_params() {
    let mut scene = glyph_scene();
    scene.events = vec![
        event(InteractionKind::Click, 100, -5, 10, None, None),
        event(InteractionKind::Click, 100, 320, 10, None, None),
        event(InteractionKind::Click, 100, 10, 200, None, None),
        event(InteractionKind::Move, 100, 10, -1, None, None),
        event(InteractionKind::Key, 100, 319, 199, Some("Ctrl+Enter"), None),
        event(InteractionKind::Voice, 100, -9, -9, None, None),
    ];
    let image = run(&scene, Encoding::Glyph, EncodeParams::default()).unwrap();
    assert_eq!(image.annotations.len(), 3);
    // "[Ctrl+Enter]" is 12 glyphs: 12 * 6 - 1 + 4 = 75 px. The badge flips to the
    // left of an anchor at the right edge and stays inside.
    let key = of_kind(&image, "glyph_key")[0];
    assert_eq!(rect(key), (232, 189, 75, 11));
    assert_eq!(rect(&of_kind(&image, "glyph_voice")[0]), (32, 0, 288, 3));

    let long = "a".repeat(40);
    scene.events = vec![
        event(InteractionKind::Text, 100, 40, 150, Some(&long), None),
        event(InteractionKind::Text, 200, 40, 20, Some("中文"), None),
        event(InteractionKind::Text, 300, 40, 170, Some("\u{1}\u{7f}"), None),
    ];
    let image = run(&scene, Encoding::Glyph, EncodeParams::default()).unwrap();
    let badges = of_kind(&image, "glyph_text");
    // "[type: " + 24 characters + "...]" is 35 characters wide.
    assert_eq!(rect(badges[0]), (52, 145, 213, 11));
    assert!(badges[0].label.contains("typed text"));
    // Non-ASCII characters are drawn as "?": "[type: ??]".
    assert_eq!(rect(badges[1]), (52, 15, 63, 11));
    // So are control characters and DEL.
    assert_eq!(rect(badges[2]), (52, 165, 63, 11));
    assert_eq!(px(&image, 54 + 6 * 7 + 2, 167), [255, 255, 255, 255]);

    // The idle voice bar is laid down before every glyph, so an earlier glyph
    // in the top rows survives outside the active span.
    scene.events = vec![
        event(InteractionKind::Move, 100, 32, 1, None, None),
        event(InteractionKind::Voice, 200, 0, 0, None, Some(400)),
    ];
    let image = run(&scene, Encoding::Glyph, EncodeParams::default()).unwrap();
    // The move is 900 ms old: fresh = 256 - 230 = 26, alpha = 64 + 26 * 191 / 256 = 83,
    // blended over the idle bar (48, 48, 48) that was laid down first.
    assert_eq!(
        px(&image, 32, 1),
        [
            ((48 * 173 + 255 * 83 + 128) / 256) as u8,
            ((48 * 173 + 168 * 83 + 128) / 256) as u8,
            ((48 * 173 + 128) / 256) as u8,
            255
        ]
    );
    assert_eq!(px(&image, 32, 1), [115, 87, 32, 255]);
    assert_eq!(px(&image, 35, 1), [48, 48, 48, 255]);
    assert_eq!(px(&image, 10, 1), [48, 48, 48, 255]);
    assert_eq!(px(&image, 64, 1), [0, 220, 0, 255]);
    assert_eq!(rect(&of_kind(&image, "glyph_voice")[0]), (64, 0, 64, 3));

    // Voice spans at the window edges: one starting at the frame time, one that
    // ends before it starts.
    scene.events = vec![
        event(InteractionKind::Voice, 1000, 0, 0, None, None),
        event(InteractionKind::Voice, 300, 0, 0, None, Some(200)),
    ];
    let image = run(&scene, Encoding::Glyph, EncodeParams::default()).unwrap();
    let voices = of_kind(&image, "glyph_voice");
    // Sorted by start time: the inverted span first, then the one at the frame time.
    assert_eq!(rect(voices[0]), (96, 0, 1, 3));
    assert_eq!(rect(voices[1]), (319, 0, 1, 3));

    invalid(
        "glyph.window_ms",
        run(
            &scene,
            Encoding::Glyph,
            glyph_params(GlyphParams {
                window_ms: 0,
                ..GlyphParams::default()
            }),
        ),
    );
}

// ---------------------------------------------------------------------------
// trail
// ---------------------------------------------------------------------------

/// Documented history blend: tint the history pixel, then mix it over `base`.
fn ghost(base: [u8; 4], history: [u8; 4], weight: f32, tint: [u8; 3], strength: f32) -> [u8; 4] {
    let alpha = (f64::from(weight) * 256.0).round() as u32;
    let pull = (f64::from(strength) * 256.0).round() as u32;
    let mut out = [0u8; 4];
    for channel in 0..3 {
        let tinted = (u32::from(history[channel]) * (256 - pull) + u32::from(tint[channel]) * pull + 128) / 256;
        out[channel] = ((u32::from(base[channel]) * (256 - alpha) + tinted * alpha + 128) / 256) as u8;
    }
    out[3] = 255;
    out
}

#[test]
fn trail_blends_history_by_weight_with_tint() {
    let bg = [100, 100, 100];
    let light = [200, 200, 200];
    let mut frames = vec![solid(320, 200, bg); 3];
    paint(&mut frames[1], 320, 10, 10, 20, 20, light); // t-1 only
    paint(&mut frames[2], 320, 30, 10, 40, 20, light); // t
    paint(&mut frames[0], 320, 60, 10, 70, 20, light); // t-2 only
    let scene = scene_of(320, 200, frames, 100_000);
    let params = TrailParams::default();
    let image = run(&scene, Encoding::Trail, EncodeParams::default()).unwrap();
    let base = [100, 100, 100, 255];
    let (cool, warm) = (params.cool_tint, params.warm_tint);

    // Only F_{t-1} differs: warm layer at weight 0.35.
    let expected = ghost(base, [200, 200, 200, 255], 0.35, warm, 0.15);
    assert_eq!(px(&image, 12, 12), expected);
    assert_eq!(px(&image, 12, 12), [138, 134, 125, 255]);
    // Only F_{t-2} differs: cool layer at weight 0.18.
    let expected = ghost(base, [200, 200, 200, 255], 0.18, cool, 0.15);
    assert_eq!(px(&image, 62, 12), expected);
    assert_eq!(px(&image, 62, 12), [113, 119, 119, 255]);
    // Both differ: each layer is mixed over F_t, so the newer warm layer wins.
    let expected = ghost([200, 200, 200, 255], base, 0.35, warm, 0.15);
    assert_eq!(px(&image, 32, 12), expected);
    assert_eq!(px(&image, 32, 12), [173, 169, 160, 255]);
    // Unchanged pixels stay exactly the latest frame.
    assert_eq!(px(&image, 50, 50), base);
    assert_eq!(px(&image, 25, 12), base);
    assert_eq!(px(&image, 15, 25), base);

    let ghosts = of_kind(&image, "trail_ghost");
    assert_eq!(ghosts.len(), 2);
    assert_eq!(rect(ghosts[0]), (30, 10, 40, 10));
    assert!(ghosts[0].label.contains("t-2"));
    assert_eq!(rect(ghosts[1]), (10, 10, 30, 10));
    assert!(ghosts[1].label.contains("t-1"));
    assert!(ghosts.iter().all(|g| !g.clickable));
    assert!(image.annotations[0].clickable);

    // A larger tau removes both layers.
    let image = run(
        &scene,
        Encoding::Trail,
        EncodeParams {
            trail: TrailParams {
                tau: 255,
                ..TrailParams::default()
            },
            ..EncodeParams::default()
        },
    )
    .unwrap();
    assert_eq!(image.pixels, scene.frames[2]);
    assert_eq!(image.annotations.len(), 1);

    // Weight 1 replaces the pixel by the tinted history; weight 0 changes nothing.
    let full = EncodeParams {
        trail: TrailParams {
            weight_t1: 1.0,
            weight_t2: 0.0,
            ..TrailParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Trail, full).unwrap();
    assert_eq!(px(&image, 12, 12), [208, 196, 170, 255]);
    assert_eq!(px(&image, 62, 12), base);
    assert_eq!(px(&image, 32, 12), [123, 111, 85, 255]);
}

#[test]
fn trail_scroll_guard_replaces_ghosts_with_an_arrow() {
    let scene = synthetic::vertical_scroll(WIDTH, HEIGHT, 8, 12, PERIOD_US);
    let latest = &scene.frames[7];
    let image = run(&scene, Encoding::Trail, EncodeParams::default()).unwrap();
    let guard = of_kind(&image, "scroll_guard");
    assert_eq!(guard.len(), 1);
    assert!(!guard[0].clickable);
    assert!(of_kind(&image, "trail_ghost").is_empty());
    // 12 px per frame times gain 12 = 144 px, centred at y = 180, 20 px from the right edge.
    assert_eq!(rect(guard[0]), (611, 108, 19, 145));
    assert!(guard[0].label.contains("content moves down by 12.0 px/frame"), "{}", guard[0].label);
    let blocks = guard[0].label.rsplit_once('(').expect("block count").1;
    let (moved, rest) = blocks.split_once('/').expect("moved/total");
    let total = rest.split(' ').next().unwrap();
    let (moved, total): (i64, i64) = (moved.parse().unwrap(), total.parse().unwrap());
    assert!(moved * 4 >= total * 3, "{moved}/{total}");
    // Outside the arrow the image is exactly the latest frame.
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let (x0, y0, w, h) = rect(guard[0]);
            let inside = x >= x0 as u32 && x < (x0 as u32 + w) && y >= y0 as u32 && y < (y0 as u32 + h);
            if !inside {
                assert_eq!(px(&image, x, y), frame_px(latest, WIDTH, x, y), "{x},{y}");
            }
        }
    }
    // The arrow is a 70% blend of cyan over the page, once per pixel.
    let mixed = |under: [u8; 4]| {
        [
            ((u32::from(under[0]) * 77 + 128) / 256) as u8,
            ((u32::from(under[1]) * 77 + 200 * 179 + 128) / 256) as u8,
            ((u32::from(under[2]) * 77 + 255 * 179 + 128) / 256) as u8,
            255,
        ]
    };
    assert_eq!(px(&image, 620, 180), mixed(frame_px(latest, WIDTH, 620, 180)));
    // The head's base row (y = 228) belongs to the head only, the shaft stops at 227.
    assert_eq!(px(&image, 620, 228), mixed(frame_px(latest, WIDTH, 620, 228)));
    assert_eq!(px(&image, 611, 228), mixed(frame_px(latest, WIDTH, 611, 228)));
    assert_eq!(px(&image, 611, 227), frame_px(latest, WIDTH, 611, 227));
    assert_eq!(px(&image, 620, 227), mixed(frame_px(latest, WIDTH, 620, 227)));
    assert_eq!(px(&image, 620, 252), mixed(frame_px(latest, WIDTH, 620, 252)));

    // A ratio of 1.0 can never be exceeded, so the guard stays off.
    let off = EncodeParams {
        trail: TrailParams {
            scroll_guard_ratio: 1.0,
            ..TrailParams::default()
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Trail, off).unwrap();
    assert!(of_kind(&image, "scroll_guard").is_empty());
    assert_eq!(of_kind(&image, "trail_ghost").len(), 2);
    assert_ne!(px(&image, 100, 100), frame_px(latest, WIDTH, 100, 100));

    // Small motion never trips the guard.
    let scene = motion();
    let image = run(&scene, Encoding::Trail, EncodeParams::default()).unwrap();
    assert!(of_kind(&image, "scroll_guard").is_empty());
    let ghosts = of_kind(&image, "trail_ghost");
    assert_eq!(rect(ghosts[0]), (130, 132, 116, 96));
    assert_eq!(rect(ghosts[1]), (140, 132, 106, 96));
    assert_eq!(px(&image, 300, 50), frame_px(&scene.frames[7], WIDTH, 300, 50));
    let trailing = px(&image, 135, 150);
    let history = frame_px(&scene.frames[5], WIDTH, 135, 150);
    assert_ne!(trailing, frame_px(&scene.frames[7], WIDTH, 135, 150));
    assert!(u32::from(trailing[0]) < u32::from(history[0]));
}

#[test]
fn trail_requires_three_frames_and_sane_params() {
    let two = synthetic::still(WIDTH, HEIGHT, 2, PERIOD_US);
    assert_eq!(
        error(run(&two, Encoding::Trail, EncodeParams::default())),
        EncodeError::TooFewFrames {
            format: Encoding::Trail,
            needed: 3,
            got: 2
        }
    );
    let scene = motion();
    for (trail, name) in [
        (
            TrailParams {
                tau: 0,
                ..TrailParams::default()
            },
            "trail.tau",
        ),
        (
            TrailParams {
                weight_t2: 1.5,
                ..TrailParams::default()
            },
            "trail.weight_t2",
        ),
        (
            TrailParams {
                weight_t1: -0.1,
                ..TrailParams::default()
            },
            "trail.weight_t1",
        ),
        (
            TrailParams {
                tint_strength: 2.0,
                ..TrailParams::default()
            },
            "trail.tint_strength",
        ),
        (
            TrailParams {
                scroll_guard_ratio: 0.0,
                ..TrailParams::default()
            },
            "trail.scroll_guard_ratio",
        ),
        (
            TrailParams {
                scroll_arrow_gain: f32::INFINITY,
                ..TrailParams::default()
            },
            "trail.scroll_arrow_gain",
        ),
        (
            TrailParams {
                scroll_search_px: 257,
                ..TrailParams::default()
            },
            "trail.scroll_search_px",
        ),
    ] {
        invalid(name, run(&scene, Encoding::Trail, EncodeParams { trail, ..EncodeParams::default() }));
    }
}

// ---------------------------------------------------------------------------
// grid
// ---------------------------------------------------------------------------

#[test]
fn grid_layout_labels_and_cell_mapping() {
    let scene = motion();
    let image = run(&scene, Encoding::Grid, EncodeParams::default()).unwrap();
    // 320x180 cells, 2 px gap.
    assert_eq!((image.width, image.height), (642, 362));
    // Eight frames: picks 0, 2, 4, 7.
    let picks = [0usize, 2, 4, 7];
    let texts = ["#1 0.00s", "#2 +0.07s", "#3 +0.13s", "#4 +0.23s"];
    let cells = of_kind(&image, "grid_cell");
    let labels = of_kind(&image, "grid_label");
    assert_eq!((cells.len(), labels.len()), (4, 4));
    for k in 0..4usize {
        let (ox, oy) = ((k % 2) as u32 * 322, (k / 2) as u32 * 182);
        assert_eq!(rect(cells[k]), (ox as i32, oy as i32, 320, 180));
        assert!(cells[k].clickable);
        assert!(cells[k].label.contains(texts[k]), "{}", cells[k].label);
        assert!(cells[k].label.contains(&format!("seq {}", picks[k])));
        // The label states how a cell pixel maps back to the frame pixel.
        assert!(cells[k].label.contains("dx*640/320"), "{}", cells[k].label);
        assert!(cells[k].label.contains("dy*360/180"), "{}", cells[k].label);
        // Label plate: (n * 6 - 1) * 2 + 4 px wide, 7 * 2 + 4 = 18 px high.
        let glyphs = texts[k].chars().count() as i32;
        let label_w = (glyphs * 6 - 1) * 2 + 4;
        assert_eq!(rect(labels[k]), (ox as i32, oy as i32, label_w as u32, 18));
        assert!(!labels[k].clickable);
        assert!(labels[k].label.contains(texts[k]));
        assert_eq!(px(&image, ox + 1, oy + 1), [0, 0, 0, 255]);
        assert_eq!(px(&image, ox + 4, oy + 2), [255, 255, 255, 255]);
        assert_eq!(px(&image, ox + label_w as u32 - 1, oy + 17), [0, 0, 0, 255]);
        // Outside the plate each cell pixel is the frame pixel at twice the offset.
        for (dx, dy) in [(150u32, 100u32), (200, 40), (319, 179), (100, 60)] {
            assert_eq!(
                px(&image, ox + dx, oy + dy),
                frame_px(&scene.frames[picks[k]], WIDTH, 2 * dx, 2 * dy),
                "cell {k} {dx},{dy}"
            );
        }
    }
    // The object sits at x 100..196 in frame 2 (top-right cell) and at x 150..246
    // in frame 7 (bottom-right cell).
    assert_eq!(px(&image, 322 + 60, 76), frame_px(&scene.frames[2], WIDTH, 120, 152));
    assert_eq!(px(&image, 322 + 100, 182 + 76), frame_px(&scene.frames[7], WIDTH, 200, 152));
    // Separators are black.
    for y in 0..362 {
        assert_eq!(px(&image, 320, y), [0, 0, 0, 255]);
        assert_eq!(px(&image, 321, y), [0, 0, 0, 255]);
    }
    for x in 0..642 {
        assert_eq!(px(&image, x, 180), [0, 0, 0, 255]);
    }
}

#[test]
fn grid_picks_four_evenly_spaced_frames_and_honours_scale_gap_label() {
    let scene = synthetic::horizontal_motion(WIDTH, HEIGHT, 4, 40, PERIOD_US);
    let full = EncodeParams {
        grid: GridParams {
            cell_scale: 1.0,
            gap_px: 0,
            label_scale: 1,
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Grid, full).unwrap();
    assert_eq!((image.width, image.height), (1280, 720));
    for k in 0..4usize {
        let (ox, oy) = ((k % 2) as u32 * 640, (k / 2) as u32 * 360);
        assert_eq!(px(&image, ox + 100, oy + 50), frame_px(&scene.frames[k], WIDTH, 100, 50));
        assert_eq!(px(&image, ox + 639, oy + 359), frame_px(&scene.frames[k], WIDTH, 639, 359));
        let label = &of_kind(&image, "grid_label")[k];
        // "#1 0.00s" is 8 glyphs: (8 * 6 - 1) + 4 = 51 px wide, 7 + 4 = 11 px high.
        let glyphs = if k == 0 { 8 } else { 9 };
        assert_eq!(rect(label), (ox as i32, oy as i32, (glyphs * 6 - 1 + 4) as u32, 11));
        assert_eq!(px(&image, ox + 3, oy + 2), [255, 255, 255, 255]);
    }
    let texts: Vec<String> = of_kind(&image, "grid_cell")
        .iter()
        .map(|c| c.label.clone())
        .collect();
    assert!(texts[0].contains("#1 0.00s"));
    assert!(texts[1].contains("#2 +0.03s"));
    assert!(texts[2].contains("#3 +0.07s"));
    assert!(texts[3].contains("#4 +0.10s"));

    let quarter = EncodeParams {
        grid: GridParams {
            cell_scale: 0.25,
            gap_px: 8,
            label_scale: 1,
        },
        ..EncodeParams::default()
    };
    let image = run(&scene, Encoding::Grid, quarter).unwrap();
    assert_eq!((image.width, image.height), (328, 188));
    // Cell 1 starts at (168, 0); its pixel (40, 40) samples the frame at (160, 160).
    assert_eq!(px(&image, 168 + 40, 40), frame_px(&scene.frames[1], WIDTH, 160, 160));
    assert_eq!(px(&image, 164, 98), [0, 0, 0, 255]);
    assert_eq!(px(&image, 168, 94), [0, 0, 0, 255]);
}

#[test]
fn grid_requires_four_frames_and_valid_params() {
    let three = synthetic::still(WIDTH, HEIGHT, 3, PERIOD_US);
    assert_eq!(
        error(run(&three, Encoding::Grid, EncodeParams::default())),
        EncodeError::TooFewFrames {
            format: Encoding::Grid,
            needed: 4,
            got: 3
        }
    );
    let scene = motion();
    for (grid, name) in [
        (
            GridParams {
                cell_scale: 0.0,
                ..GridParams::default()
            },
            "grid.cell_scale",
        ),
        (
            GridParams {
                cell_scale: 4.5,
                ..GridParams::default()
            },
            "grid.cell_scale",
        ),
        (
            GridParams {
                gap_px: 65,
                ..GridParams::default()
            },
            "grid.gap_px",
        ),
        (
            GridParams {
                label_scale: 0,
                ..GridParams::default()
            },
            "grid.label_scale",
        ),
    ] {
        invalid(name, run(&scene, Encoding::Grid, EncodeParams { grid, ..EncodeParams::default() }));
    }
}

// ---------------------------------------------------------------------------
// cross-cutting contract
// ---------------------------------------------------------------------------

#[test]
fn every_encoding_rejects_empty_input_and_checks_its_minimum() {
    let empty: Vec<FrameView<'_>> = Vec::new();
    for format in Encoding::ALL {
        let request = EncodeRequest {
            frames: &empty,
            format,
            params: EncodeParams::default(),
            events: &[],
        };
        assert_eq!(encode(&request), Err(EncodeError::NoFrames), "{format}");
    }
    let one = synthetic::still(WIDTH, HEIGHT, 1, PERIOD_US);
    for format in Encoding::ALL {
        let result = run(&one, format, EncodeParams::default());
        let needed = format.min_frames();
        if needed == 1 {
            assert!(result.is_ok(), "{format}");
        } else {
            assert_eq!(error(result), EncodeError::TooFewFrames { format, needed, got: 1 }, "{format}");
        }
    }
    assert_eq!(Encoding::Raw.min_frames(), 1);
    assert_eq!(Encoding::Glyph.min_frames(), 1);
    assert_eq!(Encoding::Flow.min_frames(), 2);
    assert_eq!(Encoding::Rank.min_frames(), 2);
    assert_eq!(Encoding::Slit.min_frames(), 2);
    assert_eq!(Encoding::Boxes.min_frames(), 2);
    assert_eq!(Encoding::Rgb.min_frames(), 3);
    assert_eq!(Encoding::Trail.min_frames(), 3);
    assert_eq!(Encoding::Grid.min_frames(), 4);
}

#[test]
fn unknown_format_names_are_rejected() {
    for format in Encoding::ALL {
        assert_eq!(Encoding::parse(format.name()), Ok(format));
    }
    for name in ["latest", "", "FLOW", "burst_rgb", "flow "] {
        assert_eq!(Encoding::parse(name), Err(EncodeError::UnknownFormat(name.to_owned())));
    }
    assert_eq!(
        Encoding::parse("burst_grid").unwrap_err().to_string(),
        "unknown encoding format \"burst_grid\""
    );
}

#[test]
fn frames_must_be_sorted_and_uniform() {
    let a = synthetic::still(8, 8, 1, 0);
    let b = synthetic::still(8, 9, 1, 1);
    let c = synthetic::still(8, 8, 2, 10);
    let views = vec![a.views()[0], c.views()[1], c.views()[0]];
    let request = EncodeRequest {
        frames: &views,
        format: Encoding::Raw,
        params: EncodeParams::default(),
        events: &[],
    };
    assert_eq!(encode(&request), Err(EncodeError::UnsortedFrames { index: 2 }));

    let views = vec![a.views()[0], b.views()[0]];
    let request = EncodeRequest {
        frames: &views,
        format: Encoding::Flow,
        params: EncodeParams::default(),
        events: &[],
    };
    assert_eq!(
        encode(&request),
        Err(EncodeError::SizeMismatch {
            index: 1,
            expected: (8, 8),
            found: (8, 9)
        })
    );

    let huge = [FrameView {
        width: 9000,
        height: 8,
        pixels: &[],
        captured_us: 0,
        sequence: 0,
    }];
    let request = EncodeRequest {
        frames: &huge,
        format: Encoding::Raw,
        params: EncodeParams::default(),
        events: &[],
    };
    assert!(matches!(encode(&request), Err(EncodeError::InvalidFrame { index: 0, .. })));
}

#[test]
fn annotations_separate_clickable_picture_from_overlays() {
    let overlays = [
        "flow_arrow",
        "change_box",
        "change_label",
        "change_thumb",
        "glyph_move",
        "glyph_click",
        "glyph_double_click",
        "glyph_hover",
        "glyph_key",
        "glyph_text",
        "glyph_voice",
        "slit_band",
        "scroll_guard",
        "trail_ghost",
        "grid_label",
    ];
    let clickable = ["base", "change_region", "grid_cell"];
    let motion = motion();
    let scroll = synthetic::vertical_scroll(WIDTH, HEIGHT, 8, 12, PERIOD_US);
    let pointer = synthetic::pointer(WIDTH, HEIGHT);
    let scenes: [(Encoding, &synthetic::Scene); 9] = [
        (Encoding::Raw, &pointer),
        (Encoding::Flow, &motion),
        (Encoding::Rgb, &motion),
        (Encoding::Rank, &motion),
        (Encoding::Slit, &scroll),
        (Encoding::Boxes, &pointer),
        (Encoding::Glyph, &pointer),
        (Encoding::Trail, &motion),
        (Encoding::Grid, &motion),
    ];
    for (format, scene) in scenes {
        let image = run(scene, format, EncodeParams::default()).unwrap();
        assert_eq!(
            image.pixels.len(),
            image.width as usize * image.height as usize * 4,
            "{format}"
        );
        // grid has no whole-frame base: its four cells are the picture.
        let has_base = format != Encoding::Grid;
        assert_eq!(image.annotations[0].kind, if has_base { "base" } else { "grid_cell" }, "{format}");
        if has_base {
            assert_eq!(rect(&image.annotations[0]), (0, 0, WIDTH, HEIGHT), "{format}");
        }
        // Only `raw` may pass alpha through; every other encoding writes opaque pixels.
        assert!(image.pixels.chunks_exact(4).all(|p| p[3] == 255), "{format}");
        for note in &image.annotations {
            assert!(note.bbox.is_some(), "{format} {}", note.kind);
            assert!(!note.label.is_empty(), "{format} {}", note.kind);
            let is_overlay = overlays.contains(&note.kind.as_str());
            let is_picture = clickable.contains(&note.kind.as_str());
            assert!(is_overlay || is_picture, "{format} {}", note.kind);
            if is_overlay {
                assert!(!note.clickable, "{format} {}", note.kind);
            }
        }
        // rank has no picture region; every other encoding keeps one clickable region.
        let picture: Vec<&Annotation> = image.annotations.iter().filter(|a| a.clickable).collect();
        if format == Encoding::Rank {
            assert!(picture.is_empty());
            assert!(!image.annotations[0].clickable);
        } else {
            assert!(!picture.is_empty(), "{format}");
        }
        if has_base && overlays.iter().any(|kind| of_kind(&image, kind).len() > 0) {
            assert!(picture.iter().any(|a| a.kind == "base"), "{format}");
        }
    }
    // The overlay encodings really do produce non-clickable blocks.
    let image = run(&motion, Encoding::Flow, EncodeParams::default()).unwrap();
    assert!(!of_kind(&image, "flow_arrow").is_empty());
    let image = run(&scroll, Encoding::Slit, EncodeParams::default()).unwrap();
    assert_eq!(of_kind(&image, "slit_band").len(), 1);
    let image = run(&scroll, Encoding::Trail, EncodeParams::default()).unwrap();
    assert_eq!(of_kind(&image, "scroll_guard").len(), 1);
    let image = run(&motion, Encoding::Grid, EncodeParams::default()).unwrap();
    assert_eq!(of_kind(&image, "grid_label").len(), 4);
    let image = run(&motion, Encoding::Trail, EncodeParams::default()).unwrap();
    assert_eq!(of_kind(&image, "trail_ghost").len(), 2);
}

#[test]
fn every_encoding_except_raw_writes_opaque_alpha() {
    // Alpha 0, 7, 255 and mixed values spread over the frames of a moving scene.
    let mut scene = synthetic::horizontal_motion(96, 72, 4, 6, PERIOD_US);
    for (index, frame) in scene.frames.iter_mut().enumerate() {
        for (i, pixel) in frame.chunks_exact_mut(4).enumerate() {
            pixel[3] = [0u8, 7, 255, (i % 251) as u8][(i + index) % 4];
        }
    }
    let mut cases: Vec<(Encoding, EncodeParams)> = Encoding::ALL
        .into_iter()
        .map(|format| (format, EncodeParams::default()))
        .collect();
    // The layouts that copy the latest frame into a larger canvas.
    cases.push((
        Encoding::Boxes,
        EncodeParams {
            boxes: BoxesParams {
                layout: BoxesLayout::Ribbon,
                ..BoxesParams::default()
            },
            ..EncodeParams::default()
        },
    ));
    cases.push((
        Encoding::Slit,
        EncodeParams {
            slit: SlitParams {
                axis: SlitAxis::XT,
                ..SlitParams::default()
            },
            ..EncodeParams::default()
        },
    ));
    cases.push((
        Encoding::Boxes,
        EncodeParams {
            boxes: BoxesParams {
                split_regions: false,
                ..BoxesParams::default()
            },
            ..EncodeParams::default()
        },
    ));
    for (format, params) in cases {
        let image = run(&scene, format, params).unwrap();
        let opaque = image.pixels.chunks_exact(4).filter(|pixel| pixel[3] == 255).count();
        if format == Encoding::Raw {
            // raw is the documented exception: it keeps the input alpha.
            assert_eq!(image.pixels, scene.frames[3]);
            assert!(opaque < image.pixels.len() / 4, "raw must keep the input alpha");
        } else {
            assert_eq!(opaque, image.pixels.len() / 4, "{format} wrote a non-opaque pixel");
        }
    }
}

// ---------------------------------------------------------------------------
// documentation consistency
// ---------------------------------------------------------------------------

fn docs() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/ENCODINGS.md");
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Parameter name and default value exactly as `docs/ENCODINGS.md` must list them.
fn documented_defaults() -> Vec<(&'static str, &'static str)> {
    vec![
        ("flow.grid_step_px", "24"),
        ("flow.match_radius_px", "4"),
        ("flow.search_radius_px", "15"),
        ("flow.arrow_scale", "1.0"),
        ("flow.max_arrows", "64"),
        ("flow.min_motion_px", "2"),
        ("rgb.gray_weights", "[77, 150, 29]"),
        ("rank.frames", "0"),
        ("rank.weights", "linear"),
        ("slit.axis", "yt"),
        ("slit.position", "active_center"),
        ("slit.band_px", "64"),
        ("slit.sample_rate_hz", "16"),
        ("boxes.window_ms", "1000"),
        ("boxes.styles", "[dashed #FF5000, solid #FFE600, solid #00FFFF]"),
        ("boxes.layout", "overlay"),
        ("boxes.split_regions", "true"),
        ("boxes.max_boxes", "12"),
        ("boxes.tile_px", "32"),
        ("boxes.thumb_px", "96"),
        ("glyph.window_ms", "1000"),
        ("glyph.show_move", "true"),
        ("glyph.show_click", "true"),
        ("glyph.show_hover", "true"),
        ("glyph.show_keys", "true"),
        ("glyph.show_voice", "true"),
        ("trail.tau", "24"),
        ("trail.weight_t2", "0.18"),
        ("trail.weight_t1", "0.35"),
        ("trail.tint_strength", "0.15"),
        ("trail.cool_tint", "[0, 220, 255]"),
        ("trail.warm_tint", "[255, 176, 0]"),
        ("trail.scroll_guard_ratio", "0.35"),
        ("trail.scroll_arrow_gain", "12.0"),
        ("trail.scroll_search_px", "64"),
        ("grid.cell_scale", "0.5"),
        ("grid.gap_px", "2"),
        ("grid.label_scale", "2"),
    ]
}

/// The same list read back from `EncodeParams::default()`.
fn actual_defaults() -> Vec<(String, String)> {
    let p = EncodeParams::default();
    let float = |v: f32| {
        let text = format!("{v}");
        if text.contains('.') { text } else { format!("{text}.0") }
    };
    let color = |c: [u8; 3]| format!("[{}, {}, {}]", c[0], c[1], c[2]);
    let style = |s: BoxStyle| {
        format!(
            "{} #{:02X}{:02X}{:02X}",
            if s.dashed { "dashed" } else { "solid" },
            s.color[0],
            s.color[1],
            s.color[2]
        )
    };
    let mut rows = vec![
        ("flow.grid_step_px".to_owned(), p.flow.grid_step_px.to_string()),
        ("flow.match_radius_px".to_owned(), p.flow.match_radius_px.to_string()),
        ("flow.search_radius_px".to_owned(), p.flow.search_radius_px.to_string()),
        ("flow.arrow_scale".to_owned(), float(p.flow.arrow_scale)),
        ("flow.max_arrows".to_owned(), p.flow.max_arrows.to_string()),
        ("flow.min_motion_px".to_owned(), p.flow.min_motion_px.to_string()),
        ("rgb.gray_weights".to_owned(), format!("{:?}", p.rgb.gray_weights)),
        ("rank.frames".to_owned(), p.rank.frames.to_string()),
        (
            "rank.weights".to_owned(),
            match p.rank.weights {
                RankWeights::Linear => "linear".to_owned(),
                RankWeights::Custom(_) => "custom".to_owned(),
            },
        ),
        (
            "slit.axis".to_owned(),
            match p.slit.axis {
                SlitAxis::YT => "yt".to_owned(),
                SlitAxis::XT => "xt".to_owned(),
            },
        ),
        (
            "slit.position".to_owned(),
            match p.slit.position {
                SlitPosition::ActiveCenter => "active_center".to_owned(),
                SlitPosition::Fixed(v) => format!("fixed({v})"),
            },
        ),
        ("slit.band_px".to_owned(), p.slit.band_px.to_string()),
        ("slit.sample_rate_hz".to_owned(), p.slit.sample_rate_hz.to_string()),
        ("boxes.window_ms".to_owned(), p.boxes.window_ms.to_string()),
        (
            "boxes.styles".to_owned(),
            format!(
                "[{}]",
                p.boxes.styles.iter().map(|s| style(*s)).collect::<Vec<_>>().join(", ")
            ),
        ),
        (
            "boxes.layout".to_owned(),
            match p.boxes.layout {
                BoxesLayout::Overlay => "overlay".to_owned(),
                BoxesLayout::Ribbon => "ribbon".to_owned(),
            },
        ),
        ("boxes.split_regions".to_owned(), p.boxes.split_regions.to_string()),
        ("boxes.max_boxes".to_owned(), p.boxes.max_boxes.to_string()),
        ("boxes.tile_px".to_owned(), p.boxes.tile_px.to_string()),
        ("boxes.thumb_px".to_owned(), p.boxes.thumb_px.to_string()),
        ("glyph.window_ms".to_owned(), p.glyph.window_ms.to_string()),
        ("glyph.show_move".to_owned(), p.glyph.show_move.to_string()),
        ("glyph.show_click".to_owned(), p.glyph.show_click.to_string()),
        ("glyph.show_hover".to_owned(), p.glyph.show_hover.to_string()),
        ("glyph.show_keys".to_owned(), p.glyph.show_keys.to_string()),
        ("glyph.show_voice".to_owned(), p.glyph.show_voice.to_string()),
        ("trail.tau".to_owned(), p.trail.tau.to_string()),
        ("trail.weight_t2".to_owned(), float(p.trail.weight_t2)),
        ("trail.weight_t1".to_owned(), float(p.trail.weight_t1)),
        ("trail.tint_strength".to_owned(), float(p.trail.tint_strength)),
        ("trail.cool_tint".to_owned(), color(p.trail.cool_tint)),
        ("trail.warm_tint".to_owned(), color(p.trail.warm_tint)),
        ("trail.scroll_guard_ratio".to_owned(), float(p.trail.scroll_guard_ratio)),
        ("trail.scroll_arrow_gain".to_owned(), float(p.trail.scroll_arrow_gain)),
        ("trail.scroll_search_px".to_owned(), p.trail.scroll_search_px.to_string()),
        ("grid.cell_scale".to_owned(), float(p.grid.cell_scale)),
        ("grid.gap_px".to_owned(), p.grid.gap_px.to_string()),
        ("grid.label_scale".to_owned(), p.grid.label_scale.to_string()),
    ];
    rows.sort();
    rows
}

#[test]
fn docs_parameter_table_matches_defaults() {
    let text = docs();
    let mut rows = Vec::new();
    for line in text.lines() {
        // Rows look like: | `flow.grid_step_px` | `24` | ... |
        let mut parts = line.split('`');
        if let (Some("| "), Some(name), Some(" | "), Some(value), Some(rest)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) && name.contains('.')
            && rest.starts_with(" |")
        {
            rows.push((name.to_owned(), value.to_owned()));
        }
    }
    let mut expected: Vec<(String, String)> = documented_defaults()
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    expected.sort();
    rows.sort();
    assert_eq!(rows, expected, "parameter table in docs/ENCODINGS.md is out of date");
    assert_eq!(actual_defaults(), expected, "EncodeParams::default() is out of date");
}

#[test]
fn docs_font_table_matches_code() {
    let text = docs();
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some((code, columns)) = line.split_once(": ") else {
            continue;
        };
        let bytes: Vec<&str> = columns.split(' ').collect();
        if code.len() == 2
            && code.bytes().all(|b| b.is_ascii_hexdigit())
            && bytes.len() == 5
            && bytes.iter().all(|b| b.len() == 2 && b.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            let code = u32::from_str_radix(code, 16).unwrap();
            let glyph: Vec<u8> = bytes.iter().map(|b| u8::from_str_radix(b, 16).unwrap()).collect();
            rows.push((code, glyph));
        }
    }
    assert_eq!(rows.len(), 95, "font table in docs/ENCODINGS.md must list ASCII 20..7E");
    for (index, (code, glyph)) in rows.iter().enumerate() {
        assert_eq!(*code, 32 + index as u32);
        assert_eq!(glyph.as_slice(), FONT_5X7[index].as_slice(), "glyph {code:#04X}");
    }
    // The Python verifier carries the same font as one hex string.
    let hex_line = text
        .lines()
        .find(|line| line.starts_with("FONT_HEX = \""))
        .expect("FONT_HEX line of the verifier script");
    let hex = hex_line.trim_start_matches("FONT_HEX = \"").trim_end_matches('"');
    let bytes: Vec<u8> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex digit pair"))
        .collect();
    let expected: Vec<u8> = FONT_5X7.iter().flatten().copied().collect();
    assert_eq!(bytes, expected, "FONT_HEX in docs/ENCODINGS.md is out of date");
}

#[test]
fn docs_describe_every_encoding_with_sources() {
    let text = docs();
    for (index, format) in Encoding::ALL.into_iter().enumerate() {
        let heading = format!("## {}. {}", index + 1, format.name());
        let start = text
            .find(&heading)
            .unwrap_or_else(|| panic!("missing section {heading:?}"));
        let rest = &text[start + heading.len()..];
        let end = rest.find("\n## ").unwrap_or(rest.len());
        let section = &rest[..end];
        for part in ["算法", "输入", "输出", "参数", "标注", "优点", "缺点", "适用场景", "来源"] {
            assert!(section.contains(part), "{format}: section lacks {part}");
        }
        // A source reference is a P, A or U followed by a digit, for example P110 or U090.
        let sourced = section
            .as_bytes()
            .windows(2)
            .any(|pair| matches!(pair[0], b'P' | b'A' | b'U') && pair[1].is_ascii_digit());
        assert!(sourced, "{format}: section lacks a source reference");
    }
}

#[test]
fn text_width_follows_the_documented_advance() {
    assert_eq!(text_width("", 1), 0);
    assert_eq!(text_width("1", 1), 5);
    assert_eq!(text_width("#1 0.00s", 1), 47);
    assert_eq!(text_width("#1 0.00s", 2), 94);
    assert_eq!(text_width("[1]", 1), 17);
    assert_eq!(text_width("[12]", 1), 23);
}

#[test]
fn frame_edges_accept_the_documented_8192_maximum_and_reject_zero_or_8193() {
    let wide = vec![7u8; 8192 * 4];
    let tall = vec![7u8; 8192 * 4];
    for (width, height, pixels) in [(8192, 1, &wide), (1, 8192, &tall)] {
        let frames = [FrameView {
            width,
            height,
            pixels,
            captured_us: 0,
            sequence: 0,
        }];
        let image = encode(&EncodeRequest {
            frames: &frames,
            format: Encoding::Raw,
            params: EncodeParams::default(),
            events: &[],
        })
        .unwrap();
        assert_eq!((image.width, image.height), (width, height));
        assert_eq!(image.pixels.as_slice(), pixels.as_slice());
    }
    let over_wide = vec![0u8; 8193 * 4];
    let over_tall = vec![0u8; 8193 * 4];
    let zero_high = Vec::new();
    for (width, height, pixels) in [
        (8193, 1, &over_wide),
        (1, 8193, &over_tall),
        (8, 0, &zero_high),
    ] {
        let frames = [FrameView {
            width,
            height,
            pixels,
            captured_us: 0,
            sequence: 0,
        }];
        let result = encode(&EncodeRequest {
            frames: &frames,
            format: Encoding::Raw,
            params: EncodeParams::default(),
            events: &[],
        });
        assert!(
            matches!(result, Err(EncodeError::InvalidFrame { index: 0, .. })),
            "{width}x{height} must be rejected: {result:?}"
        );
    }
}
