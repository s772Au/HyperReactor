//! Coordinate spaces of a captured frame and the conversion between them.
//!
//! Three spaces meet at one frame:
//!
//! - *image pixels*: what the model sees. The origin is the top-left corner
//!   of the encoded frame, one unit is one pixel of that frame;
//! - *viewport CSS pixels*: the device input space. `act.at`, the boxes of
//!   `candidates`, the wheel delta of `scroll` and the `roi` of a capture
//!   request are all in it;
//! - *the captured region*: the device pixels of the viewport a frame shows,
//!   given by the device pixel origin and the size of the frame.
//!
//! The adapter reports the geometry of every frame; the host converts with
//! [`ImageGeometry`] and never guesses. See `docs/COORDINATES.md`.

use super::protocol::{Rect, Scale};
use std::fmt;

/// Largest side of an image or a viewport. Every pixel index then fits an
/// `i32`, which is what the conversions return.
const MAX_SIDE: u32 = i32::MAX as u32;

/// Why a geometry was refused, or why a conversion produced no point.
///
/// A point outside the image has no conversion and is refused. A point of
/// the image converts to a viewport pixel that is kept inside the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryError {
    /// The device pixel ratio is not a finite number greater than zero.
    InvalidDpr,
    /// The image or the requested region has no pixels, or a side too large
    /// to index.
    InvalidSize,
    /// The viewport has no pixels, or a side too large to index.
    InvalidViewport,
    /// The device pixel origin is negative.
    InvalidOrigin,
    /// A coordinate is NaN or infinite.
    NotFinite,
    /// The image pixel is outside `[0, width) × [0, height)`.
    OutsideImage,
    /// The viewport point is outside `[0, w) × [0, h)`.
    OutsideViewport,
}

impl fmt::Display for GeometryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            GeometryError::InvalidDpr => {
                "the device pixel ratio must be a finite number above zero"
            }
            GeometryError::InvalidSize => {
                "the image size and the requested region must be at least 1x1 and fit an i32"
            }
            GeometryError::InvalidViewport => {
                "the viewport size must be at least 1x1 and fit an i32"
            }
            GeometryError::InvalidOrigin => "the device pixel origin must not be negative",
            GeometryError::NotFinite => "the coordinate is not a finite number",
            GeometryError::OutsideImage => "the point is not in the image",
            GeometryError::OutsideViewport => "the point is not in the viewport",
        };
        f.write_str(text)
    }
}

impl std::error::Error for GeometryError {}

/// How one frame maps onto the viewport it was captured from.
///
/// A frame is `width` × `height` image pixels. At device scale they are
/// device pixels of the viewport, and the frame starts at device pixel
/// `(origin_dev_x, origin_dev_y)`; one CSS pixel is [`Self::factor`] device
/// pixels, the device pixel ratio. At CSS scale one image pixel is one CSS
/// pixel and the origin is the top-left corner of the requested `roi`.
///
/// Image pixels are half-open: pixel `(0, 0)` is the top-left one and pixel
/// `(width - 1, height - 1)` the bottom-right one; `width` is already outside.
/// The viewport is half-open the same way.
///
/// The device pixels a frame shows are not always the device pixels of the
/// requested `roi`: the browser snaps the capture to its pixel grid, so the
/// frame can start one device pixel later and reach up to one device pixel
/// past the region. The conversions work on the device pixels the frame
/// really shows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageGeometry {
    roi: Rect,
    origin_dev_x: i32,
    origin_dev_y: i32,
    scale: Scale,
    dpr: f64,
    width: u32,
    height: u32,
    viewport_w: u32,
    viewport_h: u32,
}

