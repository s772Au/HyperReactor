//! The coordinate contract of a captured frame: image pixels, the geometry
//! of the capture and the viewport CSS pixels a device action takes.
//!
//! The conversions are exercised through the public API, and a geometry is
//! followed once across the wire with a fake adapter that reports it.
//! Nothing here starts a browser or touches the network.

use hyperreactor_kernel::adapter::*;
use serde_json::json;
use std::time::{Duration, Instant};

/// The viewport every frame in this file was captured from, in CSS pixels.
const VIEWPORT: (u32, u32) = (1280, 720);
const PATIENCE: Duration = Duration::from_secs(30);

/// A frame of the region `roi` (x, y, width, height in CSS pixels) that
/// starts at device pixel `origin_dev` and is `image` pixels wide.
fn frame(
    dpr: f64,
    scale: Scale,
    roi: (i32, i32, u32, u32),
    origin_dev: (i32, i32),
    image: (u32, u32),
) -> ImageGeometry {
    ImageGeometry::new(
        Rect {
            x: roi.0,
            y: roi.1,
            width: roi.2,
            height: roi.3,
        },
        origin_dev.0,
        origin_dev.1,
        scale,
        dpr,
        image.0,
        image.1,
        VIEWPORT.0,
        VIEWPORT.1,
    )
    .expect("a valid geometry")
}

/// One image pixel and the viewport CSS pixel it converts to. Every expected
/// value is worked out by hand from `css = floor((origin_dev + px + 0.5) / k)`:
/// image pixel `px` is device pixel `origin_dev + px` and goes to the CSS
/// pixel that holds its centre.
struct Conversion {
    dpr: f64,
    scale: Scale,
    roi: (i32, i32, u32, u32),
    origin_dev: (i32, i32),
    image: (u32, u32),
    pixel: (f64, f64),
    viewport: (i32, i32),
}

