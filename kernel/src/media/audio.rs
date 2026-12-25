//! Bounded real-file WAVE producer for the formal `PreparedSample::Audio` path.
//!
//! Scope is deliberately narrow: a trusted local embedder reads a RIFF/WAVE
//! file through a bounded producer, this module validates and decodes it to a
//! canonical signed-16 PCM WAVE data URL attached to a `PreparedBlock`. The
//! block enters a live round only through `Host::stage_captured_audio` (same
//! generation/Handle/configuration-version visibility as every other staged
//! input). There is no microphone capture, live pacing, ASR or full duplex.
//!
//! Supported input encodings:
//! - PCM: classic format tag 1 or WAVE_FORMAT_EXTENSIBLE with the PCM GUID;
//!   unsigned 8-bit or signed little-endian 16/24/32-bit samples. Extensible
//!   valid-bit counts must be 1..=container bits and stored valid bits are
//!   left-justified as the extensible PCM convention requires. **Fail-closed
//!   padding:** when valid_bits < container bits, every unused raw low padding
//!   bit must be zero; any nonzero padding returns typed
//!   `NonZeroPcmPadding { sample_index, container_bits, valid_bits, raw_bits }`.
//!   Conversion masks unused low bits before applying the unsigned-8-bit
//!   `(masked - 128) << 8` bias or signed 16/24/32 narrowing. It never carries
//!   padding garbage into canonical samples. Classic PCM has valid==container
//!   so its padding mask is zero. Canonicalization keeps the top 16 valid
//!   container bits: 16-bit PCM with 16 valid bits is exact; wider or fewer
//!   valid bits are narrowed to their most-significant16. No resampling/gain/clip.
//! - IEEE binary32 little-endian: classic tag 3 or extensible IEEE_FLOAT GUID,
//!   32 container bits, valid bits exactly 32. EVERY sample must be finite and
//!   inside the normalized closed range [-1, 1]. NaN, either infinity and finite
//!   out-of-range values are typed errors, never silently clipped or zeroed.
//!   Conversion is deterministic and necessarily lossy: for s >= 0,
//!   `round(s * 32767)`; for s < 0, `round(s * 32768)`; Rust `f32::round` ties
//!   away from zero; negative zero maps to 0. Thus +1 maps to +32767 and -1 to
//!   -32768. The canonical output is ordinary PCM16 RIFF/WAVE (tag 1), losing
//!   float precision and clipping behaviour present in the original file.
//!
//! Raw input (MAX_AUDIO_FILE_BYTES) and decoded PCM16 bytes
//! (MAX_CAPTURE_PCM_BYTES) are independently capped at 16 MiB in every public
//! decode/capture entry. These encodings remain file input, not a microphone,
//! ASR, or evidence of what a real provider accepts.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::host::assembly::{PreparedBlock, PreparedSample};

