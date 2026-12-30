//! Video-to-image encodings: raw, flow, rgb, rank, slit, boxes, glyph, trail, grid.
//!
//! Owned by task T-V1. `docs/ENCODINGS.md` states the exact formula, parameters
//! and annotation rules of every encoding; this file implements them one to one.
//!
//! Conventions shared by every encoding:
//! - Pixels are tightly packed RGBA8, row-major.
//! - Frames are in non-decreasing `captured_us` order; the last frame is "now".
//! - Output alpha is 255, except for `raw`, which copies the latest frame verbatim.
//! - Overlays (arrows, boxes, glyphs, labels, bands) are annotated with
//!   `clickable: false`; untouched picture regions are annotated `clickable: true`.
//! - Only the parameter group of the requested encoding is validated.
use crate::media::frame::{Annotation, EncodedImage, FrameView, InteractionEvent, InteractionKind};
use crate::roi::Roi;
use std::fmt;

/// Largest frame edge accepted by [`encode`].
pub const MAX_DIMENSION: u32 = 8192;
/// A pixel counts as changed when its gray level differs by more than this value.
pub const DIFF_THRESHOLD: u8 = 18;
/// Tile edge of the dirty-tile test (P8: 32x32 tiles, more than 5% changed pixels).
pub const TILE_PX: usize = 32;

/// 5x7 ASCII font, ASCII 32..=126, five column bytes per glyph, bit 0 = top row.
pub const FONT_5X7: [[u8; 5]; 95] = [
    [0x00, 0x00, 0x00, 0x00, 0x00], // ' '
    [0x00, 0x00, 0x5F, 0x00, 0x00], // '!'
    [0x00, 0x07, 0x00, 0x07, 0x00], // '"'
    [0x14, 0x7F, 0x14, 0x7F, 0x14], // '#'
    [0x24, 0x2A, 0x7F, 0x2A, 0x12], // '$'
    [0x23, 0x13, 0x08, 0x64, 0x62], // '%'
    [0x36, 0x49, 0x55, 0x22, 0x50], // '&'
    [0x00, 0x05, 0x03, 0x00, 0x00], // '\''
    [0x00, 0x1C, 0x22, 0x41, 0x00], // '('
    [0x00, 0x41, 0x22, 0x1C, 0x00], // ')'
    [0x08, 0x2A, 0x1C, 0x2A, 0x08], // '*'
    [0x08, 0x08, 0x3E, 0x08, 0x08], // '+'
    [0x00, 0x50, 0x30, 0x00, 0x00], // ','
    [0x08, 0x08, 0x08, 0x08, 0x08], // '-'
    [0x00, 0x60, 0x60, 0x00, 0x00], // '.'
    [0x20, 0x10, 0x08, 0x04, 0x02], // '/'
    [0x3E, 0x51, 0x49, 0x45, 0x3E], // '0'
    [0x00, 0x42, 0x7F, 0x40, 0x00], // '1'
    [0x42, 0x61, 0x51, 0x49, 0x46], // '2'
    [0x21, 0x41, 0x45, 0x4B, 0x31], // '3'
    [0x18, 0x14, 0x12, 0x7F, 0x10], // '4'
    [0x27, 0x45, 0x45, 0x45, 0x39], // '5'
    [0x3C, 0x4A, 0x49, 0x49, 0x30], // '6'
    [0x01, 0x71, 0x09, 0x05, 0x03], // '7'
    [0x36, 0x49, 0x49, 0x49, 0x36], // '8'
    [0x06, 0x49, 0x49, 0x29, 0x1E], // '9'
    [0x00, 0x36, 0x36, 0x00, 0x00], // ':'
    [0x00, 0x56, 0x36, 0x00, 0x00], // ';'
    [0x00, 0x08, 0x14, 0x22, 0x41], // '<'
    [0x14, 0x14, 0x14, 0x14, 0x14], // '='
    [0x41, 0x22, 0x14, 0x08, 0x00], // '>'
    [0x02, 0x01, 0x51, 0x09, 0x06], // '?'
    [0x32, 0x49, 0x79, 0x41, 0x3E], // '@'
    [0x7E, 0x11, 0x11, 0x11, 0x7E], // 'A'
    [0x7F, 0x49, 0x49, 0x49, 0x36], // 'B'
    [0x3E, 0x41, 0x41, 0x41, 0x22], // 'C'
    [0x7F, 0x41, 0x41, 0x22, 0x1C], // 'D'
    [0x7F, 0x49, 0x49, 0x49, 0x41], // 'E'
    [0x7F, 0x09, 0x09, 0x01, 0x01], // 'F'
    [0x3E, 0x41, 0x41, 0x51, 0x32], // 'G'
    [0x7F, 0x08, 0x08, 0x08, 0x7F], // 'H'
    [0x00, 0x41, 0x7F, 0x41, 0x00], // 'I'
    [0x20, 0x40, 0x41, 0x3F, 0x01], // 'J'
    [0x7F, 0x08, 0x14, 0x22, 0x41], // 'K'
    [0x7F, 0x40, 0x40, 0x40, 0x40], // 'L'
    [0x7F, 0x02, 0x04, 0x02, 0x7F], // 'M'
    [0x7F, 0x04, 0x08, 0x10, 0x7F], // 'N'
    [0x3E, 0x41, 0x41, 0x41, 0x3E], // 'O'
    [0x7F, 0x09, 0x09, 0x09, 0x06], // 'P'
    [0x3E, 0x41, 0x51, 0x21, 0x5E], // 'Q'
    [0x7F, 0x09, 0x19, 0x29, 0x46], // 'R'
    [0x46, 0x49, 0x49, 0x49, 0x31], // 'S'
    [0x01, 0x01, 0x7F, 0x01, 0x01], // 'T'
    [0x3F, 0x40, 0x40, 0x40, 0x3F], // 'U'
    [0x1F, 0x20, 0x40, 0x20, 0x1F], // 'V'
    [0x7F, 0x20, 0x18, 0x20, 0x7F], // 'W'
    [0x63, 0x14, 0x08, 0x14, 0x63], // 'X'
    [0x03, 0x04, 0x78, 0x04, 0x03], // 'Y'
    [0x61, 0x51, 0x49, 0x45, 0x43], // 'Z'
    [0x00, 0x00, 0x7F, 0x41, 0x41], // '['
    [0x02, 0x04, 0x08, 0x10, 0x20], // '\\'
    [0x41, 0x41, 0x7F, 0x00, 0x00], // ']'
    [0x04, 0x02, 0x01, 0x02, 0x04], // '^'
    [0x40, 0x40, 0x40, 0x40, 0x40], // '_'
    [0x00, 0x01, 0x02, 0x04, 0x00], // '`'
    [0x20, 0x54, 0x54, 0x54, 0x78], // 'a'
    [0x7F, 0x48, 0x44, 0x44, 0x38], // 'b'
    [0x38, 0x44, 0x44, 0x44, 0x20], // 'c'
    [0x38, 0x44, 0x44, 0x48, 0x7F], // 'd'
    [0x38, 0x54, 0x54, 0x54, 0x18], // 'e'
    [0x08, 0x7E, 0x09, 0x01, 0x02], // 'f'
    [0x08, 0x14, 0x54, 0x54, 0x3C], // 'g'
    [0x7F, 0x08, 0x04, 0x04, 0x78], // 'h'
    [0x00, 0x44, 0x7D, 0x40, 0x00], // 'i'
    [0x20, 0x40, 0x44, 0x3D, 0x00], // 'j'
    [0x00, 0x7F, 0x10, 0x28, 0x44], // 'k'
    [0x00, 0x41, 0x7F, 0x40, 0x00], // 'l'
    [0x7C, 0x04, 0x18, 0x04, 0x78], // 'm'
    [0x7C, 0x08, 0x04, 0x04, 0x78], // 'n'
    [0x38, 0x44, 0x44, 0x44, 0x38], // 'o'
    [0x7C, 0x14, 0x14, 0x14, 0x08], // 'p'
    [0x08, 0x14, 0x14, 0x18, 0x7C], // 'q'
    [0x7C, 0x08, 0x04, 0x04, 0x08], // 'r'
    [0x48, 0x54, 0x54, 0x54, 0x20], // 's'
    [0x04, 0x3F, 0x44, 0x40, 0x20], // 't'
    [0x3C, 0x40, 0x40, 0x20, 0x7C], // 'u'
    [0x1C, 0x20, 0x40, 0x20, 0x1C], // 'v'
    [0x3C, 0x40, 0x30, 0x40, 0x3C], // 'w'
    [0x44, 0x28, 0x10, 0x28, 0x44], // 'x'
    [0x0C, 0x50, 0x50, 0x50, 0x3C], // 'y'
    [0x44, 0x64, 0x54, 0x4C, 0x44], // 'z'
    [0x00, 0x08, 0x36, 0x41, 0x00], // '{'
    [0x00, 0x00, 0x7F, 0x00, 0x00], // '|'
    [0x00, 0x41, 0x36, 0x08, 0x00], // '}'
    [0x08, 0x08, 0x2A, 0x1C, 0x08], // '~'
];

const GLYPH_HEIGHT: usize = 7;
const GLYPH_ADVANCE: usize = 6;
const LABEL_PAD: i64 = 2;
const BLACK: [u8; 3] = [0, 0, 0];
const WHITE: [u8; 3] = [255, 255, 255];

// Flow: block-matching acceptance thresholds for a 5x5-sampled window. They
// scale with the sample count N as (base * N + 24) / 25.
const FLOW_IDLE_MIN: usize = 220;
const FLOW_RESIDUAL_MAX: usize = 480;
const FLOW_UNIQUENESS_MARGIN: usize = 24;
const ARROW_COLOR: [u8; 3] = [255, 80, 0];
const ARROW_ORIGIN_COLOR: [u8; 3] = [0, 255, 255];
const ARROW_ORIGIN_RADIUS: i64 = 2;

// Boxes.
const BOX_BORDER: i64 = 2;
const BOX_DASH: i64 = 4;
const RIBBON_GAP: usize = 4;

// Glyph.
const MOVE_COLOR: [u8; 3] = [255, 168, 0];
const CLICK_COLOR: [u8; 3] = [255, 0, 0];
const HOVER_COLOR: [u8; 3] = [0, 200, 60];
const HOVER_HALF: i64 = 12;
const HOVER_DASH: i64 = 3;
const VOICE_ACTIVE: [u8; 3] = [0, 220, 0];
const VOICE_IDLE: [u8; 3] = [48, 48, 48];
const VOICE_BAR: i64 = 3;
const BADGE_DX: i64 = 12;
const BADGE_DY: i64 = -5;
const TEXT_LIMIT: usize = 24;

// Trail.
const GUARD_STEP: usize = 64;
const GUARD_RADIUS: usize = 8;
const GUARD_MIN_MOTION: i32 = 2;
const GUARD_COLOR: [u8; 3] = [0, 200, 255];
const GUARD_ALPHA: u32 = 179;

// Slit.
const SLIT_MISSING: [u8; 3] = [255, 0, 255];

/// One of the nine video-to-image encodings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    Raw,
    Flow,
    Rgb,
    Rank,
    Slit,
    Boxes,
    Glyph,
    Trail,
    Grid,
}

impl Encoding {
    pub const ALL: [Encoding; 9] = [
        Self::Raw,
        Self::Flow,
        Self::Rgb,
        Self::Rank,
        Self::Slit,
        Self::Boxes,
        Self::Glyph,
        Self::Trail,
        Self::Grid,
    ];