impl ImageGeometry {
    /// Builds a geometry. `roi` is the region that was requested, in viewport
    /// CSS pixels; `(origin_dev_x, origin_dev_y)` is the device pixel of the
    /// viewport the frame starts at; `width` and `height` are the size of the
    /// frame in image pixels and `viewport_w` / `viewport_h` the size of the
    /// viewport in CSS pixels.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        roi: Rect,
        origin_dev_x: i32,
        origin_dev_y: i32,
        scale: Scale,
        dpr: f64,
        width: u32,
        height: u32,
        viewport_w: u32,
        viewport_h: u32,
    ) -> Result<Self, GeometryError> {
        if !dpr.is_finite() || dpr <= 0.0 {
            return Err(GeometryError::InvalidDpr);
        }
        if width == 0
            || height == 0
            || width > MAX_SIDE
            || height > MAX_SIDE
            || roi.width == 0
            || roi.height == 0
            || roi.width > MAX_SIDE
            || roi.height > MAX_SIDE
        {
            return Err(GeometryError::InvalidSize);
        }
        if viewport_w == 0 || viewport_h == 0 || viewport_w > MAX_SIDE || viewport_h > MAX_SIDE {
            return Err(GeometryError::InvalidViewport);
        }
        if origin_dev_x < 0 || origin_dev_y < 0 {
            return Err(GeometryError::InvalidOrigin);
        }
        Ok(Self {
            roi,
            origin_dev_x,
            origin_dev_y,
            scale,
            dpr,
            width,
            height,
            viewport_w,
            viewport_h,
        })
    }

    /// The region that was requested, in viewport CSS pixels.
    pub fn roi(&self) -> Rect {
        self.roi
    }

    /// The device pixel of the viewport the frame starts at.
    pub fn origin_dev(&self) -> (i32, i32) {
        (self.origin_dev_x, self.origin_dev_y)
    }

    /// The scale the frame was captured at.
    pub fn scale(&self) -> Scale {
        self.scale
    }

    /// The device pixel ratio of the viewport at capture time.
    pub fn dpr(&self) -> f64 {
        self.dpr
    }

    /// Width of the frame in image pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height of the frame in image pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Width of the viewport in CSS pixels.
    pub fn viewport_w(&self) -> u32 {
        self.viewport_w
    }

    /// Height of the viewport in CSS pixels.
    pub fn viewport_h(&self) -> u32 {
        self.viewport_h
    }

    /// Image pixels per CSS pixel: `1` at CSS scale, `dpr` at device scale.
    pub fn factor(&self) -> f64 {
        match self.scale {
            Scale::Css => 1.0,
            Scale::Device => self.dpr,
        }
    }

    /// Whether the image has the pixel `(px, py)`. NaN is never in an image.
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= 0.0 && py >= 0.0 && px < f64::from(self.width) && py < f64::from(self.height)
    }

    /// Whether the frame shows the viewport point `(x, y)` in CSS pixels,
    /// that is whether the device pixel under the point is one of the frame.
    pub fn contains_viewport(&self, x: f64, y: f64) -> bool {
        let k = self.factor();
        let device_x = (x * k).floor();
        let device_y = (y * k).floor();
        device_x >= f64::from(self.origin_dev_x)
            && device_y >= f64::from(self.origin_dev_y)
            && device_x < f64::from(self.origin_dev_x) + f64::from(self.width)
            && device_y < f64::from(self.origin_dev_y) + f64::from(self.height)
    }

    /// Converts an image pixel into the viewport CSS pixel a device action
    /// takes.
    ///
    /// Image pixel `px` is device pixel `origin_dev + px`, which covers the
    /// CSS interval `[(origin_dev + px) / k, (origin_dev + px + 1) / k)`.
    /// The action goes to the CSS pixel that holds its centre:
    /// `css = floor((origin_dev + px + 0.5) / k)`.
    ///
    /// A coordinate with a fractional part names the pixel it lies in, so
    /// `px` is read as image pixel `floor(px)`; at `k = 1` the result is `px`
    /// itself for a whole `px`. A pixel the image does not have is refused
    /// with [`GeometryError::OutsideImage`]. The result is kept inside the
    /// viewport, `[0, viewport - 1]`: a frame whose last device pixel only
    /// reaches past the last viewport column still converts that pixel to
    /// the last column. Nothing else is clamped.
    pub fn to_viewport(&self, px: f64, py: f64) -> Result<(i32, i32), GeometryError> {
        if !px.is_finite() || !py.is_finite() {
            return Err(GeometryError::NotFinite);
        }
        if !self.contains(px, py) {
            return Err(GeometryError::OutsideImage);
        }
        let k = self.factor();
        let x = css_pixel(
            f64::from(self.origin_dev_x) + px.floor(),
            k,
            self.viewport_w,
        );
        let y = css_pixel(
            f64::from(self.origin_dev_y) + py.floor(),
            k,
            self.viewport_h,
        );
        Ok((x, y))
    }

    /// Converts a viewport point in CSS pixels into an image pixel.
    ///
    /// The point lies in device pixel `floor(css * k)`, which is image pixel
    /// `floor(css * k) - origin_dev`. The result is kept inside the image,
    /// `[0, size - 1]`: a point in the viewport that the frame does not show
    /// converts to the nearest image pixel. A point outside the viewport is
    /// refused with [`GeometryError::OutsideViewport`].
    ///
    /// This is not the inverse of [`Self::to_viewport`]. Several image pixels
    /// can share one CSS pixel, and the image pixel under a point need not
    /// be one whose centre lies in the point's CSS pixel.
    pub fn from_viewport(&self, x: f64, y: f64) -> Result<(i32, i32), GeometryError> {
        if !x.is_finite() || !y.is_finite() {
            return Err(GeometryError::NotFinite);
        }
        if !(x >= 0.0
            && y >= 0.0
            && x < f64::from(self.viewport_w)
            && y < f64::from(self.viewport_h))
        {
            return Err(GeometryError::OutsideViewport);
        }
        let k = self.factor();
        let px = image_pixel(x * k, self.origin_dev_x, self.width);
        let py = image_pixel(y * k, self.origin_dev_y, self.height);
        Ok((px, py))
    }
}