/// Hard bound on an input file read by the producer (raw RIFF bytes).
pub const MAX_AUDIO_FILE_BYTES: usize = 16 * 1024 * 1024;
/// Hard bound on decoded interleaved PCM16 bytes (also bounds the canonical URL).
pub const MAX_CAPTURE_PCM_BYTES: usize = 16 * 1024 * 1024;
/// Supported PCM containers: 8 unsigned, 16/24/32 signed little-endian.
pub const MAX_AUDIO_CHANNELS: u16 = 8;
/// Classic WAVE format tags understood by this bounded decoder.
pub const WAVE_FORMAT_PCM: u16 = 1;
pub const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
pub const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_PCM` in GUID little-endian wire layout.
pub const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` in GUID little-endian wire layout.
pub const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: [u8; 16] = [
    0x03, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
/// Audio is a local staged input, not a background polling producer.
pub const AUDIO_WAV_DATA_URL_PREFIX: &str = "data:audio/wav;base64,";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioInputError {
    Io(String),
    FileTooLarge {
        bytes: u64,
        limit: usize,
    },
    DecodedPcmTooLarge {
        bytes: usize,
        limit: usize,
    },
    TooShort,
    NotRiffWave,
    RiffSizeMismatch {
        declared: u64,
        actual: u64,
    },
    TruncatedChunk {
        id: [u8; 4],
    },
    ChunkOverflow,
    DuplicateFormat,
    DuplicateData,
    MissingFormat,
    MissingData,
    FormatTooShort,
    UnsupportedFormat(u16),
    UnsupportedFloatBits(u16),
    ExtensibleFormatTooShort,
    InvalidExtensibleCbSize(u16),
    InvalidValidBits {
        valid: u16,
        container: u16,
    },
    NonZeroPcmPadding {
        sample_index: usize,
        container_bits: u16,
        valid_bits: u16,
        raw_bits: u32,
    },
    UnsupportedExtensibleSubformat([u8; 16]),
    NonFiniteFloat {
        sample_index: usize,
        bits: u32,
    },
    FloatOutOfRange {
        sample_index: usize,
        bits: u32,
    },
    UnsupportedBits(u16),
    InvalidChannels(u16),
    InvalidSampleRate(u32),
    InvalidBlockAlign {
        declared: u16,
        expected: u32,
    },
    InvalidByteRate {
        declared: u32,
        expected: u32,
    },
    EmptyPcm,
    PcmNotFrameAligned {
        bytes: usize,
        block_align: u16,
    },
}
impl fmt::Display for AudioInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for AudioInputError {}

/// A file that was actually read, validated, decoded and canonicalized.
/// Fields are read-only to callers; constructing one requires decode or file IO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedAudio {
    sample_rate: u32,
    channels: u16,
    samples: Vec<i16>,
}
impl CapturedAudio {
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    pub fn channels(&self) -> u16 {
        self.channels
    }
    /// Interleaved signed 16-bit PCM samples after deterministic decoding.
    pub fn samples(&self) -> &[i16] {
        &self.samples
    }
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels as usize
    }
    /// Nominal duration in microseconds, rounded down. The file still has no
    /// playback cadence: preparing it does not sleep, pace or synthesize mic input.
    pub fn duration_us(&self) -> u64 {
        (self.frames() as u128 * 1_000_000u128 / self.sample_rate as u128) as u64
    }
    /// Interleaved little-endian signed-16 PCM bytes.
    pub fn pcm_s16le(&self) -> Vec<u8> {
        self.samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }
    /// A real RIFF/WAVE file with canonical PCM format tag 1 and 16-bit samples.
    pub fn canonical_wav(&self) -> Vec<u8> {
        canonical_pcm16_wav(self.sample_rate, self.channels, &self.pcm_s16le())
    }
    /// `data:audio/wav;base64,...` containing the canonical WAVE bytes.
    pub fn data_url(&self) -> String {
        let wav = self.canonical_wav();
        let mut out =
            String::with_capacity(AUDIO_WAV_DATA_URL_PREFIX.len() + (wav.len() + 2) / 3 * 4);
        out.push_str(AUDIO_WAV_DATA_URL_PREFIX);
        base64_into(&wav, &mut out);
        out
    }
    /// Official prepared-input block. `captured_us` is the caller's host
    /// monotonic timestamp; `Host::stage_captured_audio` supplies the current
    /// scene generation and stages this only for live configured instances.
    pub fn prepared_block(&self, feed: u32, generation: u64, captured_us: u64) -> PreparedBlock {
        PreparedBlock {
            feed,
            sample: PreparedSample::Audio(vec![self.data_url()]),
            prepared_us: captured_us,
            generation,
        }
    }
}