// The tables are kept one row per line so that every expected value can be
// checked by hand against the formula.
#[rustfmt::skip]
const CONVERSIONS: &[Conversion] = &[
    // dpr 1, whole viewport: one image pixel is one CSS pixel.
    Conversion { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (640.0, 360.0), viewport: (640, 360) },
    Conversion { dpr: 1.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (1279.0, 719.0), viewport: (1279, 719) },
    // dpr 1, a region at 780,100: the device origin is the CSS origin.
    Conversion { dpr: 1.0, scale: Scale::Css, roi: (780, 100, 240, 360), origin_dev: (780, 100), image: (240, 360), pixel: (60.0, 40.0), viewport: (840, 140) },
    Conversion { dpr: 1.0, scale: Scale::Device, roi: (780, 100, 240, 360), origin_dev: (780, 100), image: (240, 360), pixel: (160.0, 320.0), viewport: (940, 420) },
    // dpr 1.5, whole viewport, device scale: 1920x1080 image pixels.
    // (1260 + 0.5) / 1.5 = 840.333, (210 + 0.5) / 1.5 = 140.333.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1920, 1080), pixel: (1260.0, 210.0), viewport: (840, 140) },
    // 1.5 / 1.5 = 1 and 2.5 / 1.5 = 1.667 both lie in CSS pixel 1.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1920, 1080), pixel: (1.0, 2.0), viewport: (1, 1) },
    // 3.5 / 1.5 = 2.333 and 4.5 / 1.5 = 3.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1920, 1080), pixel: (3.0, 4.0), viewport: (2, 3) },
    // dpr 1.5, a region at 780,100: starts at device pixel 1170,150, 360x540.
    // (1170 + 90 + 0.5) / 1.5 = 840.333, (150 + 60 + 0.5) / 1.5 = 140.333.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (780, 100, 240, 360), origin_dev: (1170, 150), image: (360, 540), pixel: (90.0, 60.0), viewport: (840, 140) },
    // (1170 + 240 + 0.5) / 1.5 = 940.333, (150 + 480 + 0.5) / 1.5 = 420.333.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (780, 100, 240, 360), origin_dev: (1170, 150), image: (360, 540), pixel: (240.0, 480.0), viewport: (940, 420) },
    // dpr 1.5, the same region at CSS scale.
    Conversion { dpr: 1.5, scale: Scale::Css, roi: (780, 100, 240, 360), origin_dev: (780, 100), image: (240, 360), pixel: (60.0, 40.0), viewport: (840, 140) },
    // dpr 1.5, an odd region: roi 781,361 241x241 starts at device pixel
    // 1172,542 and is 362x362.
    // (1172 + 0.5) / 1.5 = 781.667, (542 + 0.5) / 1.5 = 361.667.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), pixel: (0.0, 0.0), viewport: (781, 361) },
    // (1172 + 238 + 0.5) / 1.5 = 940.333, (542 + 88 + 0.5) / 1.5 = 420.333.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), pixel: (238.0, 88.0), viewport: (940, 420) },
    // (1172 + 360 + 0.5) / 1.5 = 1021.667, (542 + 360 + 0.5) / 1.5 = 601.667:
    // the last pixel inside the roi, which ends at 1022,602.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), pixel: (360.0, 360.0), viewport: (1021, 601) },
    // The last pixel: 1022.333 and 602.333, one CSS pixel past the roi and
    // still inside the viewport.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), pixel: (361.0, 361.0), viewport: (1022, 602) },
    // dpr 2, whole viewport, device scale: 2560x1440.
    // (1680 + 0.5) / 2 = 840.25, (280 + 0.5) / 2 = 140.25.
    Conversion { dpr: 2.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (2560, 1440), pixel: (1680.0, 280.0), viewport: (840, 140) },
    // 1.5 / 2 = 0.75 and 5.5 / 2 = 2.75.
    Conversion { dpr: 2.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (2560, 1440), pixel: (1.0, 5.0), viewport: (0, 2) },
    // 2558.5 / 2 = 1279.25 and 2559.5 / 2 = 1279.75 both lie in CSS pixel 1279.
    Conversion { dpr: 2.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (2560, 1440), pixel: (2558.0, 1438.0), viewport: (1279, 719) },
    Conversion { dpr: 2.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (2560, 1440), pixel: (2559.0, 1439.0), viewport: (1279, 719) },
    // dpr 2, a region at 780,100: starts at device pixel 1560,200, 480x720.
    // (1560 + 120 + 0.5) / 2 = 840.25, (200 + 80 + 0.5) / 2 = 140.25.
    Conversion { dpr: 2.0, scale: Scale::Device, roi: (780, 100, 240, 360), origin_dev: (1560, 200), image: (480, 720), pixel: (120.0, 80.0), viewport: (840, 140) },
    // (1560 + 320 + 0.5) / 2 = 940.25, (200 + 640 + 0.5) / 2 = 420.25.
    Conversion { dpr: 2.0, scale: Scale::Device, roi: (780, 100, 240, 360), origin_dev: (1560, 200), image: (480, 720), pixel: (320.0, 640.0), viewport: (940, 420) },
    // dpr 2, the same region at CSS scale.
    Conversion { dpr: 2.0, scale: Scale::Css, roi: (780, 100, 240, 360), origin_dev: (780, 100), image: (240, 360), pixel: (60.0, 40.0), viewport: (840, 140) },
    // A coordinate with a fractional part names the pixel it lies in.
    Conversion { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (0.5, 1.5), viewport: (0, 1) },
    Conversion { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (1279.75, 719.5), viewport: (1279, 719) },
    // The last row and column of a whole-viewport frame at dpr 1.5:
    // 1919.5 / 1.5 = 1279.667, 1079.5 / 1.5 = 719.667.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1920, 1080), pixel: (1919.0, 1079.0), viewport: (1279, 719) },
    // A region that ends at the right edge: (1559 + 361 + 0.5) / 1.5 = 1280.333
    // is past the last column and is kept at 1279; 14.5 / 1.5 = 9.667.
    Conversion { dpr: 1.5, scale: Scale::Device, roi: (1039, 0, 241, 10), origin_dev: (1559, 0), image: (362, 15), pixel: (361.0, 14.0), viewport: (1279, 9) },
];

#[test]
fn image_pixels_convert_to_viewport_css_pixels() {
    for case in CONVERSIONS {
        let geometry = frame(case.dpr, case.scale, case.roi, case.origin_dev, case.image);
        assert_eq!(
            geometry.to_viewport(case.pixel.0, case.pixel.1),
            Ok(case.viewport),
            "dpr {}, {:?}, origin {:?}, image {:?}, pixel {:?}",
            case.dpr,
            case.scale,
            case.origin_dev,
            case.image,
            case.pixel
        );
    }
}