    /// Name used in `capture.feeds[i].formats`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Flow => "flow",
            Self::Rgb => "rgb",
            Self::Rank => "rank",
            Self::Slit => "slit",
            Self::Boxes => "boxes",
            Self::Glyph => "glyph",
            Self::Trail => "trail",
            Self::Grid => "grid",
        }
    }

    pub fn parse(name: &str) -> Result<Self, EncodeError> {
        Self::ALL
            .into_iter()
            .find(|encoding| encoding.name() == name)
            .ok_or_else(|| EncodeError::UnknownFormat(name.to_owned()))
    }

    /// Smallest frame count this encoding accepts.
    pub fn min_frames(self) -> usize {
        match self {
            Self::Raw | Self::Glyph => 1,
            Self::Flow | Self::Rank | Self::Slit | Self::Boxes => 2,
            Self::Rgb | Self::Trail => 3,
            Self::Grid => 4,
        }
    }
}

impl fmt::Display for Encoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Sparse optical-flow arrows (P109-P112).
#[derive(Debug, Clone, PartialEq)]
pub struct FlowParams {
    /// Lattice step of the block centres, pixels.
    pub grid_step_px: u32,
    /// Half-size of the matched window, pixels; the window is sampled every 2 px.
    pub match_radius_px: u32,
    /// Largest displacement searched in each direction, pixels.
    pub search_radius_px: u32,
    /// Drawn arrow length divided by the measured displacement.
    pub arrow_scale: f32,
    /// Longest arrows are kept when more are found.
    pub max_arrows: u32,
    /// Displacements shorter than this are treated as stationary.
    pub min_motion_px: u32,
}

impl Default for FlowParams {
    fn default() -> Self {
        Self {
            grid_step_px: 24,
            match_radius_px: 4,
            search_radius_px: 15,
            arrow_scale: 1.0,
            max_arrows: 64,
            min_motion_px: 2,
        }
    }
}

/// Temporal channel packing (P113-P118).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbParams {
    /// Fixed-point gray weights for R, G, B; must sum to 256.
    pub gray_weights: [u16; 3],
}

const GRAY_WEIGHTS: [u16; 3] = [77, 150, 29];

impl Default for RgbParams {
    fn default() -> Self {
        Self {
            gray_weights: GRAY_WEIGHTS,
        }
    }
}

/// Weight scheme of the rank-pooling dynamic image (P119-P122).
#[derive(Debug, Clone, PartialEq)]
pub enum RankWeights {
    /// `alpha_k = 2k - T + 1` for k = 0..T, oldest frame first.
    Linear,
    /// Explicit weights, oldest frame first: non-decreasing, summing to zero.
    Custom(Vec<f32>),
}

impl Default for RankWeights {
    fn default() -> Self {
        Self::Linear
    }
}

/// Rank pooling (P119-P122).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RankParams {
    /// Window length T; 0 uses every frame of the request.
    pub frames: usize,
    pub weights: RankWeights,
}

/// Which line is cut out of every frame (P123-P129).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SlitAxis {
    /// Vertical line at `position`; the band is appended on the right.
    #[default]
    YT,
    /// Horizontal line at `position`; the band is appended at the bottom.
    XT,
}

/// Where the slit line is taken (P123-P129).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SlitPosition {
    /// Centre of the region that changed inside the request.
    #[default]
    ActiveCenter,
    /// Fixed x (Y-T) or y (X-T) coordinate, clamped to the frame.
    Fixed(u32),
}

/// Spatio-temporal slit-scan band (P123-P129).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlitParams {
    pub axis: SlitAxis,
    pub position: SlitPosition,
    /// Band thickness in pixels; one pixel per sample (P124: 48-64 px).
    pub band_px: u32,
    /// Samples per second mapped onto the band (P124: 16-30 Hz).
    pub sample_rate_hz: u32,
}

impl Default for SlitParams {
    fn default() -> Self {
        Self {
            axis: SlitAxis::YT,
            position: SlitPosition::ActiveCenter,
            band_px: 64,
            sample_rate_hz: 16,
        }
    }
}

/// Border style of one numbered change box (P131).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxStyle {
    pub color: [u8; 3],
    pub dashed: bool,
}

impl BoxStyle {
    /// Dashed orange: the first style of the default sequence.
    pub const DASHED: Self = Self {
        color: [255, 80, 0],
        dashed: true,
    };
    /// Solid yellow: the second style of the default sequence.
    pub const YELLOW: Self = Self {
        color: [255, 230, 0],
        dashed: false,
    };
    /// Solid bright cyan: the third style of the default sequence.
    pub const CYAN: Self = Self {
        color: [0, 255, 255],
        dashed: false,
    };
}

impl Default for BoxStyle {
    fn default() -> Self {
        Self::DASHED
    }
}

/// Layout of the numbered change boxes (P131).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoxesLayout {
    /// Numbered boxes drawn on the latest frame.
    #[default]
    Overlay,
    /// A ribbon of thumbnails appended below the latest frame.
    Ribbon,
}

/// Numbered change boxes (P130-P132).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxesParams {
    /// Changes are taken from the frame pairs whose later frame lies inside
    /// this window before the latest frame.
    pub window_ms: u32,
    /// Style of box n is `styles[(n - 1) % styles.len()]`.
    pub styles: Vec<BoxStyle>,
    pub layout: BoxesLayout,
    /// Split the changed tiles of one frame pair into connected regions.
    pub split_regions: bool,
    /// Most recent boxes are kept when more are found.
    pub max_boxes: u32,
    /// Tile edge of the change test.
    pub tile_px: u32,
    /// Thumbnail edge of the ribbon layout.
    pub thumb_px: u32,
}

impl Default for BoxesParams {
    fn default() -> Self {
        Self {
            window_ms: 1000,
            styles: vec![BoxStyle::DASHED, BoxStyle::YELLOW, BoxStyle::CYAN],
            layout: BoxesLayout::Overlay,
            split_regions: true,
            max_boxes: 12,
            tile_px: 32,
            thumb_px: 96,
        }
    }
}

/// Interaction glyphs baked onto the latest frame (P133-P139).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlyphParams {
    /// Only events inside this window before the latest frame are drawn.
    pub window_ms: u32,
    /// Mouse-move breadcrumbs.
    pub show_move: bool,
    /// Click and double-click rings.
    pub show_click: bool,
    /// Hover dashed frame.
    pub show_hover: bool,
    /// Key and text badges.
    pub show_keys: bool,
    /// Voice activity bar on the top edge.
    pub show_voice: bool,
}

impl Default for GlyphParams {
    fn default() -> Self {
        Self {
            window_ms: 1000,
            show_move: true,
            show_click: true,
            show_hover: true,
            show_keys: true,
            show_voice: true,
        }
    }
}

/// Motion-history trail with scroll guard (P91-P98).
#[derive(Debug, Clone, PartialEq)]
pub struct TrailParams {
    /// A history pixel is blended in when `max_c |F_{t-k} - F_t| > tau`.
    pub tau: u8,
    /// Weight of the `F_{t-2}` layer.
    pub weight_t2: f32,
    /// Weight of the `F_{t-1}` layer.
    pub weight_t1: f32,
    /// How far a history pixel is pulled towards its tint, 0..=1.
    pub tint_strength: f32,
    /// Cool tint of the `F_{t-2}` layer.
    pub cool_tint: [u8; 3],
    /// Warm tint of the `F_{t-1}` layer.
    pub warm_tint: [u8; 3],
    /// Pixel trails are replaced by a direction arrow when more than this
    /// fraction of the frame is displaced vertically (P98: 35%-40%).
    pub scroll_guard_ratio: f32,
    /// Arrow length per pixel of mean vertical displacement.
    pub scroll_arrow_gain: f32,
    /// Largest vertical displacement searched by the scroll guard, pixels.
    pub scroll_search_px: u32,
}

impl Default for TrailParams {
    fn default() -> Self {
        Self {
            tau: 24,
            weight_t2: 0.18,
            weight_t1: 0.35,
            tint_strength: 0.15,
            cool_tint: [0, 220, 255],
            warm_tint: [255, 176, 0],
            scroll_guard_ratio: 0.35,
            scroll_arrow_gain: 12.0,
            scroll_search_px: 64,
        }
    }
}

/// 2x2 grid collage with numbered labels (P99-P104).
#[derive(Debug, Clone, PartialEq)]
pub struct GridParams {
    /// Cell edge relative to the frame; cells use nearest-neighbour sampling.
    pub cell_scale: f32,
    /// Black separator between cells.
    pub gap_px: u32,
    /// Integer scale of the corner label font.
    pub label_scale: u32,
}

impl Default for GridParams {
    fn default() -> Self {
        Self {
            cell_scale: 0.5,
            gap_px: 2,
            label_scale: 2,
        }
    }
}

/// One parameter group per encoding; `raw` has none.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EncodeParams {
    pub flow: FlowParams,
    pub rgb: RgbParams,
    pub rank: RankParams,
    pub slit: SlitParams,
    pub boxes: BoxesParams,
    pub glyph: GlyphParams,
    pub trail: TrailParams,
    pub grid: GridParams,
}

/// Everything one encoding needs. See [`encode`].
#[derive(Debug, Clone)]
pub struct EncodeRequest<'a> {
    /// Frames in non-decreasing `captured_us` order.
    pub frames: &'a [FrameView<'a>],
    pub format: Encoding,
    pub params: EncodeParams,
    /// Locally known input events; only `glyph` reads them.
    pub events: &'a [InteractionEvent],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    NoFrames,
    TooFewFrames {
        format: Encoding,
        needed: usize,
        got: usize,
    },
    InvalidFrame {
        index: usize,
        reason: &'static str,
    },
    SizeMismatch {
        index: usize,
        expected: (u32, u32),
        found: (u32, u32),
    },
    UnsortedFrames {
        index: usize,
    },
    UnknownFormat(String),
    InvalidParam {
        name: &'static str,
        reason: &'static str,
    },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoFrames => f.write_str("no frames"),
            Self::TooFewFrames {
                format,
                needed,
                got,
            } => write!(f, "{format} needs at least {needed} frames, got {got}"),
            Self::InvalidFrame { index, reason } => write!(f, "frame {index} is invalid: {reason}"),
            Self::SizeMismatch {
                index,
                expected,
                found,
            } => write!(
                f,
                "frame {index} is {}x{}, expected {}x{}",
                found.0, found.1, expected.0, expected.1
            ),
            Self::UnsortedFrames { index } => {
                write!(f, "frame {index} is older than the frame before it")
            }
            Self::UnknownFormat(name) => write!(f, "unknown encoding format {name:?}"),
            Self::InvalidParam { name, reason } => write!(f, "invalid parameter {name}: {reason}"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// Width of `text` in pixels at `scale`; the advance is 6 px per glyph at scale 1.
pub fn text_width(text: &str, scale: u32) -> usize {
    let glyphs = text.chars().count();
    if glyphs == 0 {
        0
    } else {
        (glyphs * GLYPH_ADVANCE - 1) * scale as usize
    }
}

fn glyph_columns(ch: char) -> [u8; 5] {
    // Printable ASCII only; everything else, including control characters, is "?".
    let code = if ch.is_ascii() && (' '..='~').contains(&ch) { ch as u32 } else { b'?' as u32 };
    FONT_5X7[(code - 32) as usize]
}

/// Encode `request` into one image plus its annotations. Pure function.
pub fn encode(request: &EncodeRequest<'_>) -> Result<EncodedImage, EncodeError> {
    let input = validate(request)?;
    let params = &request.params;
    if request.format == Encoding::Raw {
        return Ok(raw(&input));
    }
    let image = match request.format {
        Encoding::Raw => raw(&input),
        Encoding::Flow => flow(&input, &params.flow)?,
        Encoding::Rgb => rgb(&input, &params.rgb)?,
        Encoding::Rank => rank(&input, &params.rank)?,
        Encoding::Slit => slit(&input, &params.slit)?,
        Encoding::Boxes => boxes(&input, &params.boxes)?,
        Encoding::Glyph => glyph(&input, &params.glyph, request.events)?,
        Encoding::Trail => trail(&input, &params.trail)?,
        Encoding::Grid => grid(&input, &params.grid)?,
    };
    // Only `raw` passes the input alpha through. Every path above writes 255;
    // this assertion catches a future path that forgets.
    debug_assert!(image.pixels.chunks_exact(4).all(|pixel| pixel[3] == 255));
    Ok(image)
}

struct Input<'a> {
    frames: &'a [FrameView<'a>],
    width: usize,
    height: usize,
}