/// The CSS pixel that holds the centre of device pixel `device`, kept inside
/// a viewport `viewport` pixels wide.
fn css_pixel(device: f64, k: f64, viewport: u32) -> i32 {
    let last = f64::from(viewport - 1);
    ((device + 0.5) / k).floor().clamp(0.0, last) as i32
}

/// The image pixel of the device pixel that holds `device`, kept inside an
/// image `size` pixels wide that starts at device pixel `origin_dev`.
fn image_pixel(device: f64, origin_dev: i32, size: u32) -> i32 {
    let last = f64::from(size - 1);
    (device.floor() - f64::from(origin_dev)).clamp(0.0, last) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The viewport every frame in these tests was captured from.
    const VIEWPORT: (u32, u32) = (1280, 720);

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

    #[test]
    fn a_frame_reports_what_it_was_built_from() {
        let geometry = frame(
            1.5,
            Scale::Device,
            (781, 361, 241, 241),
            (1172, 542),
            (362, 362),
        );
        assert_eq!(
            geometry.roi(),
            Rect {
                x: 781,
                y: 361,
                width: 241,
                height: 241
            }
        );
        assert_eq!(geometry.origin_dev(), (1172, 542));
        assert_eq!(geometry.scale(), Scale::Device);
        assert_eq!(geometry.dpr(), 1.5);
        assert_eq!((geometry.width(), geometry.height()), (362, 362));
        assert_eq!((geometry.viewport_w(), geometry.viewport_h()), VIEWPORT);
        assert_eq!(geometry.factor(), 1.5);
        assert_eq!(
            frame(1.5, Scale::Css, (0, 0, 1280, 720), (0, 0), (1280, 720)).factor(),
            1.0
        );
    }

    #[test]
    fn css_scale_maps_whole_pixels_one_to_one() {
        // Every whole pixel is its own CSS pixel, whatever the ratio.
        for dpr in [1.0, 1.5, 2.0] {
            let geometry = frame(dpr, Scale::Css, (0, 0, 1280, 720), (0, 0), (1280, 720));
            assert_eq!(geometry.to_viewport(0.0, 0.0), Ok((0, 0)));
            assert_eq!(geometry.to_viewport(640.0, 360.0), Ok((640, 360)));
            assert_eq!(geometry.to_viewport(1279.0, 719.0), Ok((1279, 719)));
            // A coordinate with a fractional part names the pixel it lies in,
            // so the result is that pixel, not the coordinate itself.
            assert_eq!(geometry.to_viewport(1279.75, 719.5), Ok((1279, 719)));
            assert_eq!(geometry.from_viewport(840.0, 140.0), Ok((840, 140)));

            let region = frame(
                dpr,
                Scale::Css,
                (780, 100, 240, 360),
                (780, 100),
                (240, 360),
            );
            assert_eq!(region.to_viewport(60.0, 40.0), Ok((840, 140)));
            assert_eq!(region.to_viewport(239.0, 359.0), Ok((1019, 459)));
        }
    }

    #[test]
    fn device_pixels_go_to_the_css_pixel_that_holds_their_centre() {
        // dpr 1: one image pixel per CSS pixel.
        let one = frame(1.0, Scale::Device, (0, 0, 1280, 720), (0, 0), (1280, 720));
        assert_eq!(one.to_viewport(1260.0, 210.0), Ok((1260, 210)));
        assert_eq!(one.to_viewport(1279.0, 719.0), Ok((1279, 719)));

        // dpr 1.5: 1920x1080 image pixels.
        // (1260 + 0.5) / 1.5 = 840.333, (210 + 0.5) / 1.5 = 140.333.
        let three_halves = frame(1.5, Scale::Device, (0, 0, 1280, 720), (0, 0), (1920, 1080));
        assert_eq!(three_halves.to_viewport(1260.0, 210.0), Ok((840, 140)));
        // Centres at 0.333, 1, 1.667, 2.333, 3 and 3.667.
        assert_eq!(three_halves.to_viewport(0.0, 0.0), Ok((0, 0)));
        assert_eq!(three_halves.to_viewport(1.0, 1.0), Ok((1, 1)));
        assert_eq!(three_halves.to_viewport(2.0, 2.0), Ok((1, 1)));
        assert_eq!(three_halves.to_viewport(3.0, 3.0), Ok((2, 2)));
        assert_eq!(three_halves.to_viewport(4.0, 4.0), Ok((3, 3)));
        assert_eq!(three_halves.to_viewport(5.0, 5.0), Ok((3, 3)));
        // 1919.5 / 1.5 = 1279.667, 1079.5 / 1.5 = 719.667.
        assert_eq!(three_halves.to_viewport(1919.0, 1079.0), Ok((1279, 719)));

        // dpr 2: 2560x1440 image pixels.
        // (1680 + 0.5) / 2 = 840.25, (280 + 0.5) / 2 = 140.25.
        let two = frame(2.0, Scale::Device, (0, 0, 1280, 720), (0, 0), (2560, 1440));
        assert_eq!(two.to_viewport(1680.0, 280.0), Ok((840, 140)));
        // Centres at 0.25, 0.75, 1.25 and 1.75.
        assert_eq!(two.to_viewport(0.0, 0.0), Ok((0, 0)));
        assert_eq!(two.to_viewport(1.0, 1.0), Ok((0, 0)));
        assert_eq!(two.to_viewport(2.0, 2.0), Ok((1, 1)));
        assert_eq!(two.to_viewport(3.0, 3.0), Ok((1, 1)));
        // 2558.5 / 2 = 1279.25 and 2559.5 / 2 = 1279.75 both lie in CSS
        // pixel 1279, and the same holds for the last row.
        assert_eq!(two.to_viewport(2558.0, 1438.0), Ok((1279, 719)));
        assert_eq!(two.to_viewport(2559.0, 1439.0), Ok((1279, 719)));
    }

    #[test]
    fn an_odd_region_at_a_fractional_ratio() {
        // roi 781,361 241x241 at dpr 1.5: the frame starts at device pixel
        // 1172,542 and is 362x362 device pixels.
        let geometry = frame(
            1.5,
            Scale::Device,
            (781, 361, 241, 241),
            (1172, 542),
            (362, 362),
        );
        // (1172 + 0.5) / 1.5 = 781.667, (542 + 0.5) / 1.5 = 361.667.
        assert_eq!(geometry.to_viewport(0.0, 0.0), Ok((781, 361)));
        // (1172 + 238 + 0.5) / 1.5 = 940.333, (542 + 88 + 0.5) / 1.5 = 420.333.
        assert_eq!(geometry.to_viewport(238.0, 88.0), Ok((940, 420)));
        // The device pixel before the last one is the last inside the roi:
        // (1172 + 360 + 0.5) / 1.5 = 1021.667, (542 + 360 + 0.5) / 1.5 = 601.667.
        assert_eq!(geometry.to_viewport(360.0, 360.0), Ok((1021, 601)));
        // The last one: (1172 + 361 + 0.5) / 1.5 = 1022.333 and
        // (542 + 361 + 0.5) / 1.5 = 602.333. The roi ends at 1022,602, so the
        // frame reaches one CSS pixel past it, still inside the viewport.
        assert_eq!(geometry.to_viewport(361.0, 361.0), Ok((1022, 602)));

        // floor(781 * 1.5) = 1171 is left of the frame: kept at its first pixel.
        assert_eq!(geometry.from_viewport(781.0, 361.0), Ok((0, 0)));
        assert_eq!(geometry.from_viewport(782.0, 362.0), Ok((1, 1)));
        assert_eq!(geometry.from_viewport(940.0, 420.0), Ok((238, 88)));
        assert_eq!(geometry.from_viewport(1021.0, 601.0), Ok((359, 359)));
        assert_eq!(geometry.from_viewport(1022.0, 602.0), Ok((361, 361)));
    }

    #[test]
    fn the_viewport_edge_is_the_only_clamp() {
        // A region that ends at the right edge of the viewport: 1039 + 241 = 1280.
        let right = frame(1.5, Scale::Device, (1039, 0, 241, 10), (1559, 0), (362, 15));
        // (1559 + 0.5) / 1.5 = 1039.667.
        assert_eq!(right.to_viewport(0.0, 0.0), Ok((1039, 0)));
        // (1559 + 360 + 0.5) / 1.5 = 1279.667, 14.5 / 1.5 = 9.667.
        assert_eq!(right.to_viewport(360.0, 14.0), Ok((1279, 9)));
        // (1559 + 361 + 0.5) / 1.5 = 1280.333 is past the last column, so
        // that pixel is kept at column 1279.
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
        // 1080.5 / 1.5 = 720.333.
        assert_eq!(tall.to_viewport(0.0, 1080.0), Ok((0, 720)));
        // 1081.5 / 1.5 = 721 is past the last row.
        assert_eq!(tall.to_viewport(0.0, 1081.0), Ok((0, 720)));
    }

    #[test]
    fn a_coordinate_with_a_fraction_names_the_pixel_it_lies_in() {
        let css = frame(1.0, Scale::Css, (0, 0, 1280, 720), (0, 0), (1280, 720));
        assert_eq!(css.to_viewport(0.5, 1.5), Ok((0, 1)));
        assert_eq!(css.to_viewport(2.5, 3.5), Ok((2, 3)));
        assert_eq!(css.to_viewport(1279.999, 719.999), Ok((1279, 719)));

        // Image pixels (0, 2): 2.5 / 1.5 = 1.667.
        let three_halves = frame(1.5, Scale::Device, (0, 0, 1280, 720), (0, 0), (1920, 1080));
        assert_eq!(three_halves.to_viewport(0.75, 2.25), Ok((0, 1)));

        // Image pixels (1, 5): 1.5 / 2 = 0.75, 5.5 / 2 = 2.75.
        let two = frame(2.0, Scale::Device, (0, 0, 1280, 720), (0, 0), (2560, 1440));
        assert_eq!(two.to_viewport(1.0, 5.0), Ok((0, 2)));
    }

    #[test]
    fn pixels_outside_the_image_are_rejected() {
        let geometry = frame(1.0, Scale::Css, (0, 0, 1280, 720), (0, 0), (1280, 720));
        // The image is half-open: 1280 and 720 are already outside.
        assert_eq!(
            geometry.to_viewport(1280.0, 0.0),
            Err(GeometryError::OutsideImage)
        );
        assert_eq!(
            geometry.to_viewport(0.0, 720.0),
            Err(GeometryError::OutsideImage)
        );
        assert_eq!(geometry.to_viewport(1279.49, 719.49), Ok((1279, 719)));
        let hidpi = frame(2.0, Scale::Device, (0, 0, 1280, 720), (0, 0), (2560, 1440));
        assert_eq!(
            hidpi.to_viewport(2560.0, 1439.0),
            Err(GeometryError::OutsideImage)
        );
        assert_eq!(hidpi.to_viewport(2559.0, 1439.0), Ok((1279, 719)));
        // Negative pixels.
        assert_eq!(
            geometry.to_viewport(-1.0, 0.0),
            Err(GeometryError::OutsideImage)
        );
        assert_eq!(
            geometry.to_viewport(0.0, -0.001),
            Err(GeometryError::OutsideImage)
        );
        assert_eq!(
            geometry.to_viewport(-1.0, -1.0),
            Err(GeometryError::OutsideImage)
        );
        // Values far beyond anything an image could hold.
        assert_eq!(
            geometry.to_viewport(1e18, 0.0),
            Err(GeometryError::OutsideImage)
        );
        assert_eq!(
            geometry.to_viewport(0.0, 1e18),
            Err(GeometryError::OutsideImage)
        );
        assert_eq!(
            geometry.to_viewport(f64::MAX, f64::MAX),
            Err(GeometryError::OutsideImage)
        );
        assert_eq!(
            geometry.to_viewport(-f64::MAX, 0.0),
            Err(GeometryError::OutsideImage)
        );
        // Not numbers at all.
        assert_eq!(
            geometry.to_viewport(f64::INFINITY, 0.0),
            Err(GeometryError::NotFinite)
        );
        assert_eq!(
            geometry.to_viewport(0.0, f64::NEG_INFINITY),
            Err(GeometryError::NotFinite)
        );
        assert_eq!(
            geometry.to_viewport(f64::NAN, 0.0),
            Err(GeometryError::NotFinite)
        );
        assert_eq!(
            geometry.to_viewport(0.0, f64::NAN),
            Err(GeometryError::NotFinite)
        );
    }

    #[test]
    fn viewport_points_outside_the_viewport_are_rejected() {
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
        // A point in the viewport that the frame does not show is kept at
        // the nearest image pixel: 1279 * 1.5 = 1918.5, 719 * 1.5 = 1078.5.
        assert_eq!(geometry.from_viewport(1279.0, 719.0), Ok((361, 361)));
        assert_eq!(geometry.from_viewport(0.0, 0.0), Ok((0, 0)));
    }

    #[test]
    fn from_viewport_returns_the_device_pixel_under_the_point() {
        let css = frame(1.0, Scale::Css, (0, 0, 1280, 720), (0, 0), (1280, 720));
        assert_eq!(css.from_viewport(840.0, 140.0), Ok((840, 140)));

        let three_halves = frame(1.5, Scale::Device, (0, 0, 1280, 720), (0, 0), (1920, 1080));
        assert_eq!(three_halves.from_viewport(840.0, 140.0), Ok((1260, 210)));
        // 1 * 1.5 = 1.5 and 2 * 1.5 = 3.
        assert_eq!(three_halves.from_viewport(1.0, 1.0), Ok((1, 1)));
        assert_eq!(three_halves.from_viewport(2.0, 2.0), Ok((3, 3)));

        let two = frame(2.0, Scale::Device, (0, 0, 1280, 720), (0, 0), (2560, 1440));
        assert_eq!(two.from_viewport(840.0, 140.0), Ok((1680, 280)));
        assert_eq!(two.from_viewport(840.5, 140.5), Ok((1681, 281)));
        assert_eq!(two.from_viewport(1279.0, 719.0), Ok((2558, 1438)));
        assert_eq!(two.from_viewport(1279.5, 719.5), Ok((2559, 1439)));
        assert_eq!(two.from_viewport(1279.75, 719.75), Ok((2559, 1439)));
        assert_eq!(two.from_viewport(10.0, 10.0), Ok((20, 20)));
    }

    #[test]
    fn from_viewport_is_not_a_single_valued_inverse() {
        // Two image pixels share the last CSS pixel; from_viewport returns
        // the one under the point.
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
        // first pixel converts to the next CSS pixel: with a frame that
        // starts at device pixel 860 at dpr 1.1, (860 + 0.5) / 1.1 = 782.27
        // and (398 + 0.5) / 1.1 = 362.27.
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

    #[test]
    fn contains_tests_both_spaces() {
        let geometry = frame(
            1.5,
            Scale::Device,
            (781, 361, 241, 241),
            (1172, 542),
            (362, 362),
        );
        assert!(geometry.contains(0.0, 0.0));
        assert!(geometry.contains(361.999, 361.999));
        assert!(!geometry.contains(362.0, 0.0));
        assert!(!geometry.contains(0.0, 362.0));
        assert!(!geometry.contains(-0.001, 0.0));
        assert!(!geometry.contains(f64::NAN, 0.0));

        // The device pixel under a viewport point decides whether the frame
        // shows it: 782 * 1.5 = 1173, 362 * 1.5 = 543, 1022 * 1.5 = 1533
        // and 602 * 1.5 = 903 are inside the frame, 781 * 1.5 = 1171.5 is not.
        assert!(geometry.contains_viewport(782.0, 362.0));
        assert!(geometry.contains_viewport(1021.0, 601.0));
        assert!(geometry.contains_viewport(1022.0, 602.0));
        assert!(!geometry.contains_viewport(781.0, 361.0));
        assert!(!geometry.contains_viewport(780.9, 361.0));
        assert!(!geometry.contains_viewport(1022.9, 602.0));
        assert!(!geometry.contains_viewport(-1.0, 361.0));
        assert!(!geometry.contains_viewport(f64::NAN, 361.0));
    }

    #[test]
    fn impossible_frames_are_refused() {
        let full = Rect {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        };
        let valid = |dpr: f64,
                     roi: Rect,
                     origin_dev: (i32, i32),
                     image: (u32, u32),
                     viewport: (u32, u32)| {
            ImageGeometry::new(
                roi,
                origin_dev.0,
                origin_dev.1,
                Scale::Css,
                dpr,
                image.0,
                image.1,
                viewport.0,
                viewport.1,
            )
        };
        assert!(valid(1.0, full, (0, 0), (1280, 720), VIEWPORT).is_ok());
        assert_eq!(
            valid(0.0, full, (0, 0), (1280, 720), VIEWPORT),
            Err(GeometryError::InvalidDpr)
        );
        assert_eq!(
            valid(-1.5, full, (0, 0), (1280, 720), VIEWPORT),
            Err(GeometryError::InvalidDpr)
        );
        assert_eq!(
            valid(f64::NAN, full, (0, 0), (1280, 720), VIEWPORT),
            Err(GeometryError::InvalidDpr)
        );
        assert_eq!(
            valid(f64::INFINITY, full, (0, 0), (1280, 720), VIEWPORT),
            Err(GeometryError::InvalidDpr)
        );

        assert_eq!(
            valid(1.0, full, (0, 0), (0, 720), VIEWPORT),
            Err(GeometryError::InvalidSize)
        );
        assert_eq!(
            valid(1.0, full, (0, 0), (1280, 0), VIEWPORT),
            Err(GeometryError::InvalidSize)
        );
        assert_eq!(
            valid(1.0, full, (0, 0), (i32::MAX as u32 + 1, 720), VIEWPORT),
            Err(GeometryError::InvalidSize)
        );
        let empty = Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 720,
        };
        assert_eq!(
            valid(1.0, empty, (0, 0), (1280, 720), VIEWPORT),
            Err(GeometryError::InvalidSize)
        );
        assert!(
            valid(
                1.0,
                Rect {
                    x: 0,
                    y: 0,
                    width: i32::MAX as u32,
                    height: i32::MAX as u32
                },
                (0, 0),
                (i32::MAX as u32, i32::MAX as u32),
                (i32::MAX as u32, i32::MAX as u32)
            )
            .is_ok()
        );

        assert_eq!(
            valid(1.0, full, (0, 0), (1280, 720), (0, 720)),
            Err(GeometryError::InvalidViewport)
        );
        assert_eq!(
            valid(1.0, full, (0, 0), (1280, 720), (1280, 0)),
            Err(GeometryError::InvalidViewport)
        );
        assert_eq!(
            valid(1.0, full, (0, 0), (1280, 720), (i32::MAX as u32 + 1, 720)),
            Err(GeometryError::InvalidViewport)
        );

        assert_eq!(
            valid(1.0, full, (-1, 0), (1280, 720), VIEWPORT),
            Err(GeometryError::InvalidOrigin)
        );
        assert_eq!(
            valid(1.0, full, (0, -1), (1280, 720), VIEWPORT),
            Err(GeometryError::InvalidOrigin)
        );
    }

    #[test]
    fn the_largest_frame_still_converts() {
        // A region of two CSS pixels ending at the last viewport column.
        let geometry = ImageGeometry::new(
            Rect {
                x: i32::MAX - 2,
                y: 0,
                width: 2,
                height: 1,
            },
            i32::MAX - 2,
            0,
            Scale::Css,
            1.0,
            2,
            1,
            i32::MAX as u32,
            i32::MAX as u32,
        )
        .expect("a valid geometry");
        assert_eq!(geometry.to_viewport(0.0, 0.0), Ok((i32::MAX - 2, 0)));
        assert_eq!(geometry.to_viewport(1.0, 0.0), Ok((i32::MAX - 1, 0)));
        assert_eq!(geometry.to_viewport(1.999, 0.0), Ok((i32::MAX - 1, 0)));
        assert_eq!(
            geometry.from_viewport(f64::from(i32::MAX - 1), 0.0),
            Ok((1, 0))
        );
        assert_eq!(
            geometry.from_viewport(f64::from(i32::MAX), 0.0),
            Err(GeometryError::OutsideViewport)
        );
    }

    #[test]
    fn errors_read_as_sentences() {
        assert_eq!(
            GeometryError::OutsideViewport.to_string(),
            "the point is not in the viewport"
        );
        assert_eq!(
            GeometryError::NotFinite.to_string(),
            "the coordinate is not a finite number"
        );
        let error: &dyn std::error::Error = &GeometryError::InvalidDpr;
        assert_eq!(
            error.to_string(),
            "the device pixel ratio must be a finite number above zero"
        );
    }
}