/// One viewport point in CSS pixels and the image pixel of the device pixel
/// under it: `image_px = floor(css * k) - origin_dev`, kept inside the image.
struct Projection {
    dpr: f64,
    scale: Scale,
    roi: (i32, i32, u32, u32),
    origin_dev: (i32, i32),
    image: (u32, u32),
    point: (f64, f64),
    pixel: (i32, i32),
}

#[rustfmt::skip]
const PROJECTIONS: &[Projection] = &[
    Projection { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), point: (840.0, 140.0), pixel: (840, 140) },
    // 840 - 780 = 60, 140 - 100 = 40.
    Projection { dpr: 1.0, scale: Scale::Css, roi: (780, 100, 240, 360), origin_dev: (780, 100), image: (240, 360), point: (840.0, 140.0), pixel: (60, 40) },
    // floor(840 * 1.5) - 1170 = 90, floor(140 * 1.5) - 150 = 60.
    Projection { dpr: 1.5, scale: Scale::Device, roi: (780, 100, 240, 360), origin_dev: (1170, 150), image: (360, 540), point: (840.0, 140.0), pixel: (90, 60) },
    // floor(940 * 1.5) - 1170 = 240, floor(420 * 1.5) - 150 = 480.
    Projection { dpr: 1.5, scale: Scale::Device, roi: (780, 100, 240, 360), origin_dev: (1170, 150), image: (360, 540), point: (940.0, 420.0), pixel: (240, 480) },
    // floor(781 * 1.5) = 1171 is left of the frame: kept at its first pixel.
    Projection { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), point: (781.0, 361.0), pixel: (0, 0) },
    // floor(782 * 1.5) - 1172 = 1, floor(362 * 1.5) - 542 = 1.
    Projection { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), point: (782.0, 362.0), pixel: (1, 1) },
    // floor(940 * 1.5) - 1172 = 238, floor(420 * 1.5) - 542 = 88.
    Projection { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), point: (940.0, 420.0), pixel: (238, 88) },
    // floor(1021 * 1.5) - 1172 = 359, floor(601 * 1.5) - 542 = 359.
    Projection { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), point: (1021.0, 601.0), pixel: (359, 359) },
    // floor(1022 * 1.5) - 1172 = 361, floor(602 * 1.5) - 542 = 361.
    Projection { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), point: (1022.0, 602.0), pixel: (361, 361) },
    // A point in the viewport that the frame does not show is kept at the
    // nearest image pixel.
    Projection { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), point: (0.0, 0.0), pixel: (0, 0) },
    Projection { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), point: (1279.0, 719.0), pixel: (361, 361) },
    // 840 * 2 = 1680, 140 * 2 = 280; 840.5 * 2 = 1681.
    Projection { dpr: 2.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (2560, 1440), point: (840.0, 140.0), pixel: (1680, 280) },
    Projection { dpr: 2.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (2560, 1440), point: (840.5, 140.5), pixel: (1681, 281) },
    // 1279 * 2 = 2558, 1279.5 * 2 = 2559, 1279.75 * 2 = 2559.5.
    Projection { dpr: 2.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (2560, 1440), point: (1279.0, 719.0), pixel: (2558, 1438) },
    Projection { dpr: 2.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (2560, 1440), point: (1279.5, 719.5), pixel: (2559, 1439) },
    Projection { dpr: 2.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (2560, 1440), point: (1279.75, 719.75), pixel: (2559, 1439) },
];

#[test]
fn viewport_css_pixels_convert_to_image_pixels() {
    for case in PROJECTIONS {
        let geometry = frame(case.dpr, case.scale, case.roi, case.origin_dev, case.image);
        assert_eq!(
            geometry.from_viewport(case.point.0, case.point.1),
            Ok(case.pixel),
            "dpr {}, {:?}, origin {:?}, image {:?}, point {:?}",
            case.dpr,
            case.scale,
            case.origin_dev,
            case.image,
            case.point
        );
    }
}

/// One image pixel that has no conversion, and why.
struct Refusal {
    dpr: f64,
    scale: Scale,
    roi: (i32, i32, u32, u32),
    origin_dev: (i32, i32),
    image: (u32, u32),
    pixel: (f64, f64),
    error: GeometryError,
}