impl Input<'_> {
    fn last(&self) -> &FrameView<'_> {
        &self.frames[self.frames.len() - 1]
    }

    fn t0(&self) -> u64 {
        self.frames[0].captured_us
    }

    fn frame_label(&self, detail: &str) -> String {
        let last = self.last();
        format!(
            "{detail}; latest frame seq={} captured_us={} t={}",
            last.sequence,
            last.captured_us,
            relative(last.captured_us, self.t0())
        )
    }
}

fn validate<'a>(request: &EncodeRequest<'a>) -> Result<Input<'a>, EncodeError> {
    let frames = request.frames;
    let Some(first) = frames.first() else {
        return Err(EncodeError::NoFrames);
    };
    let needed = request.format.min_frames();
    if frames.len() < needed {
        return Err(EncodeError::TooFewFrames {
            format: request.format,
            needed,
            got: frames.len(),
        });
    }
    let mut previous = 0;
    for (index, frame) in frames.iter().enumerate() {
        let bytes = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|pixels| pixels.checked_mul(4));
        if frame.width == 0
            || frame.height == 0
            || frame.width > MAX_DIMENSION
            || frame.height > MAX_DIMENSION
            || bytes != Some(frame.pixels.len())
        {
            return Err(EncodeError::InvalidFrame {
                index,
                reason: "edges must be in 1..=8192 and pixels.len() must equal width * height * 4",
            });
        }
        if index > 0 {
            if (frame.width, frame.height) != (first.width, first.height) {
                return Err(EncodeError::SizeMismatch {
                    index,
                    expected: (first.width, first.height),
                    found: (frame.width, frame.height),
                });
            }
            if frame.captured_us < previous {
                return Err(EncodeError::UnsortedFrames { index });
            }
        }
        previous = frame.captured_us;
    }
    Ok(Input {
        frames,
        width: first.width as usize,
        height: first.height as usize,
    })
}

fn check(name: &'static str, ok: bool, reason: &'static str) -> Result<(), EncodeError> {
    if ok {
        Ok(())
    } else {
        Err(EncodeError::InvalidParam { name, reason })
    }
}

fn relative(time_us: u64, base_us: u64) -> String {
    format!("{:+.3}s", (time_us as f64 - base_us as f64) / 1e6)
}

fn full_roi(width: usize, height: usize) -> Option<Roi> {
    Roi::new(0, 0, width as u32, height as u32)
}

/// Half-open pixel rectangle clipped to `width` x `height`.
fn clip_roi(left: i64, top: i64, right: i64, bottom: i64, width: usize, height: usize) -> Option<Roi> {
    let left = left.clamp(0, width as i64);
    let top = top.clamp(0, height as i64);
    let right = right.clamp(0, width as i64);
    let bottom = bottom.clamp(0, height as i64);
    if right <= left || bottom <= top {
        return None;
    }
    Roi::new(
        left as i32,
        top as i32,
        (right - left) as u32,
        (bottom - top) as u32,
    )
}

fn note(kind: &str, bbox: Option<Roi>, label: String, clickable: bool) -> Annotation {
    Annotation {
        kind: kind.to_owned(),
        bbox,
        label,
        clickable,
    }
}

fn gray_plane(frame: &FrameView<'_>) -> Vec<u8> {
    gray_plane_with(frame, GRAY_WEIGHTS)
}

fn gray_plane_with(frame: &FrameView<'_>, weights: [u16; 3]) -> Vec<u8> {
    // Widen once per plane. Fixed-size pixels avoid repeated slice checks
    // in the two full-frame passes before flow matching.
    let [wr, wg, wb] = weights.map(u32::from);
    let pixels = frame.pixels.as_chunks::<4>().0;
    let mut gray = vec![0u8; pixels.len()];
    for (output, &[r, g, b, _]) in gray.iter_mut().zip(pixels) {
        *output = ((wr * r as u32 + wg * g as u32 + wb * b as u32) >> 8) as u8;
    }
    gray
}

/// Row-major tile mask. A tile is dirty when more than 5% of its pixels have a
/// gray-level change greater than `threshold` (P8, P12, P13).
fn dirty_tiles(a: &[u8], b: &[u8], width: usize, height: usize, tile: usize, threshold: u8) -> Vec<bool> {
    let across = width.div_ceil(tile);
    let down = height.div_ceil(tile);
    let mut mask = vec![false; across * down];
    for (index, cell) in mask.iter_mut().enumerate() {
        let x0 = (index % across) * tile;
        let y0 = (index / across) * tile;
        let x1 = (x0 + tile).min(width);
        let y1 = (y0 + tile).min(height);
        let area = (x1 - x0) * (y1 - y0);
        let mut changed = 0usize;
        'rows: for y in y0..y1 {
            let row = y * width;
            for (left, right) in a[row + x0..row + x1].iter().zip(&b[row + x0..row + x1]) {
                if left.abs_diff(*right) > threshold {
                    changed += 1;
                }
            }
            // 5% of a 32x32 tile is 51.2 pixels: once 52 changed pixels are
            // seen the verdict is already dirty, so skip the remaining rows.
            if changed * 20 > area {
                break 'rows;
            }
        }
        *cell = changed * 20 > area;
    }
    mask
}

/// Bounding tiles of the 8-connected dirty components, in row-major order of
/// each component's first tile: (left, top, right, bottom) tile indices inclusive.
fn components(dirty: &[bool], across: usize, down: usize) -> Vec<(usize, usize, usize, usize)> {
    let mut seen = vec![false; across * down];
    let mut found = Vec::new();
    for start in 0..across * down {
        if !dirty[start] || seen[start] {
            continue;
        }
        let (mut left, mut top, mut right, mut bottom) = (start % across, start / across, start % across, start / across);
        let mut stack = vec![start];
        seen[start] = true;
        while let Some(index) = stack.pop() {
            let (x, y) = ((index % across) as i64, (index / across) as i64);
            left = left.min(x as usize);
            right = right.max(x as usize);
            top = top.min(y as usize);
            bottom = bottom.max(y as usize);
            for dy in -1..=1 {
                for dx in -1..=1 {
                    let (nx, ny) = (x + dx, y + dy);
                    if nx < 0 || ny < 0 || nx >= across as i64 || ny >= down as i64 {
                        continue;
                    }
                    let next = ny as usize * across + nx as usize;
                    if dirty[next] && !seen[next] {
                        seen[next] = true;
                        stack.push(next);
                    }
                }
            }
        }
        found.push((left, top, right, bottom));
    }
    found
}

/// Force alpha 255 on every pixel. Only `raw` passes the input alpha through,
/// so every copy of input pixels into an output image goes through this.
fn opaque(data: &mut [u8]) {
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
}

struct Canvas {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

impl Canvas {
    fn new(width: usize, height: usize, fill: [u8; 4]) -> Self {
        let mut data = vec![0u8; width * height * 4];
        if fill != [0, 0, 0, 0] {
            for pixel in data.as_chunks_mut::<4>().0 {
                *pixel = fill;
            }
        }
        Self { width, height, data }
    }

    fn from_frame(frame: &FrameView<'_>) -> Self {
        let mut data = frame.pixels.to_vec();
        opaque(&mut data);
        Self {
            width: frame.width as usize,
            height: frame.height as usize,
            data,
        }
    }

    fn put(&mut self, x: i64, y: i64, color: [u8; 3]) {
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 {
            return;
        }
        let i = (y as usize * self.width + x as usize) * 4;
        self.data[i..i + 3].copy_from_slice(&color);
        self.data[i + 3] = 255;
    }

    /// `alpha` is 0..=256; the result is `(base * (256 - alpha) + color * alpha + 128) / 256`.
    fn blend(&mut self, x: i64, y: i64, color: [u8; 3], alpha: u32) {
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 {
            return;
        }
        let i = (y as usize * self.width + x as usize) * 4;
        for channel in 0..3 {
            let base = u32::from(self.data[i + channel]);
            let mixed = (base * (256 - alpha) + u32::from(color[channel]) * alpha + 128) / 256;
            self.data[i + channel] = mixed as u8;
        }
        self.data[i + 3] = 255;
    }