/// File-backed producer. It reads real bytes from disk (no URL/network fetch).
pub struct AudioFileProducer;
impl AudioFileProducer {
    /// Read at most `MAX_AUDIO_FILE_BYTES` from a real file and decode PCM WAVE.
    pub fn capture(path: impl AsRef<Path>) -> Result<CapturedAudio, AudioInputError> {
        let file = File::open(path.as_ref()).map_err(|e| AudioInputError::Io(e.to_string()))?;
        let declared_len = file
            .metadata()
            .map_err(|e| AudioInputError::Io(e.to_string()))?
            .len();
        if declared_len > MAX_AUDIO_FILE_BYTES as u64 {
            return Err(AudioInputError::FileTooLarge {
                bytes: declared_len,
                limit: MAX_AUDIO_FILE_BYTES,
            });
        }
        let mut bytes = Vec::with_capacity(declared_len as usize);
        file.take((MAX_AUDIO_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| AudioInputError::Io(e.to_string()))?;
        if bytes.len() > MAX_AUDIO_FILE_BYTES {
            return Err(AudioInputError::FileTooLarge {
                bytes: bytes.len() as u64,
                limit: MAX_AUDIO_FILE_BYTES,
            });
        }
        decode_wav(&bytes)
    }
    /// Decode bytes that already came from a real file/byte slice. The same
    /// `MAX_AUDIO_FILE_BYTES` raw-byte bound as `capture` applies here.
    pub fn decode(bytes: &[u8]) -> Result<CapturedAudio, AudioInputError> {
        decode_wav(bytes)
    }
}

fn io_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn io_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

#[derive(Debug, Clone, Copy)]
struct WaveFormat {
    tag: u16,
    channels: u16,
    sample_rate: u32,
    block_align: u16,
    byte_rate: u32,
    bits: u16,
    valid_bits: Option<u16>,
    subformat: Option<[u8; 16]>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleEncoding {
    Pcm { bits: u16, valid_bits: u16 },
    Float32,
}

/// Fail-closed mask for unused low bits of an extensible PCM container. Valid
/// bits are left-justified; any nonzero padding must be rejected before conversion.
/// Classic PCM always passes `valid_bits == bits`, producing a zero mask.
fn pcm_padding_mask(container_bits: u16, valid_bits: u16) -> u64 {
    let padding = container_bits - valid_bits;
    if padding == 0 {
        0
    } else {
        (1u64 << padding) - 1
    }
}

/// Strict bounded PCM / IEEE-float WAVE decoder. Unknown RIFF chunks are skipped,
/// but RIFF/chunk bounds, format/subformat, alignment and complete frames are checked.
/// PCM: unsigned8 or signed16/24/32 little-endian (classic tag1 or extensible PCM GUID).
/// Float: IEEE-754 binary32 little-endian (classic tag3 or extensible float GUID),
/// finite normalized [-1,1] only, deterministically rounded to signed16 PCM.
pub fn decode_wav(bytes: &[u8]) -> Result<CapturedAudio, AudioInputError> {
    // F1: the raw bound belongs to decoding itself, not only the path reader.
    // capture(path), AudioFileProducer::decode and direct slices all pass here.
    if bytes.len() > MAX_AUDIO_FILE_BYTES {
        return Err(AudioInputError::FileTooLarge {
            bytes: bytes.len() as u64,
            limit: MAX_AUDIO_FILE_BYTES,
        });
    }
    if bytes.len() < 12 {
        return Err(AudioInputError::TooShort);
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(AudioInputError::NotRiffWave);
    }
    let declared = u64::from(io_u32(bytes, 4)) + 8;
    if declared != bytes.len() as u64 {
        return Err(AudioInputError::RiffSizeMismatch {
            declared,
            actual: bytes.len() as u64,
        });
    }
    let mut at = 12usize;
    let mut fmt: Option<WaveFormat> = None;
    let mut data: Option<&[u8]> = None;
    while at < bytes.len() {
        if bytes.len() - at < 8 {
            return Err(AudioInputError::TruncatedChunk { id: [0; 4] });
        }
        let mut id = [0u8; 4];
        id.copy_from_slice(&bytes[at..at + 4]);
        let size = io_u32(bytes, at + 4) as usize;
        let start = at.checked_add(8).ok_or(AudioInputError::ChunkOverflow)?;
        let end = start
            .checked_add(size)
            .ok_or(AudioInputError::ChunkOverflow)?;
        if end > bytes.len() {
            return Err(AudioInputError::TruncatedChunk { id });
        }
        if &id == b"fmt " {
            if fmt.is_some() {
                return Err(AudioInputError::DuplicateFormat);
            }
            if size < 16 {
                return Err(AudioInputError::FormatTooShort);
            }
            let tag = io_u16(bytes, start);
            let mut valid_bits = None;
            let mut subformat = None;
            if tag == WAVE_FORMAT_EXTENSIBLE {
                // WAVEFORMATEXTENSIBLE = 18-byte WAVEFORMATEX + 22 bytes extension.
                if size < 40 {
                    return Err(AudioInputError::ExtensibleFormatTooShort);
                }
                let cb_size = io_u16(bytes, start + 16);
                if cb_size < 22 {
                    return Err(AudioInputError::InvalidExtensibleCbSize(cb_size));
                }
                if size < 18 + cb_size as usize {
                    return Err(AudioInputError::ExtensibleFormatTooShort);
                }
                valid_bits = Some(io_u16(bytes, start + 18));
                let mut guid = [0u8; 16];
                guid.copy_from_slice(&bytes[start + 24..start + 40]);
                subformat = Some(guid);
            }
            fmt = Some(WaveFormat {
                tag,
                channels: io_u16(bytes, start + 2),
                sample_rate: io_u32(bytes, start + 4),
                block_align: io_u16(bytes, start + 12),
                byte_rate: io_u32(bytes, start + 8),
                bits: io_u16(bytes, start + 14),
                valid_bits,
                subformat,
            });
        } else if &id == b"data" {
            if data.is_some() {
                return Err(AudioInputError::DuplicateData);
            }
            data = Some(&bytes[start..end]);
        }
        at = end + (size & 1);
        if at > bytes.len() {
            return Err(AudioInputError::TruncatedChunk { id });
        }
    }
    let fmt = fmt.ok_or(AudioInputError::MissingFormat)?;
    let data = data.ok_or(AudioInputError::MissingData)?;
    let encoding = match fmt.tag {
        WAVE_FORMAT_PCM => {
            if !matches!(fmt.bits, 8 | 16 | 24 | 32) {
                return Err(AudioInputError::UnsupportedBits(fmt.bits));
            }
            SampleEncoding::Pcm {
                bits: fmt.bits,
                valid_bits: fmt.bits,
            }
        }
        WAVE_FORMAT_IEEE_FLOAT => {
            if fmt.bits != 32 {
                return Err(AudioInputError::UnsupportedFloatBits(fmt.bits));
            }
            SampleEncoding::Float32
        }
        WAVE_FORMAT_EXTENSIBLE => {
            let guid = fmt
                .subformat
                .ok_or(AudioInputError::ExtensibleFormatTooShort)?;
            let valid = fmt
                .valid_bits
                .ok_or(AudioInputError::ExtensibleFormatTooShort)?;
            if guid == KSDATAFORMAT_SUBTYPE_PCM {
                if !matches!(fmt.bits, 8 | 16 | 24 | 32) {
                    return Err(AudioInputError::UnsupportedBits(fmt.bits));
                }
                if valid == 0 || valid > fmt.bits {
                    return Err(AudioInputError::InvalidValidBits {
                        valid,
                        container: fmt.bits,
                    });
                }
                // Preserve valid_bits: conversion must validate unused low padding.
                SampleEncoding::Pcm {
                    bits: fmt.bits,
                    valid_bits: valid,
                }
            } else if guid == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                if fmt.bits != 32 {
                    return Err(AudioInputError::UnsupportedFloatBits(fmt.bits));
                }
                if valid != fmt.bits {
                    return Err(AudioInputError::InvalidValidBits {
                        valid,
                        container: fmt.bits,
                    });
                }
                SampleEncoding::Float32
            } else {
                return Err(AudioInputError::UnsupportedExtensibleSubformat(guid));
            }
        }
        other => return Err(AudioInputError::UnsupportedFormat(other)),
    };
    if !(1..=MAX_AUDIO_CHANNELS).contains(&fmt.channels) {
        return Err(AudioInputError::InvalidChannels(fmt.channels));
    }
    if fmt.sample_rate == 0 || fmt.sample_rate > 384_000 {
        return Err(AudioInputError::InvalidSampleRate(fmt.sample_rate));
    }
    let bytes_per_sample = match encoding {
        SampleEncoding::Pcm { bits, .. } => bits as u32 / 8,
        SampleEncoding::Float32 => 4,
    };
    let expected_align = fmt.channels as u32 * bytes_per_sample;
    if u32::from(fmt.block_align) != expected_align {
        return Err(AudioInputError::InvalidBlockAlign {
            declared: fmt.block_align,
            expected: expected_align,
        });
    }
    let expected_rate =
        fmt.sample_rate
            .checked_mul(expected_align)
            .ok_or(AudioInputError::InvalidByteRate {
                declared: fmt.byte_rate,
                expected: u32::MAX,
            })?;
    if fmt.byte_rate != expected_rate {
        return Err(AudioInputError::InvalidByteRate {
            declared: fmt.byte_rate,
            expected: expected_rate,
        });
    }
    if data.is_empty() {
        return Err(AudioInputError::EmptyPcm);
    }
    if data.len() % fmt.block_align as usize != 0 {
        return Err(AudioInputError::PcmNotFrameAligned {
            bytes: data.len(),
            block_align: fmt.block_align,
        });
    }
    let decoded_bytes = data.len() / bytes_per_sample as usize * 2;
    if decoded_bytes > MAX_CAPTURE_PCM_BYTES {
        return Err(AudioInputError::DecodedPcmTooLarge {
            bytes: decoded_bytes,
            limit: MAX_CAPTURE_PCM_BYTES,
        });
    }
    let mut samples = Vec::with_capacity(data.len() / bytes_per_sample as usize);
    match encoding {
        SampleEncoding::Pcm {
            bits: 8,
            valid_bits,
        } => {
            let mask = pcm_padding_mask(8, valid_bits) as u8;
            for (sample_index, &raw) in data.iter().enumerate() {
                if raw & mask != 0 {
                    return Err(AudioInputError::NonZeroPcmPadding {
                        sample_index,
                        container_bits: 8,
                        valid_bits,
                        raw_bits: raw.into(),
                    });
                }
                let masked = raw & !mask; // bias AFTER masking valid MSBs of unsigned offset-binary
                samples.push((i16::from(masked) - 128) << 8);
            }
        }
        SampleEncoding::Pcm {
            bits: 16,
            valid_bits,
        } => {
            let mask = pcm_padding_mask(16, valid_bits) as u16;
            for (sample_index, c) in data.chunks_exact(2).enumerate() {
                let raw = u16::from_le_bytes([c[0], c[1]]);
                if raw & mask != 0 {
                    return Err(AudioInputError::NonZeroPcmPadding {
                        sample_index,
                        container_bits: 16,
                        valid_bits,
                        raw_bits: raw.into(),
                    });
                }
                samples.push((raw & !mask) as i16); // valid bits are already the most-significant16 container bits
            }
        }
        SampleEncoding::Pcm {
            bits: 24,
            valid_bits,
        } => {
            let mask = pcm_padding_mask(24, valid_bits) as u32;
            for (sample_index, c) in data.chunks_exact(3).enumerate() {
                let raw = u32::from(c[0]) | (u32::from(c[1]) << 8) | (u32::from(c[2]) << 16);
                if raw & mask != 0 {
                    return Err(AudioInputError::NonZeroPcmPadding {
                        sample_index,
                        container_bits: 24,
                        valid_bits,
                        raw_bits: raw,
                    });
                }
                let masked = raw & !mask;
                let signed = if masked & 0x80_0000 != 0 {
                    masked | !0x00ff_ffff
                } else {
                    masked
                };
                samples.push((signed >> 8) as i16);
            }
        }
        SampleEncoding::Pcm {
            bits: 32,
            valid_bits,
        } => {
            let mask = pcm_padding_mask(32, valid_bits) as u32;
            for (sample_index, c) in data.chunks_exact(4).enumerate() {
                let raw = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                if raw & mask != 0 {
                    return Err(AudioInputError::NonZeroPcmPadding {
                        sample_index,
                        container_bits: 32,
                        valid_bits,
                        raw_bits: raw,
                    });
                }
                let masked = raw & !mask;
                samples.push(((masked as i32) >> 16) as i16);
            }
        }
        SampleEncoding::Float32 => {
            for (sample_index, c) in data.chunks_exact(4).enumerate() {
                let bits = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let value = f32::from_bits(bits);
                if !value.is_finite() {
                    return Err(AudioInputError::NonFiniteFloat { sample_index, bits });
                }
                // Strict normalized domain: finite out-of-range values are overflow, not silently clipped.
                if !(-1.0..=1.0).contains(&value) {
                    return Err(AudioInputError::FloatOutOfRange { sample_index, bits });
                }
                // Asymmetric endpoint-preserving scale; ties round away from zero (f32::round).
                let scaled = if value >= 0.0 {
                    value * 32767.0
                } else {
                    value * 32768.0
                };
                samples.push(scaled.round() as i16);
            }
        }
        _ => unreachable!(),
    }
    Ok(CapturedAudio {
        sample_rate: fmt.sample_rate,
        channels: fmt.channels,
        samples,
    })
}

fn canonical_pcm16_wav(sample_rate: u32, channels: u16, pcm: &[u8]) -> Vec<u8> {
    let block_align = channels * 2;
    let riff_size = 36u32 + pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * u32::from(block_align)).to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(pcm);
    out
}
fn base64_into(bytes: &[u8], out: &mut String) {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = *chunk.get(1).unwrap_or(&0);
        let c = *chunk.get(2).unwrap_or(&0);
        out.push(T[(a >> 2) as usize] as char);
        out.push(T[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[(((b & 15) << 2) | (c >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(c & 63) as usize] as char
        } else {
            '='
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn wav(tag: u16, channels: u16, rate: u32, bits: u16, data: &[u8]) -> Vec<u8> {
        let align = channels * bits / 8;
        let pad = data.len() & 1;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&(36 + data.len() as u32 + pad as u32).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&tag.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        v.extend_from_slice(&align.to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(data);
        if pad == 1 {
            v.push(0);
        }
        v
    }
    fn wav_with_fmt(fmt: &[u8], data: &[u8]) -> Vec<u8> {
        let fpad = fmt.len() & 1;
        let dpad = data.len() & 1;
        let body_len = 4 + 8 + fmt.len() + fpad + 8 + data.len() + dpad;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&(body_len as u32).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        v.extend_from_slice(fmt);
        if fpad == 1 {
            v.push(0);
        }
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(data);
        if dpad == 1 {
            v.push(0);
        }
        v
    }
    fn extensible_fmt(
        subformat: &[u8; 16],
        channels: u16,
        rate: u32,
        bits: u16,
        valid_bits: u16,
        cb_size: u16,
    ) -> Vec<u8> {
        let align = channels * bits / 8;
        let mut f = Vec::new();
        f.extend_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
        f.extend_from_slice(&channels.to_le_bytes());
        f.extend_from_slice(&rate.to_le_bytes());
        f.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        f.extend_from_slice(&align.to_le_bytes());
        f.extend_from_slice(&bits.to_le_bytes());
        f.extend_from_slice(&cb_size.to_le_bytes());
        f.extend_from_slice(&valid_bits.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(subformat);
        assert_eq!(f.len(), 40);
        f
    }
    fn float_data(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    #[test]
    fn extensible_pcm_subtype_and_valid_bits_decode_like_pcm() {
        let samples = [0i16, i16::MAX, i16::MIN, 123, -456, 32767];
        let data: Vec<u8> = samples.iter().flat_map(|x| x.to_le_bytes()).collect();
        let fmt = extensible_fmt(&KSDATAFORMAT_SUBTYPE_PCM, 2, 44_100, 16, 16, 22);
        let got = decode_wav(&wav_with_fmt(&fmt, &data)).unwrap();
        assert_eq!(
            (got.sample_rate(), got.channels(), got.frames()),
            (44_100, 2, 3)
        );
        assert_eq!(got.samples(), &samples);
        assert_eq!(
            got.canonical_wav()[20..22],
            [1, 0],
            "canonical output is classic PCM tag1"
        );
        assert_eq!(decode_wav(&got.canonical_wav()).unwrap(), got);
        // Common 24-valid-bits in a 32-bit container: left-justified valid bits keep top16.
        // Padding low 8 bits are zero in these properly formed 24-valid-in-32 values.
        let data32: Vec<u8> = [i32::MIN, 0, 0x7fff_ff00i32]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        let fmt24 = extensible_fmt(&KSDATAFORMAT_SUBTYPE_PCM, 1, 48_000, 32, 24, 22);
        let got24 = decode_wav(&wav_with_fmt(&fmt24, &data32)).unwrap();
        assert_eq!(got24.samples(), &[i16::MIN, 0, i16::MAX]);
    }
    #[test]
    fn extensible_pcm_nonzero_low_padding_rejected_and_valid_msb_mapping_preserved() {
        let decoded =
            |container_bits: u16, valid: u16, raw: &[u32]| -> Result<Vec<i16>, AudioInputError> {
                let mut data = Vec::new();
                for &value in raw {
                    match container_bits {
                        8 => data.push(value as u8),
                        16 => data.extend_from_slice(&(value as u16).to_le_bytes()),
                        24 => data.extend_from_slice(&value.to_le_bytes()[..3]),
                        32 => data.extend_from_slice(&value.to_le_bytes()),
                        _ => unreachable!(),
                    }
                }
                let fmt = extensible_fmt(
                    &KSDATAFORMAT_SUBTYPE_PCM,
                    1,
                    48_000,
                    container_bits,
                    valid,
                    22,
                );
                decode_wav(&wav_with_fmt(&fmt, &data)).map(|audio| audio.samples().to_vec())
            };
        // Container16 valid12: zero low4 padding maps valid MSBs as signed16 left-justified.
        assert_eq!(
            decoded(16, 12, &[0x0000, 0x8000, 0xfff0, 0x1230]),
            Ok(vec![0, -32768, -16, 4656])
        );
        assert_eq!(
            decoded(16, 12, &[0x1230, 0x1231]),
            Err(AudioInputError::NonZeroPcmPadding {
                sample_index: 1,
                container_bits: 16,
                valid_bits: 12,
                raw_bits: 0x1231
            })
        );
        // Container16 valid8: low8 padding must be zero; valid signed byte maps into high byte of i16.
        assert_eq!(
            decoded(16, 8, &[0x0000, 0x8000, 0xff00, 0x1200]),
            Ok(vec![0, -32768, -256, 4608])
        );
        assert_eq!(
            decoded(16, 8, &[0x1201]),
            Err(AudioInputError::NonZeroPcmPadding {
                sample_index: 0,
                container_bits: 16,
                valid_bits: 8,
                raw_bits: 0x1201
            })
        );
        // Container8 valid4: unsigned offset-binary bias applies AFTER masking; low nibble must be zero.
        assert_eq!(
            decoded(8, 4, &[0x00, 0x80, 0xf0, 0x30]),
            Ok(vec![-32768, 0, 28672, -20480])
        );
        assert_eq!(
            decoded(8, 4, &[0x31]),
            Err(AudioInputError::NonZeroPcmPadding {
                sample_index: 0,
                container_bits: 8,
                valid_bits: 4,
                raw_bits: 0x31
            })
        );
        // Containers24/32 with valid<16: nonzero low padding is refused before truncation.
        assert_eq!(
            decoded(24, 12, &[0x000000, 0x800000, 0xfff000, 0x123000]),
            Ok(vec![0, -32768, -16, 4656])
        );
        assert_eq!(
            decoded(24, 12, &[0x123001]),
            Err(AudioInputError::NonZeroPcmPadding {
                sample_index: 0,
                container_bits: 24,
                valid_bits: 12,
                raw_bits: 0x123001
            })
        );
        assert_eq!(
            decoded(32, 12, &[0x00000000, 0x80000000, 0xfff00000, 0x12300000]),
            Ok(vec![0, -32768, -16, 4656])
        );
        assert_eq!(
            decoded(32, 12, &[0x12300001]),
            Err(AudioInputError::NonZeroPcmPadding {
                sample_index: 0,
                container_bits: 32,
                valid_bits: 12,
                raw_bits: 0x12300001
            })
        );
    }
    #[test]
    fn float32_classic_and_extensible_use_documented_normalized_pcm16_mapping() {
        let input = [0.0f32, -0.0, 1.0, -1.0, 0.5, -0.5, 0.25, -0.25];
        let expected = [0i16, 0, 32767, -32768, 16384, -16384, 8192, -8192];
        let data = float_data(&input);
        let classic = decode_wav(&wav(WAVE_FORMAT_IEEE_FLOAT, 1, 48_000, 32, &data)).unwrap();
        assert_eq!(classic.samples(), &expected);
        assert_eq!(
            (classic.sample_rate(), classic.channels(), classic.frames()),
            (48_000, 1, 8)
        );
        let fmt = extensible_fmt(&KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, 1, 48_000, 32, 32, 22);
        let extensible = decode_wav(&wav_with_fmt(&fmt, &data)).unwrap();
        assert_eq!(
            extensible, classic,
            "extensible float subtype yields exactly the same decoded value as classic tag3"
        );
        assert_eq!(extensible.canonical_wav()[20..22], [1, 0]);
        assert_eq!(extensible.canonical_wav()[34..36], [16, 0]);
        assert_eq!(
            decode_wav(&extensible.canonical_wav()).unwrap().samples(),
            &expected
        );
        assert_eq!(
            decode_wav(&wav(
                WAVE_FORMAT_IEEE_FLOAT,
                1,
                48_000,
                32,
                &float_data(&[f32::from_bits(1), -0.000001])
            ))
            .unwrap()
            .samples(),
            &[0, 0]
        );
    }
    #[test]
    fn float_nan_infinity_and_finite_overflow_are_typed_rejected() {
        for (value, bits) in [
            (f32::NAN, 0x7fc0_0000u32),
            (f32::INFINITY, 0x7f80_0000),
            (f32::NEG_INFINITY, 0xff80_0000),
        ] {
            assert_eq!(
                decode_wav(&wav(3, 1, 48_000, 32, &float_data(&[value]))),
                Err(AudioInputError::NonFiniteFloat {
                    sample_index: 0,
                    bits
                })
            );
        }
        let mixed = float_data(&[0.25, f32::INFINITY]);
        assert_eq!(
            decode_wav(&wav(3, 1, 48_000, 32, &mixed)),
            Err(AudioInputError::NonFiniteFloat {
                sample_index: 1,
                bits: 0x7f80_0000
            })
        );
        for value in [1.0001f32, -1.0001, f32::MAX, f32::MIN] {
            let bits = value.to_bits();
            assert_eq!(
                decode_wav(&wav(3, 1, 48_000, 32, &float_data(&[value]))),
                Err(AudioInputError::FloatOutOfRange {
                    sample_index: 0,
                    bits
                })
            );
        }
        assert_eq!(
            decode_wav(&wav(3, 1, 48_000, 16, &[0, 0])),
            Err(AudioInputError::UnsupportedFloatBits(16))
        );
    }
    #[test]
    fn extensible_malformed_subtype_and_valid_bits_are_typed_rejected() {
        let good = extensible_fmt(&KSDATAFORMAT_SUBTYPE_PCM, 1, 48_000, 16, 16, 22);
        assert_eq!(
            decode_wav(&wav_with_fmt(&good[..36], &[0, 0])),
            Err(AudioInputError::ExtensibleFormatTooShort)
        );
        let cb21 = extensible_fmt(&KSDATAFORMAT_SUBTYPE_PCM, 1, 48_000, 16, 16, 21);
        assert_eq!(
            decode_wav(&wav_with_fmt(&cb21, &[0, 0])),
            Err(AudioInputError::InvalidExtensibleCbSize(21))
        );
        let zero_valid = extensible_fmt(&KSDATAFORMAT_SUBTYPE_PCM, 1, 48_000, 16, 0, 22);
        assert_eq!(
            decode_wav(&wav_with_fmt(&zero_valid, &[0, 0])),
            Err(AudioInputError::InvalidValidBits {
                valid: 0,
                container: 16
            })
        );
        let over_valid = extensible_fmt(&KSDATAFORMAT_SUBTYPE_PCM, 1, 48_000, 16, 17, 22);
        assert_eq!(
            decode_wav(&wav_with_fmt(&over_valid, &[0, 0])),
            Err(AudioInputError::InvalidValidBits {
                valid: 17,
                container: 16
            })
        );
        let float24 = extensible_fmt(&KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, 1, 48_000, 32, 24, 22);
        assert_eq!(
            decode_wav(&wav_with_fmt(&float24, &[0; 4])),
            Err(AudioInputError::InvalidValidBits {
                valid: 24,
                container: 32
            })
        );
        let mut unknown = KSDATAFORMAT_SUBTYPE_PCM;
        unknown[0] = 2;
        assert_eq!(
            decode_wav(&wav_with_fmt(
                &extensible_fmt(&unknown, 1, 48_000, 16, 16, 22),
                &[0, 0]
            )),
            Err(AudioInputError::UnsupportedExtensibleSubformat(unknown))
        );
        let badbits = extensible_fmt(&KSDATAFORMAT_SUBTYPE_PCM, 1, 48_000, 12, 12, 22);
        assert_eq!(
            decode_wav(&wav_with_fmt(&badbits, &[0, 0])),
            Err(AudioInputError::UnsupportedBits(12))
        );
        let badfloat = extensible_fmt(&KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, 1, 48_000, 16, 16, 22);
        assert_eq!(
            decode_wav(&wav_with_fmt(&badfloat, &[0, 0])),
            Err(AudioInputError::UnsupportedFloatBits(16))
        );
    }
    #[test]
    fn pcm16_stereo_is_decoded_and_canonicalized_without_changing_samples() {
        let samples = [0i16, i16::MAX, i16::MIN, 123, -456, 32767];
        let data: Vec<u8> = samples.iter().flat_map(|x| x.to_le_bytes()).collect();
        let raw = wav(1, 2, 16_000, 16, &data);
        let got = decode_wav(&raw).unwrap();
        assert_eq!(
            (
                got.sample_rate(),
                got.channels(),
                got.frames(),
                got.duration_us()
            ),
            (16_000, 2, 3, 187)
        );
        assert_eq!(got.samples(), &samples);
        assert_eq!(got.pcm_s16le(), data);
        assert_eq!(got.canonical_wav(), raw);
        let url = got.data_url();
        assert!(url.starts_with(AUDIO_WAV_DATA_URL_PREFIX));
        assert!((url.len() - AUDIO_WAV_DATA_URL_PREFIX.len()) % 4 == 0);
        assert!(url.len() > AUDIO_WAV_DATA_URL_PREFIX.len());
    }
    #[test]
    fn pcm8_24_32_are_really_decoded_to_deterministic_signed16() {
        let eight = decode_wav(&wav(1, 1, 8_000, 8, &[0, 128, 255])).unwrap();
        assert_eq!(eight.samples(), &[-32768, 0, 32512]);
        let twentyfour = decode_wav(&wav(
            1,
            1,
            8_000,
            24,
            &[0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0xff, 0xff, 0x7f],
        ))
        .unwrap();
        assert_eq!(twentyfour.samples(), &[-32768, 0, 32767]);
        let thirtytwo = decode_wav(&wav(
            1,
            1,
            8_000,
            32,
            &[
                0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0x7f,
            ],
        ))
        .unwrap();
        assert_eq!(thirtytwo.samples(), &[-32768, 0, 32767]);
        for x in [eight, twentyfour, thirtytwo] {
            assert_eq!(
                decode_wav(&x.canonical_wav()).unwrap().samples(),
                x.samples()
            );
        }
    }
    #[test]
    fn malformed_or_unsupported_wav_is_refused_not_silently_injected() {
        assert_eq!(
            decode_wav(&wav(2, 1, 16_000, 16, &[0, 0])),
            Err(AudioInputError::UnsupportedFormat(2))
        );
        assert_eq!(
            decode_wav(&wav(1, 1, 16_000, 16, &[0])),
            Err(AudioInputError::PcmNotFrameAligned {
                bytes: 1,
                block_align: 2
            })
        );
        assert_eq!(
            decode_wav(&wav(1, 0, 16_000, 16, &[])),
            Err(AudioInputError::InvalidChannels(0))
        );
        assert_eq!(
            decode_wav(&wav(1, 1, 0, 16, &[0, 0])),
            Err(AudioInputError::InvalidSampleRate(0))
        );
        assert_eq!(
            decode_wav(&wav(1, 1, 16_000, 16, &[])),
            Err(AudioInputError::EmptyPcm)
        );
        let mut bad = wav(1, 1, 16_000, 16, &[0, 0]);
        bad[4] ^= 1;
        assert!(matches!(
            decode_wav(&bad),
            Err(AudioInputError::RiffSizeMismatch { .. })
        ));
        assert_eq!(decode_wav(b"RIFF"), Err(AudioInputError::TooShort));
        // An 8-bit source expands 2x to signed16; bound decoded bytes independently of file size.
        let too_much = vec![128u8; MAX_CAPTURE_PCM_BYTES / 2 + 1];
        assert_eq!(
            decode_wav(&wav(1, 1, 8000, 8, &too_much)),
            Err(AudioInputError::DecodedPcmTooLarge {
                bytes: MAX_CAPTURE_PCM_BYTES + 2,
                limit: MAX_CAPTURE_PCM_BYTES
            })
        );
    }
    #[test]
    fn raw_slice_bound_applies_to_every_public_decode_entry() {
        // A valid PCM16 WAV exactly at the raw limit is accepted, and its decoded bytes remain under the separate cap.
        let boundary_data = vec![0u8; MAX_AUDIO_FILE_BYTES - 44];
        let boundary = wav(1, 1, 8_000, 16, &boundary_data);
        assert_eq!(boundary.len(), MAX_AUDIO_FILE_BYTES);
        assert!(decode_wav(&boundary).is_ok());
        drop(boundary);
        drop(boundary_data);
        // Valid PCM16 WAV with total raw length exactly 16 MiB + 2 bytes. Its decoded
        // PCM16 byte count is MAX-42 (<MAX_CAPTURE_PCM_BYTES), so before F1 this
        // raw slice was accepted although capture(path) refused the same bytes.
        let over_data = vec![0u8; MAX_AUDIO_FILE_BYTES - 42];
        let over = wav(1, 1, 8_000, 16, &over_data);
        assert_eq!(over.len(), MAX_AUDIO_FILE_BYTES + 2);
        let expected = Err(AudioInputError::FileTooLarge {
            bytes: (MAX_AUDIO_FILE_BYTES + 2) as u64,
            limit: MAX_AUDIO_FILE_BYTES,
        });
        assert_eq!(decode_wav(&over), expected);
        assert_eq!(
            AudioFileProducer::decode(&over),
            Err(AudioInputError::FileTooLarge {
                bytes: (MAX_AUDIO_FILE_BYTES + 2) as u64,
                limit: MAX_AUDIO_FILE_BYTES
            })
        );
    }
    #[test]
    fn prepared_block_is_the_formal_audio_sample_and_generation_is_preserved() {
        let got = decode_wav(&wav(1, 1, 8_000, 16, &[1, 0, 2, 0])).unwrap();
        let url = got.data_url();
        let block = got.prepared_block(7, 13, 999);
        assert_eq!(block.feed, 7);
        assert_eq!(block.generation, 13);
        assert_eq!(block.prepared_us, 999);
        assert_eq!(block.sample, PreparedSample::Audio(vec![url]));
    }
}
