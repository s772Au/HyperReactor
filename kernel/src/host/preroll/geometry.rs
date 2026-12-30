//! Pure geometry, ready-key and feed-specification rules for pre-roll.
//!
//! These helpers turn device-reported rectangles and ratios into the physical
//! regions a feed expects. They own no timeline, thread or encoder state;
//! `super::PreRoll` keeps that state and re-exports the public paths
//! (`BlockRequest`, `FrameGeometry`, `media_feed`, `key_of`).

use super::{FeedSnapshot, PreparedBlock};
use crate::{
    Handle,
    adapter::{self, ImageGeometry, Scale as AdapterScale},
    contract::config::{FeedSpec as ContractFeed, FeedWindow as ContractWindow},
    host::scene::SceneState,
    media::{
        encode::Encoding,
        ready::{Dpr, Geometry, ReadyKey, Region, frame_generation},
        timeline::{self, Format, Scale, Window},
    },
    roi::Roi,
};
use std::str::FromStr;
use std::sync::Arc;

/// Which prepared block a round is looking for.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockRequest {
    pub trigger: Handle,
    /// Configuration version of the round.
    pub version: u64,
    pub deadline_us: u64,
    pub feed_id: String,
    /// Geometry the round expects; `None` accepts any.
    pub geometry: Option<Roi>,
    /// Whether a block whose frames carry no device-reported geometry may be
    /// delivered. A round that has to know what its frames cover leaves this
    /// `false`.
    pub allow_unknown_geometry: bool,
}

/// What the device reported about one stored frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameGeometry {
    /// Physical-pixel region the frame covers, derived from the report.
    pub region: Roi,
    /// Device pixel of the viewport the frame starts at.
    pub origin_dev: (i32, i32),
    /// Scale the frame was captured at.
    pub scale: AdapterScale,
    /// Device pixel ratio of the viewport at capture time.
    pub dpr: f64,
    /// Size of the frame in image pixels.
    pub size: (u32, u32),
    /// Size of the viewport in CSS pixels at capture time.
    pub viewport: (u32, u32),
    /// The region that was requested, in viewport CSS pixels.
    pub requested: adapter::Rect,
}

impl FrameGeometry {
    /// The physical-pixel region a report describes: the frame starts at the
    /// device pixel it names and is as many device pixels wide as its image
    /// pixels cover — one each at device scale, `dpr` each at CSS scale.
    /// `None` when the report cannot be turned into a region.
    pub(super) fn of(geometry: &ImageGeometry) -> Option<Self> {
        let (width, height) = match geometry.scale() {
            AdapterScale::Device => (geometry.width(), geometry.height()),
            AdapterScale::Css => (
                physical(geometry.width(), geometry.dpr())?,
                physical(geometry.height(), geometry.dpr())?,
            ),
        };
        let (x, y) = geometry.origin_dev();
        Some(Self {
            region: Roi::new(x, y, width, height)?,
            origin_dev: (x, y),
            scale: geometry.scale(),
            dpr: geometry.dpr(),
            size: (geometry.width(), geometry.height()),
            viewport: (geometry.viewport_w(), geometry.viewport_h()),
            requested: geometry.roi(),
        })
    }

    /// The geometry in the coordinate-conversion form the adapter exposes.
    /// Used to map a viewport CSS input event to a pixel of this frame, and
    /// to decide whether the frame shows that event at all.
    pub(super) fn image_geometry(&self) -> Option<ImageGeometry> {
        ImageGeometry::new(
            self.requested,
            self.origin_dev.0,
            self.origin_dev.1,
            self.scale,
            self.dpr,
            self.size.0,
            self.size.1,
            self.viewport.0,
            self.viewport.1,
        )
        .ok()
    }
}

/// An encoding name the media module does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownEncoding(pub String);

impl std::fmt::Display for UnknownEncoding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown encoding format {:?}", self.0)
    }
}

impl std::error::Error for UnknownEncoding {}