#[rustfmt::skip]
const REFUSALS: &[Refusal] = &[
    // The image is half-open: its width and its height are already outside.
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (1280.0, 0.0), error: GeometryError::OutsideImage },
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (0.0, 720.0), error: GeometryError::OutsideImage },
    Refusal { dpr: 2.0, scale: Scale::Device, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (2560, 1440), pixel: (2560.0, 1439.0), error: GeometryError::OutsideImage },
    Refusal { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), pixel: (0.0, 362.0), error: GeometryError::OutsideImage },
    // Negative pixels.
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (-1.0, 0.0), error: GeometryError::OutsideImage },
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (0.0, -0.5), error: GeometryError::OutsideImage },
    Refusal { dpr: 1.5, scale: Scale::Device, roi: (781, 361, 241, 241), origin_dev: (1172, 542), image: (362, 362), pixel: (-1.0, -1.0), error: GeometryError::OutsideImage },
    // Values far beyond anything an image could hold.
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (1e18, 0.0), error: GeometryError::OutsideImage },
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (0.0, 1e18), error: GeometryError::OutsideImage },
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (f64::MAX, f64::MAX), error: GeometryError::OutsideImage },
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (-f64::MAX, 0.0), error: GeometryError::OutsideImage },
    // Not numbers at all.
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (f64::NAN, 0.0), error: GeometryError::NotFinite },
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (0.0, f64::INFINITY), error: GeometryError::NotFinite },
    Refusal { dpr: 1.0, scale: Scale::Css, roi: (0, 0, 1280, 720), origin_dev: (0, 0), image: (1280, 720), pixel: (f64::NEG_INFINITY, 0.0), error: GeometryError::NotFinite },
];

#[test]
fn a_pixel_outside_the_image_is_refused() {
    for case in REFUSALS {
        let geometry = frame(case.dpr, case.scale, case.roi, case.origin_dev, case.image);
        assert_eq!(
            geometry.to_viewport(case.pixel.0, case.pixel.1),
            Err(case.error),
            "dpr {}, {:?}, origin {:?}, image {:?}, pixel {:?}",
            case.dpr,
            case.scale,
            case.origin_dev,
            case.image,
            case.pixel
        );
    }
}

#[test]
fn the_last_row_and_column_of_a_frame_are_inside_the_viewport() {
    // Every pixel of the image converts into the viewport, edges included.
    for (dpr, image) in [(1.0, (1280, 720)), (1.5, (1920, 1080)), (2.0, (2560, 1440))] {
        let geometry = frame(dpr, Scale::Device, (0, 0, 1280, 720), (0, 0), image);
        let last = (f64::from(image.0 - 1), f64::from(image.1 - 1));
        assert_eq!(
            geometry.to_viewport(last.0, last.1),
            Ok((1279, 719)),
            "dpr {dpr}"
        );
        // So does a coordinate just short of the first pixel past the edge.
        let beyond = (f64::from(image.0) - 0.001, f64::from(image.1) - 0.001);
        assert_eq!(
            geometry.to_viewport(beyond.0, beyond.1),
            Ok((1279, 719)),
            "dpr {dpr}"
        );
    }
}

#[test]
fn the_viewport_edge_keeps_a_frame_that_reaches_past_it() {
    // A region that ends at the right edge: the frame reaches device pixel
    // 1920, whose centre is at 1280.333, past the last column.
    let right = frame(1.5, Scale::Device, (1039, 0, 241, 10), (1559, 0), (362, 15));
    assert_eq!(right.to_viewport(360.0, 14.0), Ok((1279, 9)));
    assert_eq!(right.to_viewport(361.0, 14.0), Ok((1279, 9)));

    // A viewport whose height is not a whole number of device pixels:
    // 721 * 1.5 = 1081.5, and the frame is 1082 device pixels tall.
    let tall = ImageGeometry::new(
        Rect {
            x: 0,
            y: 0,
            width: 1280,
            height: 721,
        },
        0,
        0,
        Scale::Device,
        1.5,
        1920,
        1082,
        1280,
        721,
    )
    .expect("a valid geometry");
    assert_eq!(tall.to_viewport(0.0, 1080.0), Ok((0, 720)));
    assert_eq!(tall.to_viewport(0.0, 1081.0), Ok((0, 720)));
}