    fn fill_rect(&mut self, x: i64, y: i64, width: i64, height: i64, color: [u8; 3]) {
        if width <= 0 || height <= 0 || self.width == 0 || self.height == 0 {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = x.saturating_add(width).min(self.width as i64);
        let y1 = y.saturating_add(height).min(self.height as i64);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let (ux0, ux1) = (x0 as usize, x1 as usize);
        let (uy0, uy1) = (y0 as usize, y1 as usize);
        let fill = [color[0], color[1], color[2], 255];
        for py in uy0..uy1 {
            let row_start = (py * self.width + ux0) * 4;
            let row_end = (py * self.width + ux1) * 4;
            for pixel in self.data[row_start..row_end].as_chunks_mut::<4>().0 {
                *pixel = fill;
            }
        }
    }

    /// Integer Bresenham line, one pixel per step, clipped to the canvas.
    fn line(&mut self, (x0, y0): (i64, i64), (x1, y1): (i64, i64), color: [u8; 3]) {
        let (mut x, mut y) = (x0, y0);
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut error = dx + dy;
        loop {
            self.put(x, y, color);
            if x == x1 && y == y1 {
                break;
            }
            let doubled = 2 * error;
            if doubled >= dy {
                error += dy;
                x += sx;
            }
            if doubled <= dx {
                error += dx;
                y += sy;
            }
        }
    }

    /// Pixels whose squared distance from the centre lies in `inner..=outer`.
    fn ring(&mut self, cx: i64, cy: i64, inner: i64, outer: i64, color: [u8; 3]) {
        let reach = (outer as f64).sqrt().ceil() as i64;
        for dy in -reach..=reach {
            for dx in -reach..=reach {
                let d = dx * dx + dy * dy;
                if d >= inner && d <= outer {
                    self.put(cx + dx, cy + dy, color);
                }
            }
        }
    }

    fn text(&mut self, x: i64, y: i64, text: &str, scale: u32, color: [u8; 3]) {
        let step = scale as i64;
        for (index, ch) in text.chars().enumerate() {
            let origin = x + index as i64 * GLYPH_ADVANCE as i64 * step;
            for (column, bits) in glyph_columns(ch).iter().enumerate() {
                for row in 0..GLYPH_HEIGHT {
                    if bits & (1 << row) != 0 {
                        self.fill_rect(
                            origin + column as i64 * step,
                            y + row as i64 * step,
                            step,
                            step,
                            color,
                        );
                    }
                }
            }
        }
    }

    /// Black plate with a 2 px margin, then the text. Returns the plate size.
    fn label(&mut self, x: i64, y: i64, text: &str, scale: u32, color: [u8; 3], plate: [u8; 3]) -> (i64, i64) {
        let width = text_width(text, scale) as i64 + 2 * LABEL_PAD;
        let height = GLYPH_HEIGHT as i64 * scale as i64 + 2 * LABEL_PAD;
        self.fill_rect(x, y, width, height, plate);
        self.text(x + LABEL_PAD, y + LABEL_PAD, text, scale, color);
        (width, height)
    }

    fn into_image(self, annotations: Vec<Annotation>) -> EncodedImage {
        EncodedImage {
            width: self.width as u32,
            height: self.height as u32,
            pixels: self.data,
            annotations,
        }
    }
}

// ---------------------------------------------------------------------------
// raw
// ---------------------------------------------------------------------------

fn raw(input: &Input<'_>) -> EncodedImage {
    let frame = input.last();
    let annotations = vec![note(
        "base",
        full_roi(input.width, input.height),
        input.frame_label("raw copy of the latest frame"),
        true,
    )];
    EncodedImage {
        width: frame.width,
        height: frame.height,
        pixels: frame.pixels.to_vec(),
        annotations,
    }
}

// ---------------------------------------------------------------------------
// flow
// ---------------------------------------------------------------------------

/// Sum of absolute gray differences between the window around `(x, y)` in
/// `prev` and the window shifted by `(dx, dy)` in `cur`. Samples are taken at
/// even offsets within `-radius..=radius` on both axes. Returns `None` as soon
/// as the sum exceeds `bound`. The caller includes the uniqueness margin:
/// a runner-up slightly worse than the best still rules out the motion.
fn block_cost(prev: &[u8], cur: &[u8], width: usize, x: usize, y: usize, radius: usize, dx: i32, dy: i32, bound: u32) -> Option<u32> {
    let mut sad = 0u32;
    let mut oy = -(radius as i32);
    while oy <= radius as i32 {
        let p = (y as i32 + oy) as usize * width + x;
        let c = (y as i32 + oy + dy) as usize * width + (x as i32 + dx) as usize;
        let mut ox = -(radius as i32);
        while ox <= radius as i32 {
            sad += u32::from(prev[(p as i32 + ox) as usize].abs_diff(cur[(c as i32 + ox) as usize]));
            if sad > bound {
                return None;
            }
            ox += 2;
        }
        oy += 2;
    }
    Some(sad)
}

/// Best displacement of the window around `(x, y)` from `prev` to `cur`, or
/// `None` when the window is stationary, matches poorly or is ambiguous.
/// Ties go to the first candidate in scan order (`dy` outer, `dx` inner).
fn match_block(prev: &[u8], cur: &[u8], width: usize, x: usize, y: usize, radius: usize, search: usize) -> Option<(i32, i32)> {
    let radius = (radius / 2) * 2;
    let samples = (radius + 1) * (radius + 1);
    let idle_min = ((FLOW_IDLE_MIN * samples + 24) / 25) as u32;
    let residual_max = ((FLOW_RESIDUAL_MAX * samples + 24) / 25) as u32;
    let margin = ((FLOW_UNIQUENESS_MARGIN * samples + 24) / 25) as u32;
    let idle = block_cost(prev, cur, width, x, y, radius, 0, 0, u32::MAX)?;
    if idle < idle_min {
        return None;
    }
    let mut best = idle;
    let mut second = idle;
    let (mut best_x, mut best_y) = (0, 0);
    let reach = search as i32;
    for dy in -reach..=reach {
        for dx in -reach..=reach {
            // Both bounds only decrease. Anything over either cannot affect
            // the winner or the final uniqueness decision.
            let bound = second.min(best + margin);
            let Some(cost) = block_cost(prev, cur, width, x, y, radius, dx, dy, bound) else {
                continue;
            };
            if cost < best {
                second = best;
                best = cost;
                best_x = dx;
                best_y = dy;
            } else if cost < second {
                second = cost;
            }
        }
    }
    let accepted = best <= residual_max && best * 2 < idle && second > best + margin;
    accepted.then_some((best_x, best_y))
}

/// Vertical-only variant of [`match_block`] used by the scroll guard.
fn match_vertical(prev: &[u8], cur: &[u8], width: usize, x: usize, y: usize, radius: usize, search: usize) -> Option<i32> {
    let radius = (radius / 2) * 2;
    let samples = (radius + 1) * (radius + 1);
    let idle_min = ((FLOW_IDLE_MIN * samples + 24) / 25) as u32;
    let residual_max = ((FLOW_RESIDUAL_MAX * samples + 24) / 25) as u32;
    let margin = ((FLOW_UNIQUENESS_MARGIN * samples + 24) / 25) as u32;
    let idle = block_cost(prev, cur, width, x, y, radius, 0, 0, u32::MAX)?;
    if idle < idle_min {
        return None;
    }
    let mut best = idle;
    let mut second = idle;
    let mut best_y = 0;
    let reach = search as i32;
    for dy in -reach..=reach {
        let bound = second.min(best + margin);
        let Some(cost) = block_cost(prev, cur, width, x, y, radius, 0, dy, bound) else {
            continue;
        };
        if cost < best {
            second = best;
            best = cost;
            best_y = dy;
        } else if cost < second {
            second = cost;
        }
    }
    let accepted = best <= residual_max && best * 2 < idle && second > best + margin;
    accepted.then_some(best_y)
}

fn flow(input: &Input<'_>, p: &FlowParams) -> Result<EncodedImage, EncodeError> {
    check("flow.grid_step_px", p.grid_step_px >= 1, "must be at least 1")?;
    check("flow.match_radius_px", (1..=32).contains(&p.match_radius_px), "must be in 1..=32")?;
    check("flow.search_radius_px", p.search_radius_px <= 64, "must be at most 64")?;
    check(
        "flow.arrow_scale",
        p.arrow_scale.is_finite() && p.arrow_scale > 0.0 && p.arrow_scale <= 16.0,
        "must be finite and in (0, 16]",
    )?;
    check("flow.max_arrows", p.max_arrows <= 4096, "must be at most 4096")?;
    check("flow.min_motion_px", p.min_motion_px <= 64, "must be at most 64")?;

    let (width, height) = (input.width, input.height);
    let count = input.frames.len();
    let (before, latest) = (&input.frames[count - 2], &input.frames[count - 1]);
    let prev = gray_plane(before);
    let cur = gray_plane(latest);
    let dirty = dirty_tiles(&prev, &cur, width, height, TILE_PX, DIFF_THRESHOLD);
    let across = width.div_ceil(TILE_PX);
    let radius = p.match_radius_px as usize;
    let search = p.search_radius_px as usize;
    let margin = radius + search;
    let step = p.grid_step_px as usize;
    let min_motion = p.min_motion_px as i32;

    // (scan index, x, y, dx, dy) of every accepted lattice point.
    let mut found: Vec<(usize, i32, i32, i32, i32)> = Vec::new();
    if width > 2 * margin && height > 2 * margin {
        let mut y = margin;
        while y + margin < height {
            let mut x = margin;
            while x + margin < width {
                if dirty[(y / TILE_PX) * across + x / TILE_PX]
                    && let Some((dx, dy)) = match_block(&prev, &cur, width, x, y, radius, search)
                    && dx * dx + dy * dy >= min_motion * min_motion
                {
                    found.push((found.len(), x as i32, y as i32, dx, dy));
                }
                x += step;
            }
            y += step;
        }
    }

    let mut ranked: Vec<usize> = (0..found.len()).collect();
    ranked.sort_by(|&a, &b| {
        let (ax, ay, bx, by) = (found[a].3, found[a].4, found[b].3, found[b].4);
        (bx * bx + by * by)
            .cmp(&(ax * ax + ay * ay))
            .then(a.cmp(&b))
    });
    ranked.truncate(p.max_arrows as usize);
    ranked.sort_unstable();

    let elapsed = latest.captured_us.saturating_sub(before.captured_us);
    let mut canvas = Canvas::from_frame(latest);
    let mut annotations = vec![note(
        "base",
        full_roi(width, height),
        input.frame_label(&format!(
            "latest frame with flow arrows of seq={} -> seq={} (dt={}us)",
            before.sequence, latest.sequence, elapsed
        )),
        true,
    )];
    for (order, &index) in ranked.iter().enumerate() {
        let (_, x, y, dx, dy) = found[index];
        let tip_x = x + (f64::from(dx) * f64::from(p.arrow_scale)).round() as i32;
        let tip_y = y + (f64::from(dy) * f64::from(p.arrow_scale)).round() as i32;
        let (vx, vy) = (tip_x - x, tip_y - y);
        if vx == 0 && vy == 0 {
            continue;
        }
        let (tip_x, tip_y) = (i64::from(tip_x), i64::from(tip_y));
        let (x, y) = (i64::from(x), i64::from(y));
        canvas.line((x, y), (tip_x, tip_y), ARROW_COLOR);
        canvas.line(
            (tip_x, tip_y),
            (tip_x - i64::from(vx + vy) / 3, tip_y - i64::from(vy - vx) / 3),
            ARROW_COLOR,
        );
        canvas.line(
            (tip_x, tip_y),
            (tip_x - i64::from(vx - vy) / 3, tip_y - i64::from(vy + vx) / 3),
            ARROW_COLOR,
        );
        canvas.ring(x, y, 0, ARROW_ORIGIN_RADIUS * ARROW_ORIGIN_RADIUS, ARROW_ORIGIN_COLOR);
        // Speed comes from the measured displacement, never from the scaled arrow.
        let speed = if elapsed > 0 {
            f64::from(dx * dx + dy * dy).sqrt() * 1e6 / elapsed as f64
        } else {
            0.0
        };
        annotations.push(note(
            "flow_arrow",
            clip_roi(
                x.min(tip_x) - ARROW_ORIGIN_RADIUS,
                y.min(tip_y) - ARROW_ORIGIN_RADIUS,
                x.max(tip_x) + ARROW_ORIGIN_RADIUS + 1,
                y.max(tip_y) + ARROW_ORIGIN_RADIUS + 1,
                width,
                height,
            ),
            format!(
                "flow arrow #{}: ({x},{y})->({tip_x},{tip_y}) dx={dx:+} dy={dy:+} v={speed:.1}px/s scale={:.2}",
                order + 1,
                p.arrow_scale
            ),
            false,
        ));
    }
    Ok(canvas.into_image(annotations))
}

// ---------------------------------------------------------------------------
// rgb
// ---------------------------------------------------------------------------

fn rgb(input: &Input<'_>, p: &RgbParams) -> Result<EncodedImage, EncodeError> {
    let sum: u32 = p.gray_weights.iter().map(|w| u32::from(*w)).sum();
    check("rgb.gray_weights", sum == 256, "weights must sum to 256")?;
    let count = input.frames.len();
    let picks = [0, count / 2, count - 1];
    let planes = picks.map(|k| gray_plane_with(&input.frames[k], p.gray_weights));
    let mut data = vec![255u8; input.width * input.height * 4];
    for (i, pixel) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        pixel[0] = planes[0][i];
        pixel[1] = planes[1][i];
        pixel[2] = planes[2][i];
    }
    let label = format!(
        "R=seq {} ({}), G=seq {} ({}), B=seq {} ({}); static areas have R=G=B",
        input.frames[picks[0]].sequence,
        relative(input.frames[picks[0]].captured_us, input.t0()),
        input.frames[picks[1]].sequence,
        relative(input.frames[picks[1]].captured_us, input.t0()),
        input.frames[picks[2]].sequence,
        relative(input.frames[picks[2]].captured_us, input.t0()),
    );
    Ok(EncodedImage {
        width: input.width as u32,
        height: input.height as u32,
        pixels: data,
        annotations: vec![note("base", full_roi(input.width, input.height), label, true)],
    })
}

// ---------------------------------------------------------------------------
// rank
// ---------------------------------------------------------------------------

fn rank(input: &Input<'_>, p: &RankParams) -> Result<EncodedImage, EncodeError> {
    let count = input.frames.len();
    let window = if p.frames == 0 { count } else { p.frames };
    check("rank.frames", window >= 2, "must be 0 (all frames) or at least 2")?;
    if count < window {
        return Err(EncodeError::TooFewFrames {
            format: Encoding::Rank,
            needed: window,
            got: count,
        });
    }
    let alphas: Vec<f64> = match &p.weights {
        RankWeights::Linear => (0..window)
            .map(|k| 2.0 * k as f64 - (window as f64 - 1.0))
            .collect(),
        RankWeights::Custom(weights) => {
            check("rank.weights", weights.len() == window, "one weight per frame of the window is required")?;
            let finite = weights.iter().all(|w| w.is_finite());
            let rising = weights.windows(2).all(|pair| pair[1] >= pair[0]);
            let sum: f64 = weights.iter().map(|w| f64::from(*w)).sum();
            let crosses = weights.first().is_some_and(|w| *w < 0.0) && weights.last().is_some_and(|w| *w > 0.0);
            check(
                "rank.weights",
                finite && rising && crosses && sum.abs() <= 1e-4,
                "weights must be finite, non-decreasing, cross zero and sum to 0 (|sum| <= 1e-4)",
            )?;
            weights.iter().map(|w| f64::from(*w)).collect()
        }
    };
    let norm: f64 = alphas.iter().map(|a| a.abs()).sum();
    // The accumulator holds |alpha| * 255 per weight, so this bound keeps it inside i32.
    check("rank.weights", norm <= 8_000_000.0, "the sum of absolute weights must not exceed 8000000")?;
    let start = count - window;
    let pixels = input.width * input.height;
    let mut data = vec![255u8; pixels * 4];
    // Frame by frame, each element accumulates in frame order: k = 0, 1, ..., T - 1.
    if alphas.iter().all(|a| a.fract() == 0.0) {
        // Integer weights: the weighted sum is exact.
        let mut sums = vec![0i32; pixels * 3];
        for (k, alpha) in alphas.iter().enumerate() {
            let alpha = *alpha as i32;
            for (sum, pixel) in sums.chunks_exact_mut(3).zip(input.frames[start + k].pixels.chunks_exact(4)) {
                sum[0] += alpha * i32::from(pixel[0]);
                sum[1] += alpha * i32::from(pixel[1]);
                sum[2] += alpha * i32::from(pixel[2]);
            }
        }
        for (pixel, sum) in data.chunks_exact_mut(4).zip(sums.chunks_exact(3)) {
            for channel in 0..3 {
                pixel[channel] = (128.0 + f64::from(sum[channel]) * 2.0 / norm + 0.5).floor().clamp(0.0, 255.0) as u8;
            }
        }
    } else {
        let mut sums = vec![0.0f64; pixels * 3];
        for (k, alpha) in alphas.iter().enumerate() {
            for (sum, pixel) in sums.chunks_exact_mut(3).zip(input.frames[start + k].pixels.chunks_exact(4)) {
                sum[0] += alpha * f64::from(pixel[0]);
                sum[1] += alpha * f64::from(pixel[1]);
                sum[2] += alpha * f64::from(pixel[2]);
            }
        }
        for (pixel, sum) in data.chunks_exact_mut(4).zip(sums.chunks_exact(3)) {
            for channel in 0..3 {
                pixel[channel] = (128.0 + sum[channel] * 2.0 / norm + 0.5).floor().clamp(0.0, 255.0) as u8;
            }
        }
    }
    let label = input.frame_label(&format!(
        "rank-pooled dynamic image of {window} frames (seq {}..{}); mid-gray is static, bright is a leading edge, dark a trailing edge",
        input.frames[start].sequence,
        input.frames[count - 1].sequence
    ));
    Ok(EncodedImage {
        width: input.width as u32,
        height: input.height as u32,
        pixels: data,
        annotations: vec![note("base", full_roi(input.width, input.height), label, false)],
    })
}

// ---------------------------------------------------------------------------
// slit
// ---------------------------------------------------------------------------

/// Inclusive pixel bounds of everything that changed between consecutive
/// frames; the whole frame when nothing changed.
fn active_region(input: &Input<'_>) -> (usize, usize, usize, usize) {
    let (width, height) = (input.width, input.height);
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0usize, 0usize);
    let mut prev = gray_plane(&input.frames[0]);
    for frame in &input.frames[1..] {
        let cur = gray_plane(frame);
        for (i, (a, b)) in prev.iter().zip(&cur).enumerate() {
            if a.abs_diff(*b) > DIFF_THRESHOLD {
                let (x, y) = (i % width, i / width);
                left = left.min(x);
                right = right.max(x);
                top = top.min(y);
                bottom = bottom.max(y);
            }
        }
        prev = cur;
    }
    if left > right {
        (0, 0, width - 1, height - 1)
    } else {
        (left, top, right, bottom)
    }
}