/// The one place a ready key is built. `report` is what the device reported
/// about the first frame of the block; `format` is one name of the block's
/// formats; `quality` is the value passed to `encode_jpeg`.
#[allow(clippy::too_many_arguments)]
pub(super) fn key_of_parts(
    trigger: Handle,
    version: u64,
    feed_id: &str,
    ids: &[u64],
    report: &FrameGeometry,
    format: &str,
    quality: u8,
    scene: u64,
    interaction: u64,
) -> Option<ReadyKey> {
    Some(ReadyKey {
        trigger,
        version,
        feed_id: Arc::from(feed_id),
        frame_generation: frame_generation(ids),
        geometry: ready_geometry(report)?,
        format: Format::from_str(format).ok()?,
        quality,
        scene,
        interaction,
    })
}

/// The geometry part of a ready key, from what the device reported.
pub(super) fn ready_geometry(report: &FrameGeometry) -> Option<Geometry> {
    Some(Geometry::new(
        Region::from(report.region),
        report.origin_dev,
        match report.scale {
            AdapterScale::Device => Scale::Device,
            AdapterScale::Css => Scale::Css,
        },
        Dpr::new(report.dpr)?,
        report.size,
    ))
}

/// The ready geometry of a feed that now expects `expected`: the device's own
/// report with the region the feed asks for. Used to drop ready blocks of a
/// feed whose region no longer matches what a round expects.
pub(super) fn expected_ready_geometry(report: &FrameGeometry, expected: Roi) -> Option<Geometry> {
    Some(Geometry::new(
        Region::from(expected),
        report.origin_dev,
        match report.scale {
            AdapterScale::Device => Scale::Device,
            AdapterScale::Css => Scale::Css,
        },
        Dpr::new(report.dpr)?,
        report.size,
    ))
}

/// The key of one image of a prepared block, from the block itself. The caller
/// passes the same `quality` that was used to encode the block (`block.quality`,
/// the declared capture-feed quality), never the device's request quality.
pub fn key_of(
    block: &PreparedBlock,
    report: &FrameGeometry,
    format: &str,
    quality: u8,
) -> Option<ReadyKey> {
    key_of_parts(
        block.trigger,
        block.version,
        &block.feed_id,
        &block.frames,
        report,
        format,
        quality,
        block.scene_generation,
        // Only a glyph image depends on events. Raw and the other formats of
        // a mixed block keep fingerprint 0 and their ready cache untouched.
        if format == Encoding::Glyph.name() {
            block.interaction
        } else {
            0
        },
    )
}

pub(super) fn step_us(fps: f64) -> u64 {
    if !fps.is_finite() || fps <= 0.0 {
        return 1;
    }
    let step = (1_000_000.0 / fps).round();
    if step >= 1.0 { step as u64 } else { 1 }
}

/// Sampling period of a continuous feed stream. Rate-carrying windows use
/// their own rate; latest and at_ms have none, so they use a fixed 100 Hz
/// stream (a frame every 10 ms), fine enough for a fresh latest frame when a
/// round is scheduled late.
const LIVE_STEP_US: u64 = 10_000;

pub(super) fn live_step(feed: &ContractFeed) -> u64 {
    match &feed.window {
        ContractWindow {
            fps: Some(fps),
            range_ms: Some(_),
            ..
        }
        | ContractWindow {
            fps: Some(fps),
            preroll_ms: Some(_),
            ..
        } => step_us(*fps),
        _ => LIVE_STEP_US,
    }
}

/// The physical-pixel region a feed of a configuration covers.
pub(crate) fn feed_geometry(feed: &ContractFeed) -> Option<Roi> {
    let roi = feed.roi?;
    Roi::new(roi.x, roi.y, roi.w, roi.h)
}

pub(super) fn adapter_scale(feed: &ContractFeed) -> AdapterScale {
    match feed.scale {
        crate::contract::config::Scale::Css => AdapterScale::Css,
        crate::contract::config::Scale::Device => AdapterScale::Device,
    }
}