#[test]
fn a_viewport_point_outside_the_viewport_is_refused() {
    let geometry = frame(
        1.5,
        Scale::Device,
        (781, 361, 241, 241),
        (1172, 542),
        (362, 362),
    );
    assert_eq!(
        geometry.from_viewport(-1.0, 361.0),
        Err(GeometryError::OutsideViewport)
    );
    assert_eq!(
        geometry.from_viewport(781.0, -1.0),
        Err(GeometryError::OutsideViewport)
    );
    assert_eq!(
        geometry.from_viewport(1280.0, 361.0),
        Err(GeometryError::OutsideViewport)
    );
    assert_eq!(
        geometry.from_viewport(781.0, 720.0),
        Err(GeometryError::OutsideViewport)
    );
    assert_eq!(
        geometry.from_viewport(1e18, 361.0),
        Err(GeometryError::OutsideViewport)
    );
    assert_eq!(
        geometry.from_viewport(f64::MAX, f64::MAX),
        Err(GeometryError::OutsideViewport)
    );
    assert_eq!(
        geometry.from_viewport(f64::NAN, 361.0),
        Err(GeometryError::NotFinite)
    );
    assert_eq!(
        geometry.from_viewport(781.0, f64::INFINITY),
        Err(GeometryError::NotFinite)
    );
}

#[test]
fn from_viewport_is_not_a_single_valued_inverse() {
    // Two image pixels share the last CSS pixel; from_viewport returns the
    // one under the point.
    let two = frame(2.0, Scale::Device, (0, 0, 1280, 720), (0, 0), (2560, 1440));
    assert_eq!(two.to_viewport(2558.0, 1438.0), Ok((1279, 719)));
    assert_eq!(two.to_viewport(2559.0, 1439.0), Ok((1279, 719)));
    assert_eq!(two.from_viewport(1279.0, 719.0), Ok((2558, 1438)));

    // Whole CSS pixels of an aligned region come back.
    let region = frame(
        1.5,
        Scale::Device,
        (781, 361, 241, 241),
        (1172, 542),
        (362, 362),
    );
    for y in (361..602).step_by(7) {
        for x in (781..1022).step_by(7) {
            let (px, py) = region
                .from_viewport(f64::from(x), f64::from(y))
                .expect("the point is in the viewport");
            assert_eq!(
                region.to_viewport(f64::from(px), f64::from(py)),
                Ok((x, y)),
                "point {x},{y}"
            );
        }
    }

    // A frame can start one device pixel right of the pixel under a CSS
    // point. Then that point is kept at the first image pixel, and the
    // first pixel converts to the next CSS pixel: with a frame that starts
    // at device pixel 860 at dpr 1.1, (860 + 0.5) / 1.1 = 782.27 and
    // (398 + 0.5) / 1.1 = 362.27.
    let shifted = frame(
        1.1,
        Scale::Device,
        (781, 361, 241, 241),
        (860, 398),
        (266, 266),
    );
    assert_eq!(shifted.from_viewport(781.0, 361.0), Ok((0, 0)));
    assert_eq!(shifted.to_viewport(0.0, 0.0), Ok((782, 362)));
}

// ---------------------------------------------------------------- the wire

/// A fake adapter that reports the geometry of every frame it captures.
/// It has a device pixel ratio of 1.5 and a viewport of 1280x720, snaps a
/// clip to the device pixel grid the way Chrome does (nearest, halves up),
/// and answers `eval` with `raw` by sending the line it is given as the reply.
const FAKE: &str = r#"
const readline = require("node:readline");
const lines = readline.createInterface({ input: process.stdin });
const eol = String.fromCharCode(10);
const now = () => Number(process.hrtime.bigint());
const send = (object) => process.stdout.write(JSON.stringify(object) + eol);
const round = (value) => Math.floor(value + 0.5);
lines.on("line", (line) => {
  const text = line.trim();
  if (!text) return;
  const msg = JSON.parse(text);
  if (msg.type === "hello") {
    send({ id: msg.id, type: "hello", clock_ns: now(),
      caps: { device: "geometry", version: "1.0.0", ops: [], formats: ["png"],
              scales: ["css", "device"], events: [] } });
  } else if (msg.type === "capture") {
    const roi = msg.roi ?? { x: 0, y: 0, width: 1280, height: 720 };
    const scale = msg.scale ?? "css";
    const dpr = 1.5;
    const k = scale === "device" ? dpr : 1;
    const origin = { x: round(roi.x * k), y: round(roi.y * k) };
    const width = round(roi.width * k);
    const height = round(roi.height * k);
    send({ id: msg.id, type: "capture",
      frame: { w: width, h: height, format: "png", bytes: Buffer.from("pixels").toString("base64") },
      geometry: { roi, origin_dev: origin, scale, dpr, width, height,
                  viewport: { w: 1280, h: 720 } },
      started_ns: now(), finished_ns: now() });
  } else if (msg.type === "eval" && msg.expr === "raw") {
    const raw = JSON.parse(msg.args[0]);
    raw.id = msg.id;
    send(raw);
  } else if (msg.type === "bye") {
    process.stdout.write(JSON.stringify({ id: msg.id, type: "bye" }) + eol, () => process.exit(0));
  }
});
"#;