fn slit(input: &Input<'_>, p: &SlitParams) -> Result<EncodedImage, EncodeError> {
    check("slit.band_px", (1..=512).contains(&p.band_px), "must be in 1..=512")?;
    check("slit.sample_rate_hz", (1..=1000).contains(&p.sample_rate_hz), "must be in 1..=1000")?;
    let (width, height) = (input.width, input.height);
    let band = p.band_px as usize;
    let t0 = input.t0();

    // One frame per time slot; a later frame of the same slot replaces an earlier one.
    let mut slots = vec![None; band];
    for (k, frame) in input.frames.iter().enumerate() {
        let column = (u128::from(frame.captured_us - t0) * u128::from(p.sample_rate_hz) / 1_000_000) as usize;
        if column < band {
            slots[column] = Some(k);
        }
    }
    let missing = slots.iter().filter(|slot| slot.is_none()).count();

    let (left, top, right, bottom) = active_region(input);
    let (line_x, line_y) = match p.position {
        SlitPosition::ActiveCenter => ((left + right) / 2, (top + bottom) / 2),
        SlitPosition::Fixed(value) => ((value as usize).min(width - 1), (value as usize).min(height - 1)),
    };
    let latest = input.last();
    let span = format!("{:.3}s", band as f64 / f64::from(p.sample_rate_hz));
    let detail = |direction: &str, line: usize| {
        format!(
            "slit {direction} band, {band} px = {span} at {} Hz, line at {line}, {missing} missing columns (magenta)",
            p.sample_rate_hz
        )
    };

    let mut canvas;
    let band_roi;
    let label;
    match p.axis {
        SlitAxis::YT => {
            canvas = Canvas::new(width + band, height, [SLIT_MISSING[0], SLIT_MISSING[1], SLIT_MISSING[2], 255]);
            let stride = (width + band) * 4;
            for (y, row) in canvas.data.chunks_exact_mut(stride).enumerate() {
                row[..width * 4].copy_from_slice(&latest.pixels[y * width * 4..(y + 1) * width * 4]);
                opaque(&mut row[..width * 4]);
                for (column, slot) in slots.iter().enumerate() {
                    let i = (y * width + line_x) * 4;
                    let source = match slot {
                        Some(k) => &input.frames[*k].pixels[i..i + 3],
                        None => &SLIT_MISSING,
                    };
                    row[(width + column) * 4..(width + column) * 4 + 3].copy_from_slice(source);
                }
            }
            band_roi = clip_roi(width as i64, 0, (width + band) as i64, height as i64, width + band, height);
            label = detail("Y-T, time left to right", line_x);
        }
        SlitAxis::XT => {
            canvas = Canvas::new(width, height + band, [SLIT_MISSING[0], SLIT_MISSING[1], SLIT_MISSING[2], 255]);
            canvas.data[..height * width * 4].copy_from_slice(&latest.pixels[..height * width * 4]);
            opaque(&mut canvas.data[..height * width * 4]);
            for (row_index, slot) in slots.iter().enumerate() {
                let row = &mut canvas.data[(height + row_index) * width * 4..(height + row_index + 1) * width * 4];
                match slot {
                    Some(k) => {
                        let source = &input.frames[*k].pixels[line_y * width * 4..(line_y + 1) * width * 4];
                        for (dst, src) in row.chunks_exact_mut(4).zip(source.chunks_exact(4)) {
                            dst[..3].copy_from_slice(&src[..3]);
                            dst[3] = 255;
                        }
                    }
                    None => {
                        for dst in row.chunks_exact_mut(4) {
                            dst[..3].copy_from_slice(&SLIT_MISSING);
                            dst[3] = 255;
                        }
                    }
                }
            }
            band_roi = clip_roi(0, height as i64, width as i64, (height + band) as i64, width, height + band);
            label = detail("X-T, time top to bottom", line_y);
        }
    }
    let annotations = vec![
        note("base", full_roi(width, height), input.frame_label("latest frame"), true),
        note("slit_band", band_roi, label, false),
    ];
    Ok(canvas.into_image(annotations))
}

// ---------------------------------------------------------------------------
// boxes
// ---------------------------------------------------------------------------

fn draw_box(canvas: &mut Canvas, rect: (usize, usize, usize, usize), style: BoxStyle) {
    let (x0, y0, x1, y1) = (rect.0 as i64, rect.1 as i64, rect.2 as i64, rect.3 as i64);
    for y in y0..y1 {
        for x in x0..x1 {
            let horizontal = y < y0 + BOX_BORDER || y >= y1 - BOX_BORDER;
            let vertical = x < x0 + BOX_BORDER || x >= x1 - BOX_BORDER;
            if !horizontal && !vertical {
                continue;
            }
            if style.dashed {
                // Corners belong to the horizontal edges.
                let along = if horizontal { x - x0 } else { y - y0 };
                if (along / BOX_DASH) % 2 != 0 {
                    continue;
                }
            }
            canvas.put(x, y, style.color);
        }
    }
}