/// The contract feed as the timeline reads it. An encoding name the media
/// module does not know is an error, never a format that is dropped without a
/// word.
pub fn media_feed(feed: &ContractFeed) -> Result<timeline::FeedSpec, UnknownEncoding> {
    let window = match &feed.window {
        ContractWindow {
            latest: Some(latest),
            ..
        } => Window::Latest {
            count: latest.count,
            max_age_ms: latest.max_age_ms,
        },
        ContractWindow {
            at_ms: Some(at_ms), ..
        } => Window::AtMs { at_ms: *at_ms },
        ContractWindow {
            range_ms: Some(range_ms),
            fps: Some(fps),
            ..
        } => Window::RangeMs {
            range_ms: *range_ms,
            fps: *fps,
        },
        ContractWindow {
            preroll_ms: Some(preroll_ms),
            fps: Some(fps),
            ..
        } => Window::PrerollMs {
            preroll_ms: *preroll_ms,
            fps: *fps,
        },
        _ => Window::Latest {
            count: 1,
            max_age_ms: 1_000,
        },
    };
    let mut formats = Vec::with_capacity(feed.formats.len());
    for name in &feed.formats {
        formats.push(
            name.parse::<Format>()
                .map_err(|_| UnknownEncoding(name.clone()))?,
        );
    }
    Ok(timeline::FeedSpec {
        id: feed.id.to_string(),
        roi: feed_geometry(feed),
        scale: match feed.scale {
            crate::contract::config::Scale::Css => Scale::Css,
            crate::contract::config::Scale::Device => Scale::Device,
        },
        window,
        formats,
        quality: feed.quality,
        detail: match feed.detail {
            crate::contract::config::Detail::Low => timeline::Detail::Low,
            crate::contract::config::Detail::High => timeline::Detail::High,
        },
        max_frames: (feed.max_frames > 0).then_some(feed.max_frames),
        max_bytes: (feed.max_bytes > 0).then_some(feed.max_bytes),
    })
}

/// The specification a planned block is sampled with: the feed of the version
/// the block was planned under, with the region its captures are requested for.
pub(super) fn snapshot_of(
    feed: &ContractFeed,
    version: u64,
    viewport: Roi,
) -> Result<FeedSnapshot, UnknownEncoding> {
    let mut spec = media_feed(feed)?;
    let requested = spec.roi.or(Some(viewport));
    spec.roi = requested;
    let mut encodings = Vec::with_capacity(spec.formats.len());
    for format in &spec.formats {
        encodings.push(
            Encoding::parse(format.as_str())
                .map_err(|_| UnknownEncoding(format.as_str().to_owned()))?,
        );
    }
    Ok(FeedSnapshot {
        version,
        requested,
        spec,
        encodings,
    })
}

/// Pair the outgoing CSS rectangle with the physical region expected after
/// the device snaps it to the pixel grid the way
/// `docs/COORDINATES.md` section 2 describes (`origin_dev = round(x·k)`, the
/// frame as wide as the rectangle covers), with `k = dpr` at device scale and
/// `k = 1` at CSS scale. `requested` is the physical-pixel region of the feed,
/// or the viewport when the feed has none.
pub(super) fn capture_region(
    requested: Option<Roi>,
    scale: AdapterScale,
    scene: &SceneState,
) -> Option<(Option<adapter::Rect>, Roi)> {
    let dpr = scene.dpr();
    let rect = match requested {
        Some(roi) => scene.css_rect(roi)?,
        None => {
            let viewport = scene.viewport?;
            adapter::Rect {
                x: 0,
                y: 0,
                width: viewport.w,
                height: viewport.h,
            }
        }
    };
    Some((requested.map(|_| rect), expected_of_rect(rect, scale, dpr)?))
}

// Only an omitted request is unconstrained. A named region that does not
// convert to CSS must not turn into the wildcard accepted by snapped(None).
pub(super) fn matches_requested(
    requested: Option<Roi>,
    dpr: f64,
    scale: AdapterScale,
    reported: Roi,
    viewport: Option<(u32, u32)>,
) -> bool {
    requested.is_none()
        || expected_of(requested, dpr, scale, viewport)
            .is_some_and(|region| snapped(Some(region), reported))
}

/// The same, for a region a reader names after the fact: it is turned into the
/// CSS rectangle the host would have sent at that ratio and scale.
fn expected_of(
    requested: Option<Roi>,
    dpr: f64,
    scale: AdapterScale,
    viewport: Option<(u32, u32)>,
) -> Option<Roi> {
    let rect = crate::host::scene::css_rect_at(requested?, dpr, viewport)?;
    expected_of_rect(rect, scale, dpr)
}