fn node() -> String {
    std::env::var("HR_ADAPTER_TEST_NODE").unwrap_or_else(|_| "node".to_owned())
}

fn fake() -> StdioAdapter {
    StdioAdapter::spawn(node(), &["-e", FAKE], 1_000_000).expect("the fake adapter starts")
}

/// Polls until the reply of `ticket` arrives.
fn answer(adapter: &StdioAdapter, ticket: Ticket) -> Response {
    let deadline = Instant::now() + PATIENCE;
    loop {
        for message in adapter.poll() {
            match message {
                DeviceMessage::Response(response) if response.ticket == ticket => {
                    return response;
                }
                _ => {}
            }
        }
        assert!(
            Instant::now() < deadline,
            "the fake adapter did not answer {ticket}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Makes the fake adapter send `line` as the reply to an `eval` request.
fn raw(adapter: &StdioAdapter, line: &str) -> Response {
    let ticket = adapter.send(
        DeviceRequest::Eval {
            expr: "raw".to_owned(),
            args: vec![json!(line)],
        },
        1_000_000,
    );
    answer(adapter, ticket)
}

#[test]
fn a_capture_reply_carries_the_geometry_of_its_frame() {
    let adapter = fake();
    assert_eq!(adapter.caps().device, "geometry");

    // A region of 240x360 CSS pixels at device scale: the frame starts at
    // device pixel 1170,150 and is 360x540 device pixels.
    let ticket = adapter.send(
        DeviceRequest::Capture(CaptureRequest {
            roi: Some(Rect {
                x: 780,
                y: 100,
                width: 240,
                height: 360,
            }),
            scale: Scale::Device,
            format: "png".to_owned(),
            ..CaptureRequest::default()
        }),
        1_000_000,
    );
    let ResponseBody::Capture(reply) = answer(&adapter, ticket).body else {
        panic!("capture body");
    };
    // The fields that were there before are unchanged.
    assert_eq!((reply.frame.w, reply.frame.h), (360, 540));
    assert_eq!(reply.frame.format, "png");
    assert_eq!(reply.frame.bytes, b"pixels");
    assert!(reply.finished_us >= reply.started_us);
    // The geometry comes with the frame, and converts.
    let geometry = reply.geometry.expect("the device reported a geometry");
    assert_eq!(
        geometry,
        ImageGeometry::new(
            Rect {
                x: 780,
                y: 100,
                width: 240,
                height: 360
            },
            1170,
            150,
            Scale::Device,
            1.5,
            360,
            540,
            1280,
            720,
        )
        .unwrap()
    );
    assert_eq!(geometry.factor(), 1.5);
    // (1170 + 240 + 0.5) / 1.5 = 940.333, (150 + 480 + 0.5) / 1.5 = 420.333.
    assert_eq!(geometry.to_viewport(240.0, 480.0), Ok((940, 420)));
    assert_eq!(geometry.from_viewport(940.0, 420.0), Ok((240, 480)));

    // The whole viewport at CSS scale: 1280x720 image pixels, k = 1.
    let ticket = adapter.send(DeviceRequest::Capture(CaptureRequest::default()), 1_000_000);
    let ResponseBody::Capture(reply) = answer(&adapter, ticket).body else {
        panic!("capture body");
    };
    assert_eq!((reply.frame.w, reply.frame.h), (1280, 720));
    let geometry = reply.geometry.expect("the device reported a geometry");
    assert_eq!(
        geometry,
        ImageGeometry::new(
            Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720
            },
            0,
            0,
            Scale::Css,
            1.5,
            1280,
            720,
            1280,
            720,
        )
        .unwrap()
    );
    assert_eq!(geometry.factor(), 1.0);
    assert_eq!(geometry.to_viewport(840.0, 140.0), Ok((840, 140)));

    // A device that does not report a geometry leaves none: the host has
    // nothing to convert with and must not invent one.
    let response = raw(
        &adapter,
        r#"{"type":"capture","frame":{"w":4,"h":3,"format":"png","bytes":"cGl4ZWxz"},"started_ns":1,"finished_ns":2}"#,
    );
    let ResponseBody::Capture(reply) = response.body else {
        panic!("capture body");
    };
    assert_eq!(reply.geometry, None);
    assert_eq!((reply.frame.w, reply.frame.h), (4, 3));

    adapter.shutdown();
}

#[test]
fn a_capture_reply_whose_geometry_does_not_fit_is_refused() {
    let adapter = fake();
    let frame = r#""frame":{"w":300,"h":200,"format":"png","bytes":"cGl4ZWxz"},"started_ns":1,"finished_ns":2"#;
    let lines = [
        // The geometry describes an image of another size than the frame.
        format!(
            r#"{{"type":"capture",{frame},"geometry":{{"roi":{{"x":0,"y":0,"width":300,"height":200}},"origin_dev":{{"x":0,"y":0}},"scale":"css","dpr":1,"width":600,"height":200,"viewport":{{"w":1280,"h":720}}}}}}"#
        ),
        // No viewport to keep the result inside.
        format!(
            r#"{{"type":"capture",{frame},"geometry":{{"roi":{{"x":0,"y":0,"width":300,"height":200}},"origin_dev":{{"x":0,"y":0}},"scale":"css","dpr":1,"width":300,"height":200}}}}"#
        ),
        // No requested region.
        format!(
            r#"{{"type":"capture",{frame},"geometry":{{"origin_dev":{{"x":0,"y":0}},"scale":"css","dpr":1,"width":300,"height":200,"viewport":{{"w":1280,"h":720}}}}}}"#
        ),
        // No device pixel origin.
        format!(
            r#"{{"type":"capture",{frame},"geometry":{{"roi":{{"x":0,"y":0,"width":300,"height":200}},"scale":"css","dpr":1,"width":300,"height":200,"viewport":{{"w":1280,"h":720}}}}}}"#
        ),
        // A device pixel ratio that cannot scale anything.
        format!(
            r#"{{"type":"capture",{frame},"geometry":{{"roi":{{"x":0,"y":0,"width":300,"height":200}},"origin_dev":{{"x":0,"y":0}},"scale":"device","dpr":0,"width":300,"height":200,"viewport":{{"w":1280,"h":720}}}}}}"#
        ),
        // A scale that is neither css nor device.
        format!(
            r#"{{"type":"capture",{frame},"geometry":{{"roi":{{"x":0,"y":0,"width":300,"height":200}},"origin_dev":{{"x":0,"y":0}},"scale":"physical","dpr":1,"width":300,"height":200,"viewport":{{"w":1280,"h":720}}}}}}"#
        ),
        // A fractional device pixel origin.
        format!(
            r#"{{"type":"capture",{frame},"geometry":{{"roi":{{"x":0,"y":0,"width":300,"height":200}},"origin_dev":{{"x":0.5,"y":0}},"scale":"css","dpr":1,"width":300,"height":200,"viewport":{{"w":1280,"h":720}}}}}}"#
        ),
        // A negative device pixel origin.
        format!(
            r#"{{"type":"capture",{frame},"geometry":{{"roi":{{"x":0,"y":0,"width":300,"height":200}},"origin_dev":{{"x":0,"y":-1}},"scale":"css","dpr":1,"width":300,"height":200,"viewport":{{"w":1280,"h":720}}}}}}"#
        ),
    ];
    for line in &lines {
        let response = raw(&adapter, line);
        match response.body {
            ResponseBody::Failed(failure) => assert_eq!(failure.code, "protocol", "{line}"),
            other => panic!("expected a failed response for {line}, got {other:?}"),
        }
    }
    adapter.shutdown();
}