fn boxes(input: &Input<'_>, p: &BoxesParams) -> Result<EncodedImage, EncodeError> {
    check("boxes.window_ms", p.window_ms >= 1, "must be at least 1")?;
    check("boxes.styles", !p.styles.is_empty(), "at least one style is required")?;
    check("boxes.max_boxes", (1..=64).contains(&p.max_boxes), "must be in 1..=64")?;
    check("boxes.tile_px", (8..=256).contains(&p.tile_px), "must be in 8..=256")?;
    check("boxes.thumb_px", (16..=512).contains(&p.thumb_px), "must be in 16..=512")?;

    let (width, height) = (input.width, input.height);
    let tile = p.tile_px as usize;
    let (across, down) = (width.div_ceil(tile), height.div_ceil(tile));
    let last_time = input.last().captured_us;
    let window_start = last_time.saturating_sub(u64::from(p.window_ms) * 1000);

    // (later frame of the pair, x0, y0, x1, y1) with half-open pixel bounds.
    let mut found: Vec<(usize, usize, usize, usize, usize)> = Vec::new();
    let mut prev = gray_plane(&input.frames[0]);
    for k in 1..input.frames.len() {
        let cur = gray_plane(&input.frames[k]);
        if input.frames[k].captured_us >= window_start {
            let dirty = dirty_tiles(&prev, &cur, width, height, tile, DIFF_THRESHOLD);
            let rects = if p.split_regions {
                components(&dirty, across, down)
            } else {
                let mut bounds: Option<(usize, usize, usize, usize)> = None;
                for (index, &is_dirty) in dirty.iter().enumerate() {
                    if is_dirty {
                        let (x, y) = (index % across, index / across);
                        bounds = Some(match bounds {
                            None => (x, y, x, y),
                            Some((l, t, r, b)) => (l.min(x), t.min(y), r.max(x), b.max(y)),
                        });
                    }
                }
                bounds.into_iter().collect()
            };
            for (l, t, r, b) in rects {
                found.push((
                    k,
                    l * tile,
                    t * tile,
                    ((r + 1) * tile).min(width),
                    ((b + 1) * tile).min(height),
                ));
            }
        }
        prev = cur;
    }
    if found.len() > p.max_boxes as usize {
        found.drain(..found.len() - p.max_boxes as usize);
    }

    let latest = input.last();
    let mut annotations = vec![note(
        "base",
        full_roi(width, height),
        input.frame_label(&format!("latest frame with {} numbered change box(es)", found.len())),
        true,
    )];
    let (out_width, out_height) = match p.layout {
        BoxesLayout::Overlay => (width, height),
        BoxesLayout::Ribbon => {
            let cell = p.thumb_px as usize;
            let per_row = ((width + RIBBON_GAP) / (cell + RIBBON_GAP)).max(1);
            let rows = found.len().div_ceil(per_row);
            let ribbon = if found.is_empty() {
                0
            } else {
                rows * (cell + RIBBON_GAP) + RIBBON_GAP
            };
            (width, height + ribbon)
        }
    };

    let mut canvas = match p.layout {
        BoxesLayout::Overlay => Canvas::from_frame(latest),
        BoxesLayout::Ribbon => {
            let mut canvas = Canvas::new(out_width, out_height, [0, 0, 0, 255]);
            canvas.data[..height * width * 4].copy_from_slice(&latest.pixels[..height * width * 4]);
            opaque(&mut canvas.data[..height * width * 4]);
            canvas
        }
    };

    let mut placed: Vec<(i64, i64, i64, i64)> = Vec::new();
    let mut drawn: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (index, &(frame, x0, y0, x1, y1)) in found.iter().enumerate() {
        let number = index + 1;
        let style = p.styles[index % p.styles.len()];
        let text = format!("[{number}]");
        let time = relative(input.frames[frame].captured_us, input.t0());
        match p.layout {
            BoxesLayout::Overlay => {
                // A box that repeats an earlier rect is inset by one border
                // width per repetition so that both borders stay visible.
                let repeats = drawn.iter().filter(|&&rect| rect == (x0, y0, x1, y1)).count();
                let inset = (BOX_BORDER * repeats as i64) as usize;
                let fits = x1 - x0 >= 2 * inset + 2 * BOX_BORDER as usize && y1 - y0 >= 2 * inset + 2 * BOX_BORDER as usize;
                let inset = if fits { inset } else { 0 };
                drawn.push((x0, y0, x1, y1));
                draw_box(&mut canvas, (x0 + inset, y0 + inset, x1 - inset, y1 - inset), style);
                let (l, t, r, b) = ((x0 + inset) as i64, (y0 + inset) as i64, (x1 - inset) as i64, (y1 - inset) as i64);
                let label_w = text_width(&text, 1) as i64 + 2 * LABEL_PAD;
                let label_h = GLYPH_HEIGHT as i64 + 2 * LABEL_PAD;
                let candidates = [
                    (l, t - label_h),
                    (l, b),
                    (r - label_w, t - label_h),
                    (r - label_w, b),
                    (l, t),
                ];
                let free = |x: i64, y: i64| {
                    x >= 0
                        && y >= 0
                        && x + label_w <= out_width as i64
                        && y + label_h <= out_height as i64
                        && !placed
                            .iter()
                            .any(|&(pl, pt, pr, pb)| x < pr && x + label_w > pl && y < pb && y + label_h > pt)
                };
                let (lx, ly) = candidates
                    .iter()
                    .copied()
                    .find(|&(x, y)| free(x, y))
                    .unwrap_or((l, t));
                canvas.label(lx, ly, &text, 1, WHITE, BLACK);
                placed.push((lx, ly, lx + label_w, ly + label_h));
                annotations.push(note(
                    "change_box",
                    clip_roi(l, t, r, b, out_width, out_height),
                    format!("change [{number}] at {time} (frame seq {}), {x0},{y0} {x1},{y1}", input.frames[frame].sequence),
                    false,
                ));
                annotations.push(note(
                    "change_label",
                    clip_roi(lx, ly, lx + label_w, ly + label_h, out_width, out_height),
                    format!("label of change [{number}]"),
                    false,
                ));
            }
            BoxesLayout::Ribbon => {
                let cell = p.thumb_px as usize;
                let per_row = ((width + RIBBON_GAP) / (cell + RIBBON_GAP)).max(1);
                let cx = (index % per_row) * (cell + RIBBON_GAP) + RIBBON_GAP;
                let cy = height + RIBBON_GAP + (index / per_row) * (cell + RIBBON_GAP);
                // Square crop centred on the box, shifted to stay inside the frame.
                let side = (x1 - x0).max(y1 - y0).min(width).min(height);
                let sx = ((x0 + x1) / 2).saturating_sub(side / 2).min(width - side);
                let sy = ((y0 + y1) / 2).saturating_sub(side / 2).min(height - side);
                let source = &input.frames[frame];
                for v in 0..cell {
                    for u in 0..cell {
                        let i = ((sy + u * side / cell) * width + sx + v * side / cell) * 4;
                        canvas.put(
                            (cx + v) as i64,
                            (cy + u) as i64,
                            [source.pixels[i], source.pixels[i + 1], source.pixels[i + 2]],
                        );
                    }
                }
                draw_box(&mut canvas, (cx, cy, cx + cell, cy + cell), style);
                let (label_w, label_h) = canvas.label(cx as i64, cy as i64, &text, 1, WHITE, BLACK);
                annotations.push(note(
                    "change_region",
                    clip_roi(x0 as i64, y0 as i64, x1 as i64, y1 as i64, out_width, out_height),
                    format!("change [{number}] at {time} (frame seq {}), {x0},{y0} {x1},{y1}; thumbnail {number} below", input.frames[frame].sequence),
                    true,
                ));
                annotations.push(note(
                    "change_thumb",
                    clip_roi(cx as i64, cy as i64, (cx + cell) as i64, (cy + cell) as i64, out_width, out_height),
                    format!("thumbnail of change [{number}], cropped from frame seq {}", input.frames[frame].sequence),
                    false,
                ));
                annotations.push(note(
                    "change_label",
                    clip_roi(cx as i64, cy as i64, cx as i64 + label_w, cy as i64 + label_h, out_width, out_height),
                    format!("label of change [{number}]"),
                    false,
                ));
            }
        }
    }
    Ok(canvas.into_image(annotations))
}

// ---------------------------------------------------------------------------
// glyph
// ---------------------------------------------------------------------------

fn glyph(input: &Input<'_>, p: &GlyphParams, events: &[InteractionEvent]) -> Result<EncodedImage, EncodeError> {
    check("glyph.window_ms", p.window_ms >= 1, "must be at least 1")?;
    let (width, height) = (input.width, input.height);
    let now = input.last().captured_us;
    let window_us = u64::from(p.window_ms) * 1000;
    let start = now.saturating_sub(window_us);

    let mut visible: Vec<&InteractionEvent> = events
        .iter()
        .filter(|event| {
            let inside = event.x >= 0
                && event.y >= 0
                && (event.x as usize) < width
                && (event.y as usize) < height;
            let timed = event.at_us >= start && event.at_us <= now;
            let shown = match event.kind {
                InteractionKind::Move => p.show_move,
                InteractionKind::Click | InteractionKind::DoubleClick => p.show_click,
                InteractionKind::Hover => p.show_hover,
                InteractionKind::Key | InteractionKind::Text => p.show_keys,
                InteractionKind::Voice => p.show_voice,
            };
            timed && shown && (inside || event.kind == InteractionKind::Voice)
        })
        .collect();
    visible.sort_by_key(|event| event.at_us);

    let mut canvas = Canvas::from_frame(input.last());
    let mut annotations = vec![note(
        "base",
        full_roi(width, height),
        input.frame_label(&format!("latest frame with {} interaction glyph(s)", visible.len())),
        true,
    )];
    let when = |event: &InteractionEvent| relative(event.at_us, now);
    // Badges are placed in event order and drawn after every other glyph, so
    // that no connector line crosses a badge plate.
    let mut badges: Vec<(i64, i64, i64, i64, String, (i64, i64))> = Vec::new();
    // The idle voice bar goes down before every other glyph so that it never
    // hides an earlier glyph; spans follow in event order, the tick goes last.
    let has_voice = visible.iter().any(|event| event.kind == InteractionKind::Voice);
    if has_voice {
        canvas.fill_rect(0, 0, width as i64, VOICE_BAR, VOICE_IDLE);
    }

    for event in &visible {
        let (x, y) = (i64::from(event.x), i64::from(event.y));
        match event.kind {
            InteractionKind::Move => {
                let age = now - event.at_us;
                let fresh = 256 - (u128::from(age) * 256 / u128::from(window_us)) as u32;
                let alpha = 64 + fresh * 191 / 256;
                let reach = ARROW_ORIGIN_RADIUS;
                for dy in -reach..=reach {
                    for dx in -reach..=reach {
                        if dx * dx + dy * dy <= reach * reach {
                            canvas.blend(x + dx, y + dy, MOVE_COLOR, alpha);
                        }
                    }
                }
                annotations.push(note(
                    "glyph_move",
                    clip_roi(x - reach, y - reach, x + reach + 1, y + reach + 1, width, height),
                    format!("mouse move at ({x},{y}) {}", when(event)),
                    false,
                ));
            }
            InteractionKind::Click => {
                canvas.ring(x, y, 25, 49, CLICK_COLOR);
                annotations.push(note(
                    "glyph_click",
                    clip_roi(x - 7, y - 7, x + 8, y + 8, width, height),
                    format!("left click at ({x},{y}) {}", when(event)),
                    false,
                ));
            }
            InteractionKind::DoubleClick => {
                canvas.ring(x, y, 25, 49, CLICK_COLOR);
                canvas.ring(x, y, 100, 144, CLICK_COLOR);
                annotations.push(note(
                    "glyph_double_click",
                    clip_roi(x - 12, y - 12, x + 13, y + 13, width, height),
                    format!("double click at ({x},{y}) {}", when(event)),
                    false,
                ));
            }
            InteractionKind::Hover => {
                for offset in -HOVER_HALF..=HOVER_HALF {
                    let on_h = (offset + HOVER_HALF) / HOVER_DASH % 2 == 0;
                    let on_v = (offset + HOVER_HALF) / HOVER_DASH % 2 == 0;
                    if on_h {
                        canvas.put(x + offset, y - HOVER_HALF, HOVER_COLOR);
                        canvas.put(x + offset, y + HOVER_HALF, HOVER_COLOR);
                    }
                    if on_v {
                        canvas.put(x - HOVER_HALF, y + offset, HOVER_COLOR);
                        canvas.put(x + HOVER_HALF, y + offset, HOVER_COLOR);
                    }
                }
                annotations.push(note(
                    "glyph_hover",
                    clip_roi(x - HOVER_HALF, y - HOVER_HALF, x + HOVER_HALF + 1, y + HOVER_HALF + 1, width, height),
                    format!("hover at ({x},{y}) {}", when(event)),
                    false,
                ));
            }
            InteractionKind::Key | InteractionKind::Text => {
                let typed = event.text.as_deref().unwrap_or("");
                let mut shown: String = typed.chars().take(TEXT_LIMIT).collect();
                if typed.chars().count() > TEXT_LIMIT {
                    shown.push_str("...");
                }
                let text = match event.kind {
                    InteractionKind::Key => format!("[{shown}]"),
                    _ => format!("[type: {shown}]"),
                };
                let badge_w = text_width(&text, 1) as i64 + 2 * LABEL_PAD;
                let badge_h = GLYPH_HEIGHT as i64 + 2 * LABEL_PAD;
                let mut bx = x + BADGE_DX;
                if bx + badge_w > width as i64 {
                    bx = (x - BADGE_DX - badge_w).max(0);
                }
                let mut by = (y + BADGE_DY).clamp(0, (height as i64 - badge_h).max(0));
                // Stack below every badge already placed at this spot.
                for _ in 0..badges.len() {
                    let lowest = badges
                        .iter()
                        .filter(|&&(l, t, r, b, _, _)| bx < r && bx + badge_w > l && by < b && by + badge_h > t)
                        .map(|&(_, _, _, b, _, _)| b)
                        .max();
                    match lowest {
                        Some(bottom) if bottom + badge_h <= height as i64 => by = bottom,
                        _ => break,
                    }
                }
                badges.push((bx, by, bx + badge_w, by + badge_h, text, (x, y)));
                let (kind, what) = match event.kind {
                    InteractionKind::Key => ("glyph_key", "key"),
                    _ => ("glyph_text", "typed text"),
                };
                annotations.push(note(
                    kind,
                    clip_roi(bx, by, bx + badge_w, by + badge_h, width, height),
                    format!("{what} {shown:?} at ({x},{y}) {}", when(event)),
                    false,
                ));
            }
            InteractionKind::Voice => {
                let end = event.until_us.unwrap_or(now).min(now);
                let x_start = (u128::from(event.at_us - start) * width as u128 / u128::from(window_us)) as i64;
                let x_start = x_start.min(width as i64 - 1);
                let x_end = if end >= now {
                    width as i64
                } else {
                    (u128::from(end.saturating_sub(start)) * width as u128)
                        .div_ceil(u128::from(window_us)) as i64
                };
                let x_end = x_end.clamp(x_start + 1, width as i64);
                canvas.fill_rect(x_start, 0, x_end - x_start, VOICE_BAR, VOICE_ACTIVE);
                let ongoing = event.until_us.is_none_or(|until| until >= now);
                annotations.push(note(
                    "glyph_voice",
                    clip_roi(x_start, 0, x_end, VOICE_BAR, width, height),
                    format!(
                        "voice {} to {} (frame is at +0.000s)",
                        when(event),
                        if ongoing {
                            "now".to_owned()
                        } else {
                            relative(end, now)
                        }
                    ),
                    false,
                ));
            }
        }
    }
    for &(bx, by, right, bottom, _, (x, y)) in &badges {
        // Connector from the anchor to the nearest badge edge.
        canvas.line((x, y), (x.clamp(bx, right - 1), y.clamp(by, bottom - 1)), WHITE);
    }
    for &(bx, by, _, _, ref text, _) in &badges {
        canvas.label(bx, by, text, 1, WHITE, BLACK);
    }
    if has_voice {
        // The right end of the bar is the capture time of the latest frame.
        canvas.fill_rect(width as i64 - 1, 0, 1, VOICE_BAR, WHITE);
    }
    Ok(canvas.into_image(annotations))
}