fn expected_of_rect(rect: adapter::Rect, scale: AdapterScale, dpr: f64) -> Option<Roi> {
    match scale {
        AdapterScale::Device => {
            let x0 = round_half_up(f64::from(rect.x) * dpr)?;
            let y0 = round_half_up(f64::from(rect.y) * dpr)?;
            let x1 = round_half_up((f64::from(rect.x) + f64::from(rect.width)) * dpr)?;
            let y1 = round_half_up((f64::from(rect.y) + f64::from(rect.height)) * dpr)?;
            Roi::new(to_i32(x0)?, to_i32(y0)?, to_u32(x1 - x0)?, to_u32(y1 - y0)?)
        }
        // One image pixel is one CSS pixel, which is `dpr` device pixels.
        AdapterScale::Css => Roi::new(
            rect.x,
            rect.y,
            physical(rect.width, dpr)?,
            physical(rect.height, dpr)?,
        ),
    }
}

/// `Math.round`: a half goes up.
fn round_half_up(value: f64) -> Option<f64> {
    let rounded = (value + 0.5).floor();
    rounded.is_finite().then_some(rounded)
}

fn to_i32(value: f64) -> Option<i32> {
    (value.is_finite() && value >= f64::from(i32::MIN) && value <= f64::from(i32::MAX))
        .then_some(value as i32)
}

fn to_u32(value: f64) -> Option<u32> {
    (value.is_finite() && value >= 0.0 && value <= f64::from(u32::MAX)).then_some(value as u32)
}

/// Whether `reported` is the `expected` region as the adapter contract lets a
/// device snap it (`docs/COORDINATES.md` section 2): the frame starts at most
/// one device pixel before or after the expected start and ends at most one
/// device pixel before or after the expected end. Anything else is another
/// region.
pub(super) fn snapped(expected: Option<Roi>, reported: Roi) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    let axis = |start: i64, len: i64, other_start: i64, other_len: i64| {
        let end = start + len;
        let other_end = other_start + other_len;
        other_start.abs_diff(start) <= 1 && other_end.abs_diff(end) <= 1
    };
    let (ex, ey) = origin_of(expected);
    let (ew, eh) = expected.dimensions();
    let (ox, oy) = origin_of(reported);
    let (ow, oh) = reported.dimensions();
    axis(ex, i64::from(ew), ox, i64::from(ow)) && axis(ey, i64::from(eh), oy, i64::from(oh))
}

/// Whether a region is the reserved label of an unknown-geometry bucket. No
/// device can report it: `ImageGeometry` refuses a negative device origin.
pub(super) fn is_reserved(region: Roi) -> bool {
    origin_of(region).1 == i64::from(i32::MIN)
}

fn origin_of(roi: Roi) -> (i64, i64) {
    roi.desktop(0, 0)
        .map_or((0, 0), |(x, y)| (i64::from(x), i64::from(y)))
}

pub(super) fn rect_of(roi: Roi) -> [i64; 4] {
    let (x, y) = origin_of(roi);
    let (w, h) = roi.dimensions();
    [x, y, i64::from(w), i64::from(h)]
}

