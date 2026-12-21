//! Optional frame codecs (feature gated). Owned by task T-V2.
//!
//! `StoredFrame.pixels` are tightly packed RGBA8 when `encoded` is false and
//! encoded bytes (JPEG) when it is true. [`rgba8`] hides that difference: it
//! borrows raw pixels and decodes encoded ones. Decoding and encoding need the
//! `browser-host` feature; without it encoded frames report [`CodecError::Unsupported`].
use std::borrow::Cow;

use crate::media::frame::{FrameView, StoredFrame};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// No stored frame with the requested id.
    UnknownFrame,
    /// Dimensions are zero, or a raw frame is not `width * height * 4` bytes.
    InvalidPixels,
    /// The frame is encoded and the `browser-host` feature is off.
    Unsupported,
    /// The encoded bytes could not be decoded.
    Decode(String),
    /// The encoded image does not have the dimensions the frame declares.
    Dimensions {
        declared: (u32, u32),
        decoded: (u32, u32),
    },
    /// The pixels could not be encoded.
    Encode(String),
}

/// Byte length of a tightly packed RGBA8 image.
pub fn rgba_len(width: u32, height: u32) -> Option<usize> {
    (width as usize).checked_mul(height as usize)?.checked_mul(4)
}

/// RGBA8 pixels of a frame: borrowed for raw frames, decoded for encoded ones.
pub fn rgba8(frame: &StoredFrame) -> Result<Cow<'_, [u8]>, CodecError> {
    let expected = rgba_len(frame.width, frame.height).filter(|len| *len > 0).ok_or(CodecError::InvalidPixels)?;
    if !frame.encoded {
        return (frame.pixels.len() == expected)
            .then_some(Cow::Borrowed(frame.pixels.as_slice()))
            .ok_or(CodecError::InvalidPixels);
    }
    decode_jpeg(&frame.pixels, frame.width, frame.height).map(Cow::Owned)
}

/// View of a frame over pixels obtained from [`rgba8`].
pub fn frame_view<'a>(frame: &StoredFrame, pixels: &'a [u8]) -> Option<FrameView<'a>> {
    FrameView::new(frame.width, frame.height, pixels, frame.captured_us, frame.sequence)
}

/// Decodes a JPEG image of `width` by `height` pixels to tightly packed RGBA8.
#[cfg(feature = "browser-host")]
pub fn decode_jpeg(bytes: &[u8], width: u32, height: u32) -> Result<Vec<u8>, CodecError> {
    use zune_jpeg::{
        JpegDecoder,
        zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions},
    };

    let expected = rgba_len(width, height).filter(|len| *len > 0).ok_or(CodecError::InvalidPixels)?;
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().map_err(|e| CodecError::Decode(e.to_string()))?;
    let info = decoder.info().ok_or_else(|| CodecError::Decode("no image info after headers".into()))?;
    let decoded = (u32::from(info.width), u32::from(info.height));
    if decoded != (width, height) {
        return Err(CodecError::Dimensions {
            declared: (width, height),
            decoded,
        });
    }
    let pixels = decoder.decode().map_err(|e| CodecError::Decode(e.to_string()))?;
    match pixels.len() {
        len if len == expected => Ok(pixels),
        // The decoder may keep a narrower layout for grayscale or RGB input.
        len if len == expected / 4 => Ok(expand(&pixels, 1)),
        len if len == expected / 4 * 3 => Ok(expand(&pixels, 3)),
        len => Err(CodecError::Decode(format!("unexpected decoded size {len}"))),
    }
}

#[cfg(feature = "browser-host")]
fn expand(pixels: &[u8], channels: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.len() / channels * 4);
    for pixel in pixels.chunks_exact(channels) {
        let rgb = if channels == 1 { [pixel[0]; 3] } else { [pixel[0], pixel[1], pixel[2]] };
        out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    out
}

/// Decoding needs the `browser-host` feature.
#[cfg(not(feature = "browser-host"))]
pub fn decode_jpeg(_bytes: &[u8], _width: u32, _height: u32) -> Result<Vec<u8>, CodecError> {
    Err(CodecError::Unsupported)
}

/// Encodes tightly packed RGBA8 pixels as a JPEG image of the given quality (1 to 100).
#[cfg(feature = "browser-host")]
pub fn encode_jpeg(pixels: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, CodecError> {
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

    if rgba_len(width, height).filter(|len| *len > 0) != Some(pixels.len()) {
        return Err(CodecError::InvalidPixels);
    }
    let dims = |value: u32| {
        u16::try_from(value).map_err(|_| CodecError::Encode(format!("dimension {value} exceeds 65535")))
    };
    let mut out = Vec::new();
    let mut encoder = Encoder::new(&mut out, quality.clamp(1, 100));
    // The requested quantisation quality is unchanged; use the encoder's own
    // fast 4:2:0 chroma layout for every quality instead of switching to the
    // 4:4:4 layout at q>=90. A 1280x720 q90 photo-ready JPEG took roughly 10 ms
    // of scalar DCT with 4:4:4, twice the 4:2:0 layout, while the pre-roll
    // deadline leaves only a few milliseconds after the last capture arrives.
    // 4:2:0 is a standard JPEG layout (already used by the same encoder below
    // q90); the Y plane stays full resolution and the quantisation tables are
    // still q90's tables.
    encoder.set_sampling_factor(SamplingFactor::F_2_2);
    encoder
        .encode(pixels, dims(width)?, dims(height)?, ColorType::Rgba)
        .map_err(|e| CodecError::Encode(e.to_string()))?;
    Ok(out)
}

/// Encoding needs the `browser-host` feature.
#[cfg(not(feature = "browser-host"))]
pub fn encode_jpeg(_pixels: &[u8], _width: u32, _height: u32, _quality: u8) -> Result<Vec<u8>, CodecError> {
    Err(CodecError::Unsupported)
}
