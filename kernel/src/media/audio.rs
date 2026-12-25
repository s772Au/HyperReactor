//! Bounded real-file PCM/WAVE producer for the formal `PreparedSample::Audio` path.
//!
//! Scope is deliberately narrow: a trusted local embedder reads a RIFF/WAVE
//! PCM file, this module validates and decodes it, and returns a canonical
//! 16-bit PCM WAVE data URL attached to an ordinary `PreparedBlock`. The block
//! enters a live round only through `Host::stage_captured_audio` (same
//! generation/Handle/configuration-version visibility as every other staged
//! input). There is no microphone capture, resampling, speech recognition,
//! full-duplex session, or claim that a file is live voice.
//!
//! Canonicalization is deterministic and lossy only when the source is wider
//! than 16 bits: 24/32-bit signed PCM keeps its most-significant 16 bits;
//! unsigned 8-bit PCM maps 128 to zero and expands to 16 bits. Sample rate,
//! channel count and interleaved frame order are preserved. No clipping or
//! resampling is performed.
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
/// Audio is a local staged input, not a background polling producer.
pub const AUDIO_WAV_DATA_URL_PREFIX: &str = "data:audio/wav;base64,";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioInputError {
    Io(String),
    FileTooLarge { bytes: u64, limit: usize },
    DecodedPcmTooLarge { bytes: usize, limit: usize },
    TooShort,
    NotRiffWave,
    RiffSizeMismatch { declared: u64, actual: u64 },
    TruncatedChunk { id: [u8; 4] },
    ChunkOverflow,
    DuplicateFormat,
    DuplicateData,
    MissingFormat,
    MissingData,
    FormatTooShort,
    UnsupportedFormat(u16),
    UnsupportedBits(u16),
    InvalidChannels(u16),
    InvalidSampleRate(u32),
    InvalidBlockAlign { declared: u16, expected: u32 },
    InvalidByteRate { declared: u32, expected: u32 },
    EmptyPcm,
    PcmNotFrameAligned { bytes: usize, block_align: u16 },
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

/// Strict bounded PCM WAVE decoder. Unknown RIFF chunks are skipped, but the
/// RIFF declared size, format chunk, alignment and frame completeness are checked.
pub fn decode_wav(bytes: &[u8]) -> Result<CapturedAudio, AudioInputError> {
    // F1: the raw bound belongs to decoding itself, not only the path reader.
    // Both `AudioFileProducer::decode` and direct slices pass through here.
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
    let mut fmt: Option<(u16, u16, u32, u16, u32, u16)> = None;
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
            fmt = Some((
                io_u16(bytes, start),
                io_u16(bytes, start + 2),
                io_u32(bytes, start + 4),
                io_u16(bytes, start + 12),
                io_u32(bytes, start + 8),
                io_u16(bytes, start + 14),
            ));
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
    let (format, channels, sample_rate, block_align, byte_rate, bits) =
        fmt.ok_or(AudioInputError::MissingFormat)?;
    let data = data.ok_or(AudioInputError::MissingData)?;
    if format != 1 {
        return Err(AudioInputError::UnsupportedFormat(format));
    }
    if !(1..=MAX_AUDIO_CHANNELS).contains(&channels) {
        return Err(AudioInputError::InvalidChannels(channels));
    }
    if sample_rate == 0 || sample_rate > 384_000 {
        return Err(AudioInputError::InvalidSampleRate(sample_rate));
    }
    if !matches!(bits, 8 | 16 | 24 | 32) {
        return Err(AudioInputError::UnsupportedBits(bits));
    }
    let bytes_per_sample = bits as u32 / 8;
    let expected_align = channels as u32 * bytes_per_sample;
    if u32::from(block_align) != expected_align {
        return Err(AudioInputError::InvalidBlockAlign {
            declared: block_align,
            expected: expected_align,
        });
    }
    let expected_rate =
        sample_rate
            .checked_mul(expected_align)
            .ok_or(AudioInputError::InvalidByteRate {
                declared: byte_rate,
                expected: u32::MAX,
            })?;
    if byte_rate != expected_rate {
        return Err(AudioInputError::InvalidByteRate {
            declared: byte_rate,
            expected: expected_rate,
        });
    }
    if data.is_empty() {
        return Err(AudioInputError::EmptyPcm);
    }
    if data.len() % block_align as usize != 0 {
        return Err(AudioInputError::PcmNotFrameAligned {
            bytes: data.len(),
            block_align,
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
    match bits {
        8 => {
            for &b in data {
                samples.push((i16::from(b) - 128) << 8);
            }
        }
        16 => {
            for c in data.chunks_exact(2) {
                samples.push(i16::from_le_bytes([c[0], c[1]]));
            }
        }
        24 => {
            for c in data.chunks_exact(3) {
                let raw = i32::from(c[0]) | (i32::from(c[1]) << 8) | (i32::from(c[2]) << 16);
                let signed = if raw & 0x80_00_00 != 0 {
                    raw | !0x00ff_ffff
                } else {
                    raw
                };
                samples.push((signed >> 8) as i16);
            }
        }
        32 => {
            for c in data.chunks_exact(4) {
                samples.push((i32::from_le_bytes([c[0], c[1], c[2], c[3]]) >> 16) as i16);
            }
        }
        _ => unreachable!(),
    }
    Ok(CapturedAudio {
        sample_rate,
        channels,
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
            decode_wav(&wav(3, 1, 16_000, 16, &[0, 0])),
            Err(AudioInputError::UnsupportedFormat(3))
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