// ---------------------------------------------------------------------------
// trail
// ---------------------------------------------------------------------------

struct Guard {
    direction: i64,
    mean_step: f64,
    moved: usize,
    total: usize,
}

/// Fraction of a coarse block lattice that is displaced vertically between
/// two gray planes, with the direction and mean step of the displaced blocks.
fn vertical_shift(prev: &[u8], cur: &[u8], width: usize, height: usize, search: usize) -> Option<(i64, f64, usize, usize)> {
    let margin = GUARD_RADIUS + search;
    if width <= 2 * margin || height <= 2 * margin {
        return None;
    }
    let mut moved = 0usize;
    let mut total = 0usize;
    let mut sum = 0i64;
    let mut distance = 0i64;
    let mut y = margin;
    while y + margin < height {
        let mut x = margin;
        while x + margin < width {
            total += 1;
            if let Some(dy) = match_vertical(prev, cur, width, x, y, GUARD_RADIUS, search)
                && dy.abs() >= GUARD_MIN_MOTION
            {
                moved += 1;
                sum += i64::from(dy);
                distance += i64::from(dy.abs());
            }
            x += GUARD_STEP;
        }
        y += GUARD_STEP;
    }
    (total > 0 && moved > 0 && sum != 0).then(|| {
        (
            sum.signum(),
            distance as f64 / moved as f64,
            moved,
            total,
        )
    })
}

fn ghost_layer(canvas: &mut Canvas, current: &[u8], history: &[u8], tau: u8, weight: f32, tint: [u8; 3], strength: f32) -> Option<Roi> {
    let alpha = (f64::from(weight) * 256.0).round() as u32;
    let pull = (f64::from(strength) * 256.0).round() as u32;
    let (mut left, mut top, mut right, mut bottom) = (canvas.width, canvas.height, 0usize, 0usize);
    for (i, (now, past)) in current.chunks_exact(4).zip(history.chunks_exact(4)).enumerate() {
        let difference = now[0].abs_diff(past[0]).max(now[1].abs_diff(past[1])).max(now[2].abs_diff(past[2]));
        if difference <= tau {
            continue;
        }
        for channel in 0..3 {
            let tinted = (u32::from(past[channel]) * (256 - pull) + u32::from(tint[channel]) * pull + 128) / 256;
            let mixed = (u32::from(now[channel]) * (256 - alpha) + tinted * alpha + 128) / 256;
            canvas.data[i * 4 + channel] = mixed as u8;
        }
        let (x, y) = (i % canvas.width, i / canvas.width);
        left = left.min(x);
        right = right.max(x);
        top = top.min(y);
        bottom = bottom.max(y);
    }
    clip_roi(
        left as i64,
        top as i64,
        right as i64 + 1,
        bottom as i64 + 1,
        canvas.width,
        canvas.height,
    )
}

fn trail(input: &Input<'_>, p: &TrailParams) -> Result<EncodedImage, EncodeError> {
    check("trail.tau", p.tau >= 1, "must be at least 1")?;
    check("trail.weight_t2", (0.0..=1.0).contains(&p.weight_t2), "must be in 0..=1")?;
    check("trail.weight_t1", (0.0..=1.0).contains(&p.weight_t1), "must be in 0..=1")?;
    check("trail.tint_strength", (0.0..=1.0).contains(&p.tint_strength), "must be in 0..=1")?;
    check(
        "trail.scroll_guard_ratio",
        p.scroll_guard_ratio.is_finite() && p.scroll_guard_ratio > 0.0 && p.scroll_guard_ratio <= 1.0,
        "must be finite and in (0, 1]",
    )?;
    check(
        "trail.scroll_arrow_gain",
        p.scroll_arrow_gain.is_finite() && p.scroll_arrow_gain > 0.0,
        "must be finite and greater than 0",
    )?;
    check("trail.scroll_search_px", p.scroll_search_px <= 256, "must be at most 256")?;

    let (width, height) = (input.width, input.height);
    let count = input.frames.len();
    let (older, before, latest) = (&input.frames[count - 3], &input.frames[count - 2], &input.frames[count - 1]);
    let search = p.scroll_search_px as usize;
    let g2 = gray_plane(older);
    let g1 = gray_plane(before);
    let g0 = gray_plane(latest);
    // The guard looks at the latest step first, then at the step before it,
    // because either one smears the whole page.
    let guard = vertical_shift(&g1, &g0, width, height, search)
        .filter(|&(_, _, moved, total)| moved as f64 / total as f64 > f64::from(p.scroll_guard_ratio))
        .or_else(|| {
            vertical_shift(&g2, &g1, width, height, search)
                .filter(|&(_, _, moved, total)| moved as f64 / total as f64 > f64::from(p.scroll_guard_ratio))
        })
        .map(|(direction, mean_step, moved, total)| Guard {
            direction,
            mean_step,
            moved,
            total,
        });

    let mut canvas = Canvas::from_frame(latest);
    let mut annotations = vec![note(
        "base",
        full_roi(width, height),
        input.frame_label("latest frame"),
        true,
    )];
    match guard {
        Some(guard) => {
            let length = (guard.mean_step * f64::from(p.scroll_arrow_gain))
                .round()
                .clamp(24.0, (height / 2).max(24) as f64) as i64;
            let center_x = if width >= 40 { width as i64 - 20 } else { width as i64 / 2 };
            let center_y = height as i64 / 2;
            let half = length / 2;
            let tip = center_y + guard.direction * half;
            let tail = center_y - guard.direction * half;
            let head = half.min(24) * guard.direction;
            let base = tip - head;
            // The shaft stops one row short of the head, so no pixel is blended twice.
            for step in 0..(2 * half - head.abs()).max(0) {
                let y = tail + guard.direction * step;
                for x in center_x - 3..=center_x + 3 {
                    canvas.blend(x, y, GUARD_COLOR, GUARD_ALPHA);
                }
            }
            for y in base.min(tip)..=base.max(tip) {
                let half_width = 9 * (tip - y).abs() / head.abs();
                for x in center_x - half_width..=center_x + half_width {
                    canvas.blend(x, y, GUARD_COLOR, GUARD_ALPHA);
                }
            }
            annotations.push(note(
                "scroll_guard",
                clip_roi(center_x - 9, tail.min(tip), center_x + 10, tail.max(tip) + 1, width, height),
                format!(
                    "scroll guard: pixel trails off, content moves {} by {:.1} px/frame ({}/{} blocks)",
                    if guard.direction > 0 { "down" } else { "up" },
                    guard.mean_step,
                    guard.moved,
                    guard.total
                ),
                false,
            ));
        }
        None => {
            let cool = ghost_layer(&mut canvas, &latest.pixels, &older.pixels, p.tau, p.weight_t2, p.cool_tint, p.tint_strength);
            if let Some(bbox) = cool {
                annotations.push(note(
                    "trail_ghost",
                    Some(bbox),
                    format!("cool-tinted ghost of frame seq {} (t-2), weight {:.2}", older.sequence, p.weight_t2),
                    false,
                ));
            }
            let warm = ghost_layer(&mut canvas, &latest.pixels, &before.pixels, p.tau, p.weight_t1, p.warm_tint, p.tint_strength);
            if let Some(bbox) = warm {
                annotations.push(note(
                    "trail_ghost",
                    Some(bbox),
                    format!("warm-tinted ghost of frame seq {} (t-1), weight {:.2}", before.sequence, p.weight_t1),
                    false,
                ));
            }
        }
    }
    Ok(canvas.into_image(annotations))
}

// ---------------------------------------------------------------------------
// grid
// ---------------------------------------------------------------------------

fn grid(input: &Input<'_>, p: &GridParams) -> Result<EncodedImage, EncodeError> {
    check(
        "grid.cell_scale",
        p.cell_scale.is_finite() && p.cell_scale > 0.0 && p.cell_scale <= 4.0,
        "must be finite and in (0, 4]",
    )?;
    check("grid.gap_px", p.gap_px <= 64, "must be at most 64")?;
    check("grid.label_scale", (1..=4).contains(&p.label_scale), "must be in 1..=4")?;

    let (width, height) = (input.width, input.height);
    let count = input.frames.len();
    let cell_w = ((width as f64 * f64::from(p.cell_scale) + 0.5).floor() as usize).max(1);
    let cell_h = ((height as f64 * f64::from(p.cell_scale) + 0.5).floor() as usize).max(1);
    let gap = p.gap_px as usize;
    let (out_width, out_height) = (2 * cell_w + gap, 2 * cell_h + gap);
    let picks: Vec<usize> = (0..4).map(|k| k * (count - 1) / 3).collect();
    let t0 = input.frames[picks[0]].captured_us;

    let mut canvas = Canvas::new(out_width, out_height, [0, 0, 0, 255]);
    let sx_offsets: Vec<usize> = (0..cell_w).map(|dx| (dx * width / cell_w) * 4).collect();
    let mut annotations = Vec::with_capacity(8);
    for (k, &index) in picks.iter().enumerate() {
        let (ox, oy) = ((k % 2) * (cell_w + gap), (k / 2) * (cell_h + gap));
        let frame = &input.frames[index];
        for dy in 0..cell_h {
            let sy = dy * height / cell_h;
            let src_row = &frame.pixels[sy * width * 4..(sy + 1) * width * 4];
            let dst_start = ((oy + dy) * out_width + ox) * 4;
            let dst_row = &mut canvas.data[dst_start..dst_start + cell_w * 4];
            for (dst_px, &sx_off) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(&sx_offsets) {
                dst_px[0] = src_row[sx_off];
                dst_px[1] = src_row[sx_off + 1];
                dst_px[2] = src_row[sx_off + 2];
                dst_px[3] = 255;
            }
        }
        let seconds = (frame.captured_us - t0) as f64 / 1e6;
        let text = if k == 0 {
            format!("#1 {seconds:.2}s")
        } else {
            format!("#{} +{seconds:.2}s", k + 1)
        };
        let (label_w, label_h) = canvas.label(ox as i64, oy as i64, &text, p.label_scale, WHITE, BLACK);
        annotations.push(note(
            "grid_cell",
            clip_roi(ox as i64, oy as i64, (ox + cell_w) as i64, (oy + cell_h) as i64, out_width, out_height),
            format!(
                "grid cell {text}, frame seq {} captured_us={}; cell pixel (dx,dy) = frame pixel (dx*{width}/{cell_w}, dy*{height}/{cell_h})",
                frame.sequence, frame.captured_us
            ),
            true,
        ));
        annotations.push(note(
            "grid_label",
            clip_roi(ox as i64, oy as i64, ox as i64 + label_w, oy as i64 + label_h, out_width, out_height),
            format!("corner label {text}"),
            false,
        ));
    }
    Ok(canvas.into_image(annotations))
}

