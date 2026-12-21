//! Shared frame types for the media module (interface between T-V1 and T-V2).
//!
//! Conventions:
//! - Pixels are tightly packed RGBA8, row-major, `stride == width * 4`.
//! - `captured_us` is the monotonic microsecond timestamp of the real sampling
//!   instant reported by the capture source, never a later processing time.
//! - Geometry is in physical pixels; `roi` uses the half-open convention of
//!   `crate::roi::Roi` (x, y included; x + w, y + h excluded).
use crate::roi::Roi;

/// Borrowed view of one decoded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameView<'a> {
    pub width: u32,
    pub height: u32,
    pub pixels: &'a [u8],
    pub captured_us: u64,
    pub sequence: u64,
}

impl<'a> FrameView<'a> {
    pub fn new(width: u32, height: u32, pixels: &'a [u8], captured_us: u64, sequence: u64) -> Option<Self> {
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        (pixels.len() == expected && width > 0 && height > 0)
            .then_some(Self { width, height, pixels, captured_us, sequence })
    }
}

/// Owned frame as stored in the timeline. `pixels` are encoded bytes (for
/// example JPEG) when `encoded` is true, otherwise tightly packed RGBA8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFrame {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub encoded: bool,
    pub captured_us: u64,
    pub sequence: u64,
    /// Scene identity: frames from different scenes are never mixed.
    pub scene: u64,
    /// Physical-pixel region this frame covers.
    pub geometry: Roi,
}

/// A locally known input event, used by the interaction glyph encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionEvent {
    pub kind: InteractionKind,
    pub at_us: u64,
    pub x: i32,
    pub y: i32,
    /// For key and text events: the key name or the typed text.
    pub text: Option<String>,
    /// Voice activity span end, when the event is a voice span.
    pub until_us: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionKind {
    Move,
    Click,
    DoubleClick,
    Hover,
    Key,
    Text,
    Voice,
}

/// One encoded output image with the annotations that must accompany it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedImage {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA8.
    pub pixels: Vec<u8>,
    pub annotations: Vec<Annotation>,
}

/// A region or marker the model must be told about. `clickable` is false for
/// overlays (arrows, boxes, glyphs, labels) that are not real UI targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    pub kind: String,
    pub bbox: Option<Roi>,
    pub label: String,
    pub clickable: bool,
}