/// How many device pixels `pixels` image pixels cover at CSS scale.
pub(super) fn physical(pixels: u32, dpr: f64) -> Option<u32> {
    let scaled = (f64::from(pixels) * dpr).round();
    (scaled.is_finite() && scaled >= 1.0 && scaled <= f64::from(i32::MAX)).then_some(scaled as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::config::{Detail, LatestWindow, Roi as ConfigRoi, Scale as ConfigScale};

    fn roi(x: i32, y: i32, w: u32, h: u32) -> Roi {
        Roi::new(x, y, w, h).expect("a valid ROI")
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> adapter::Rect {
        adapter::Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn window_feed(window: ContractWindow, formats: &[&str]) -> ContractFeed {
        ContractFeed {
            id: 7,
            roi: Some(ConfigRoi {
                x: 1,
                y: 2,
                w: 30,
                h: 20,
            }),
            scale: ConfigScale::Css,
            window,
            formats: formats.iter().map(|name| (*name).to_owned()).collect(),
            quality: 77,
            detail: Detail::Low,
            max_frames: 0,
            max_bytes: 0,
        }
    }

    #[test]
    fn the_expected_region_follows_the_css_rectangle_the_host_sends() {
        let region = Roi::new(0, 0, 362, 362).expect("a region");
        // dpr 1.5 at device scale: 362 device pixels are 241 CSS pixels, which
        // the device grid turns back into 362.
        let expected = expected_of(Some(region), 1.5, AdapterScale::Device, None);
        assert_eq!(expected, Some(region));
        // One device pixel of snapping is the same region.
        assert!(snapped(
            expected,
            Roi::new(0, 0, 363, 361).expect("a region")
        ));
        // A frame that stops four device pixels short is another region.
        assert!(!snapped(
            expected,
            Roi::new(0, 0, 358, 362).expect("a region")
        ));
        // At CSS scale one image pixel is `dpr` device pixels.
        let css = expected_of(Some(region), 1.5, AdapterScale::Css, None);
        assert_eq!(css, Some(region));
        // A region nobody asked for has no expectation.
        assert_eq!(expected_of(None, 1.5, AdapterScale::Device, None), None);
        assert!(snapped(None, region));
    }

    #[test]
    fn edge_captures_and_reads_use_the_same_viewport() {
        use crate::host::scene::Viewport;

        for (dpr, w, h, pw, ph) in [
            (1.25, 62, 46, 78, 58),
            (1.5, 63, 47, 95, 71),
            (2.0, 64, 48, 128, 96),
        ] {
            let mut scene = SceneState::new();
            scene.viewport = Some(Viewport { w, h, dpr });
            let requested = Some(roi(1, 1, pw - 1, ph - 1));
            let wire = rect(1, 1, w - 1, h - 1);
            for scale in [AdapterScale::Device, AdapterScale::Css] {
                let (sent, reported) = capture_region(requested, scale, &scene).unwrap();
                assert_eq!(sent, Some(wire));
                let viewport = Some((w, h));
                assert!(matches_requested(requested, dpr, scale, reported, viewport));
                let (x, y) = reported.desktop(0, 0).unwrap();
                let (rw, rh) = reported.dimensions();
                let near = roi(x, y, rw - 1, rh);
                let other = roi(x, y, rw - 2, rh);
                assert!(matches_requested(requested, dpr, scale, near, viewport));
                assert!(!matches_requested(requested, dpr, scale, other, viewport));
            }
        }
    }

    #[test]
    fn rounded_origin_on_the_far_edge_cannot_become_a_full_capture() {
        use crate::host::scene::Viewport;

        let mut scene = SceneState::new();
        scene.viewport = Some(Viewport {
            w: 64,
            h: 48,
            dpr: 2.0,
        });
        let full = roi(0, 0, 128, 96);
        for requested in [roi(127, 0, 1, 96), roi(0, 95, 128, 1)] {
            let scale = AdapterScale::Device;
            assert_eq!(capture_region(Some(requested), scale, &scene), None);
            assert!(!matches_requested(
                Some(requested),
                2.0,
                scale,
                full,
                Some((64, 48))
            ));
        }
        assert_eq!(
            capture_region(None, AdapterScale::Device, &scene),
            Some((None, full))
        );
        assert_eq!(scene.css_rect(roi(1, 1, 15, 15)), Some(rect(1, 1, 8, 8)));
        // A region already crossing an edge must not be silently clipped.
        assert_eq!(scene.css_rect(roi(1, 1, 129, 15)), Some(rect(1, 1, 65, 8)));
    }

    #[test]
    fn fractional_dprs_keep_device_grid_and_css_scale_snapping() {
        let viewport = rect(0, 0, 64, 48);
        for (dpr, expected) in [
            (0.5, roi(0, 0, 32, 24)),
            (1.0, roi(0, 0, 64, 48)),
            (1.25, roi(0, 0, 80, 60)),
            (1.5, roi(0, 0, 96, 72)),
            (2.0, roi(0, 0, 128, 96)),
        ] {
            assert_eq!(
                expected_of_rect(viewport, AdapterScale::Device, dpr),
                Some(expected),
                "device scale at dpr {dpr}"
            );
            assert_eq!(
                expected_of_rect(viewport, AdapterScale::Css, dpr),
                Some(expected),
                "CSS scale at dpr {dpr}"
            );
        }
        // A fractional origin rounds each edge half-up on the device grid;
        // CSS scale keeps the CSS origin and scales the size separately.
        let offset = rect(2, 1, 3, 2);
        assert_eq!(
            expected_of_rect(offset, AdapterScale::Device, 1.25),
            Some(roi(3, 1, 3, 3))
        );
        assert_eq!(
            expected_of_rect(offset, AdapterScale::Css, 1.25),
            Some(roi(2, 1, 4, 3))
        );
        // Half-up ties differ from ties-to-even: 2.5 -> 3, 0.5 -> 1.
        assert_eq!(
            expected_of_rect(rect(1, 1, 1, 1), AdapterScale::Device, 1.5),
            Some(roi(2, 2, 1, 1))
        );
        assert_eq!(physical(1, 0.5), Some(1));
        assert_eq!(physical(3, 0.5), Some(2));
        assert_eq!(physical(5, 0.5), Some(3));
    }

    #[test]
    fn rounding_helpers_reject_non_finite_and_out_of_range_values() {
        assert_eq!(round_half_up(0.5), Some(1.0));
        assert_eq!(round_half_up(1.5), Some(2.0));
        assert_eq!(round_half_up(2.5), Some(3.0));
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(round_half_up(bad), None);
            assert_eq!(to_i32(bad), None);
            assert_eq!(to_u32(bad), None);
            assert_eq!(physical(1, bad), None);
            assert_eq!(
                expected_of_rect(rect(0, 0, 8, 8), AdapterScale::Device, bad),
                None
            );
            assert_eq!(
                expected_of_rect(rect(0, 0, 8, 8), AdapterScale::Css, bad),
                None
            );
            assert_eq!(
                expected_of(Some(roi(0, 0, 8, 8)), bad, AdapterScale::Device, None),
                None
            );
        }
        assert_eq!(to_i32(f64::from(i32::MAX)), Some(i32::MAX));
        assert_eq!(to_i32(f64::from(i32::MAX) + 1.0), None);
        assert_eq!(to_u32(-1.0), None);
        assert_eq!(to_u32(f64::from(u32::MAX)), Some(u32::MAX));
        assert_eq!(to_u32(f64::from(u32::MAX) + 1.0), None);
        assert_eq!(physical(0, 1.0), None);
        assert_eq!(physical(1, 0.0), None);
        assert_eq!(physical(u32::MAX, 2.0), None);
    }

    #[test]
    fn snapped_accepts_one_device_pixel_on_each_edge_only() {
        let expected = roi(10, 20, 100, 50);
        assert!(snapped(Some(expected), roi(11, 21, 100, 50)));
        assert!(snapped(Some(expected), roi(9, 19, 102, 52)));
        assert!(snapped(Some(expected), roi(11, 21, 98, 48)));
        assert!(!snapped(Some(expected), roi(12, 20, 100, 50)));
        assert!(!snapped(Some(expected), roi(10, 20, 102, 50)));
        assert!(!snapped(Some(expected), roi(9, 19, 99, 50)));
        assert!(snapped(None, expected));
    }

    #[test]
    fn feed_windows_choose_latest_then_at_range_preroll_then_default() {
        let latest = LatestWindow {
            count: 4,
            max_age_ms: 250,
        };
        let all = ContractWindow {
            latest: Some(latest),
            at_ms: Some(-50),
            range_ms: Some([-200, 0]),
            fps: Some(25.0),
            preroll_ms: Some(300),
        };
        let window = |window| {
            media_feed(&window_feed(window, &["raw"]))
                .expect("a known feed")
                .window
        };
        assert_eq!(
            window(all.clone()),
            Window::Latest {
                count: 4,
                max_age_ms: 250
            }
        );
        assert_eq!(
            window(ContractWindow {
                latest: None,
                ..all.clone()
            }),
            Window::AtMs { at_ms: -50 }
        );
        assert_eq!(
            window(ContractWindow {
                latest: None,
                at_ms: None,
                ..all.clone()
            }),
            Window::RangeMs {
                range_ms: [-200, 0],
                fps: 25.0
            }
        );
        assert_eq!(
            window(ContractWindow {
                latest: None,
                at_ms: None,
                range_ms: None,
                ..all.clone()
            }),
            Window::PrerollMs {
                preroll_ms: 300,
                fps: 25.0
            }
        );
        assert_eq!(
            window(ContractWindow {
                latest: None,
                at_ms: None,
                fps: None,
                ..all.clone()
            }),
            Window::Latest {
                count: 1,
                max_age_ms: 1_000
            }
        );
        assert_eq!(
            window(ContractWindow {
                latest: None,
                range_ms: Some([0, 100]),
                fps: None,
                preroll_ms: None,
                ..all.clone()
            }),
            Window::AtMs { at_ms: -50 }
        );
        assert_eq!(
            window(ContractWindow::default()),
            Window::Latest {
                count: 1,
                max_age_ms: 1_000
            }
        );
        let mapped = media_feed(&window_feed(all, &["raw", "flow"])).expect("a known feed");
        assert_eq!(mapped.id, "7");
        assert_eq!(mapped.roi, Some(roi(1, 2, 30, 20)));
        assert_eq!(mapped.scale, Scale::Css);
        assert_eq!(mapped.formats, vec![Format::Raw, Format::Flow]);
        assert_eq!(mapped.quality, 77);
        assert_eq!(mapped.detail, timeline::Detail::Low);
        assert_eq!(mapped.max_frames, None);
        assert_eq!(mapped.max_bytes, None);
    }

    #[test]
    fn unknown_encoding_names_the_offending_format_without_dropping_it() {
        let feed = window_feed(ContractWindow::default(), &["raw", "jpeg", "flow"]);
        let error = media_feed(&feed).expect_err("an unknown encoding");
        assert_eq!(error, UnknownEncoding("jpeg".to_owned()));
        assert_eq!(error.to_string(), "unknown encoding format \"jpeg\"");
        let later = window_feed(ContractWindow::default(), &["raw", "flow", "nope"]);
        assert_eq!(media_feed(&later).unwrap_err().0, "nope");
    }

    #[test]
    fn feed_rate_floors_steps_and_falls_back_for_static_windows() {
        assert_eq!(step_us(10.0), 100_000);
        assert_eq!(step_us(0.0), 1);
        assert_eq!(step_us(-1.0), 1);
        assert_eq!(step_us(f64::NAN), 1);
        assert_eq!(step_us(f64::INFINITY), 1);
        assert_eq!(step_us(2_000_000.0), 1);
        let feed = |window| ContractFeed {
            window,
            ..ContractFeed::default()
        };
        let latest = ContractWindow {
            latest: Some(LatestWindow::default()),
            ..ContractWindow::default()
        };
        assert_eq!(live_step(&feed(latest)), LIVE_STEP_US);
        assert_eq!(
            live_step(&feed(ContractWindow {
                at_ms: Some(-1),
                ..ContractWindow::default()
            })),
            LIVE_STEP_US
        );
        assert_eq!(
            live_step(&feed(ContractWindow {
                range_ms: Some([-10, 0]),
                fps: Some(25.0),
                ..ContractWindow::default()
            })),
            40_000
        );
        assert_eq!(
            live_step(&feed(ContractWindow {
                preroll_ms: Some(100),
                fps: Some(20.0),
                ..ContractWindow::default()
            })),
            50_000
        );
        assert_eq!(
            live_step(&feed(ContractWindow {
                range_ms: Some([-10, 0]),
                fps: None,
                ..ContractWindow::default()
            })),
            LIVE_STEP_US
        );
        assert_eq!(
            live_step(&feed(ContractWindow {
                preroll_ms: Some(100),
                fps: None,
                ..ContractWindow::default()
            })),
            LIVE_STEP_US
        );
    }
}