/// Deterministic synthetic scenes with known motion and interactions, shared
/// by the integration tests and the `encode_dump` example. Integration may
/// move this into `crate::testing`.
pub mod synthetic {
    use super::{EncodeParams, EncodeRequest, Encoding, FrameView, InteractionEvent, InteractionKind};

    pub struct Scene {
        pub width: u32,
        pub height: u32,
        /// Tightly packed RGBA8 frames.
        pub frames: Vec<Vec<u8>>,
        pub times_us: Vec<u64>,
        pub events: Vec<InteractionEvent>,
    }

    impl Scene {
        pub fn views(&self) -> Vec<FrameView<'_>> {
            self.frames
                .iter()
                .enumerate()
                .map(|(k, pixels)| FrameView {
                    width: self.width,
                    height: self.height,
                    pixels,
                    captured_us: self.times_us[k],
                    sequence: k as u64,
                })
                .collect()
        }

        pub fn request<'a>(
            &'a self,
            views: &'a [FrameView<'a>],
            format: Encoding,
            params: EncodeParams,
        ) -> EncodeRequest<'a> {
            EncodeRequest {
                frames: views,
                format,
                params,
                events: &self.events,
            }
        }
    }

    fn hash(x: u32, y: u32, seed: u32) -> u8 {
        let mut v = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA6B) ^ seed.wrapping_mul(0xC2B2_AE35);
        v ^= v >> 15;
        v = v.wrapping_mul(0x2C1B_3C6D);
        v ^= v >> 12;
        v = v.wrapping_mul(0x297A_2D39);
        v ^= v >> 15;
        (v & 0xFF) as u8
    }

    fn put(frame: &mut [u8], width: u32, x: u32, y: u32, rgb: [u8; 3]) {
        let i = (y as usize * width as usize + x as usize) * 4;
        frame[i..i + 3].copy_from_slice(&rgb);
        frame[i + 3] = 255;
    }

    fn fill(frame: &mut [u8], width: u32, x0: u32, y0: u32, x1: u32, y1: u32, rgb: [u8; 3]) {
        for y in y0..y1 {
            for x in x0..x1 {
                put(frame, width, x, y, rgb);
            }
        }
    }

    fn textured(frame: &mut [u8], width: u32, x0: u32, y0: u32, x1: u32, y1: u32, seed: u32, low: u32) {
        for y in y0..y1 {
            for x in x0..x1 {
                let v = low + u32::from(hash(x, y, seed)) * (255 - low) / 255;
                put(frame, width, x, y, [v as u8, v as u8, v as u8]);
            }
        }
    }

    fn background(frame: &mut [u8], width: u32, height: u32) {
        fill(frame, width, 0, 0, width, height, [24, 28, 36]);
        let bar = height / 12;
        textured(frame, width, 0, height / 6, width, height / 6 + bar, 11, 80);
        textured(frame, width, 0, height * 3 / 4, width, height * 3 / 4 + bar, 12, 80);
    }

    fn object_side(width: u32, height: u32) -> u32 {
        (width.min(height) * 4 / 15).max(8)
    }

    fn draw_object(frame: &mut [u8], width: u32, height: u32, offset_x: i64) {
        let side = object_side(width, height) as i64;
        let top = height as i64 / 2 - side / 2;
        for dy in 0..side {
            for dx in 0..side {
                let x = offset_x + dx;
                if x >= 0 && x < width as i64 {
                    let v = 96 + u32::from(hash(dx as u32, dy as u32, 7)) * 159 / 255;
                    put(frame, width, x as u32, (top + dy) as u32, [v as u8, v as u8, v as u8]);
                }
            }
        }
    }

    /// A textured square moving horizontally by `step_px` per frame over a
    /// flat background with two static textured bars.
    pub fn horizontal_motion(width: u32, height: u32, frames: usize, step_px: i32, period_us: u64) -> Scene {
        let mut scene = Scene {
            width,
            height,
            frames: Vec::new(),
            times_us: (0..frames as u64).map(|k| k * period_us).collect(),
            events: Vec::new(),
        };
        for k in 0..frames {
            let mut frame = vec![0u8; width as usize * height as usize * 4];
            background(&mut frame, width, height);
            draw_object(&mut frame, width, height, width as i64 / 8 + k as i64 * i64::from(step_px));
            scene.frames.push(frame);
        }
        scene
    }

    /// A textured page scrolling vertically by `step_px` per frame (positive
    /// moves the content down).
    pub fn vertical_scroll(width: u32, height: u32, frames: usize, step_px: i32, period_us: u64) -> Scene {
        let mut scene = Scene {
            width,
            height,
            frames: Vec::new(),
            times_us: (0..frames as u64).map(|k| k * period_us).collect(),
            events: Vec::new(),
        };
        for k in 0..frames {
            let mut frame = vec![0u8; width as usize * height as usize * 4];
            for y in 0..height {
                let source = (y as i64 - k as i64 * i64::from(step_px)).rem_euclid(height as i64) as u32;
                let base = [70u32, 110, 150][(source / 24) as usize % 3];
                for x in 0..width {
                    let v = base + u32::from(hash(x, source, 3)) * 31 / 255;
                    put(&mut frame, width, x, y, [v as u8, v as u8, v as u8]);
                }
            }
            scene.frames.push(frame);
        }
        scene
    }

    /// Identical frames with the object at its starting position.
    pub fn still(width: u32, height: u32, frames: usize, period_us: u64) -> Scene {
        let mut scene = horizontal_motion(width, height, 1, 0, period_us);
        scene.times_us = (0..frames as u64).map(|k| k * period_us).collect();
        for _ in 1..frames {
            scene.frames.push(scene.frames[0].clone());
        }
        scene
    }

    /// A small UI: a button that turns blue after a click, a tooltip that
    /// appears after a double click, a text field, and one event of each kind.
    pub fn pointer(width: u32, height: u32) -> Scene {
        let frames = 10;
        let mut scene = Scene {
            width,
            height,
            frames: Vec::new(),
            times_us: (0..frames as u64).map(|k| k * 100_000).collect(),
            events: Vec::new(),
        };
        let button = (width * 5 / 16, height / 3, width * 9 / 16, height / 2);
        let field = (width * 5 / 16, height * 11 / 18, width * 13 / 16, height * 2 / 3);
        let tip = (width * 5 / 8, height * 3 / 4, width * 5 / 8 + 40, height * 3 / 4 + 40);
        for k in 0..frames {
            let mut frame = vec![0u8; width as usize * height as usize * 4];
            fill(&mut frame, width, 0, 0, width, height, [236, 238, 242]);
            let pressed = k >= 4;
            fill(
                &mut frame,
                width,
                button.0,
                button.1,
                button.2,
                button.3,
                if pressed { [40, 110, 230] } else { [180, 180, 180] },
            );
            fill(&mut frame, width, field.0, field.1, field.2, field.3, [120, 120, 120]);
            fill(&mut frame, width, field.0 + 2, field.1 + 2, field.2 - 2, field.3 - 2, [255, 255, 255]);
            if k >= 7 {
                fill(&mut frame, width, field.0 + 8, field.1 + 6, field.0 + 10, field.3 - 6, [20, 20, 20]);
            }
            if k >= 6 {
                fill(&mut frame, width, tip.0, tip.1, tip.2, tip.3, [250, 220, 90]);
            }
            scene.frames.push(frame);
        }
        let (bx, by) = ((button.0 + button.2) / 2, (button.1 + button.3) / 2);
        let (fx, fy) = ((field.0 + field.2) / 2, (field.1 + field.3) / 2);
        let event = |kind, at_ms, x: u32, y: u32, text: Option<&str>, until_ms: Option<u64>| InteractionEvent {
            kind,
            at_us: at_ms * 1000,
            x: x as i32,
            y: y as i32,
            text: text.map(str::to_owned),
            until_us: until_ms.map(|ms| ms * 1000),
        };
        for i in 0..6u32 {
            let (sx, sy) = (width * 3 / 32, height * 5 / 6);
            let x = (i64::from(sx) + (i64::from(bx) - i64::from(sx)) * i64::from(i) / 5) as u32;
            let y = (i64::from(sy) + (i64::from(by) - i64::from(sy)) * i64::from(i) / 5) as u32;
            scene.events.push(event(InteractionKind::Move, 20 + 40 * u64::from(i), x, y, None, None));
        }
        scene.events.push(event(InteractionKind::Hover, 230, bx, by, None, None));
        scene.events.push(event(InteractionKind::Click, 300, bx, by, None, None));
        scene.events.push(event(InteractionKind::DoubleClick, 500, width * 21 / 32, height * 5 / 6, None, None));
        scene.events.push(event(InteractionKind::Key, 650, fx, fy, Some("Enter"), None));
        scene.events.push(event(InteractionKind::Text, 700, fx, fy, Some("deepseek"), None));
        scene.events.push(event(InteractionKind::Voice, 200, 0, 0, None, Some(450)));
        scene.events.push(event(InteractionKind::Voice, 800, 0, 0, None, None));
        scene
    }
}

#[cfg(test)]
mod grid_and_canvas_tests {
    use super::*;

    #[test]
    fn fill_rect_clips_negative_and_out_of_bounds_edges_identically() {
        let mut c = Canvas::new(8, 6, [10, 20, 30, 255]);
        c.fill_rect(-2, -1, 5, 4, [200, 100, 50]);
        c.fill_rect(6, 4, 10, 10, [1, 2, 3]);
        c.fill_rect(0, 0, 0, 3, [9, 9, 9]);
        for y in 0..6usize {
            for x in 0..8usize {
                let i = (y * 8 + x) * 4;
                let expected = if x < 3 && y < 3 {
                    [200, 100, 50, 255]
                } else if x >= 6 && y >= 4 {
                    [1, 2, 3, 255]
                } else {
                    [10, 20, 30, 255]
                };
                assert_eq!(&c.data[i..i + 4], &expected, "at ({x},{y})");
            }
        }
    }

    #[test]
    fn grid_handles_fractional_scales_and_odd_dimensions() {
        let scene = synthetic::horizontal_motion(19, 13, 6, 1, 50_000);
        let views: Vec<FrameView<'_>> = scene
            .frames
            .iter()
            .zip(&scene.times_us)
            .enumerate()
            .map(|(i, (px, &t))| FrameView::new(19, 13, px, t, i as u64 + 1).unwrap())
            .collect();
        for cell_scale in [0.25, 0.5, 1.0, 1.5] {
            let mut params = EncodeParams::default();
            params.grid.cell_scale = cell_scale;
            params.grid.gap_px = 5;
            let img = encode(&EncodeRequest {
                frames: &views,
                format: Encoding::Grid,
                params,
                events: &[],
            })
            .unwrap();
            assert!(img.pixels.chunks_exact(4).all(|px| px[3] == 255));
            assert_eq!(img.annotations.len(), 8);
        }
    }
}
