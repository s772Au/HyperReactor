//! Bounded incremental reader for a real local RIFF/WAVE file.
//!
//! This is a *file chunk producer*, not a microphone, live hardware clock,
//! audio playback pacer or full-duplex session. Opening validates only the
//! RIFF header, walks chunk headers by seeking (unknown payloads are never
//! read), reads the small `fmt ` payload, and remembers the framed `data`
//! window. Each `next_chunk` reads at most the configured frame-aligned raw
//! bytes from that window, wraps them with the original format chunk in a
//! small in-memory WAVE container, and reuses `audio::decode_wav` for every
//! supported PCM / WAVE_FORMAT_EXTENSIBLE PCM / finite IEEE_FLOAT32 rule.
//! The returned `CapturedAudio` carries canonical signed16 samples and its
//! `data_url()` is a strict base64 canonical PCM16 WAVE for that chunk.
//!
//! Fixed total bounds apply before any chunk is emitted: the whole on-disk
//! RIFF file must be <= `MAX_AUDIO_FILE_BYTES`, and the declared framed data
//! must decode to <= `MAX_CAPTURE_PCM_BYTES`. Chunking cannot bypass either.
//! Caller-supplied `CapturedAudio::prepared_block` timestamps are staging
//! instants only; this module never sleeps, paces, loops back, or claims that
//! consuming a chunk means a real-time sample clock advanced.

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::media::audio::{
    AudioInputError, CapturedAudio, MAX_AUDIO_CHANNELS, MAX_AUDIO_FILE_BYTES,
    MAX_CAPTURE_PCM_BYTES, decode_wav,
};

/// Default maximum raw framed bytes read per chunk.
pub const DEFAULT_AUDIO_STREAM_CHUNK_BYTES: usize = 16 * 1024;
/// Hard maximum configured chunk bound. The total raw/decoded caps still apply.
pub const MAX_AUDIO_STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// `fmt ` payloads larger than this are refused instead of allocated by the stream.
pub const MAX_AUDIO_STREAM_FMT_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioStreamConfig {
    /// Upper bound for raw bytes per emitted chunk (1..=64KiB). A chunk is
    /// rounded down to whole interleaved frames and the last chunk may be smaller.
    pub max_chunk_bytes: usize,
}
impl Default for AudioStreamConfig {
    fn default() -> Self {
        Self {
            max_chunk_bytes: DEFAULT_AUDIO_STREAM_CHUNK_BYTES,
        }
    }
}
impl AudioStreamConfig {
    pub const fn new(max_chunk_bytes: usize) -> Self {
        Self { max_chunk_bytes }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioStreamError {
    /// Header/format/total-cap validation shares the file producer's typed errors.
    Input(AudioInputError),
    InvalidChunkBytes {
        requested: usize,
        max: usize,
    },
    ChunkBoundBelowFrame {
        requested: usize,
        frame_bytes: usize,
    },
    FormatChunkTooLarge {
        bytes: usize,
        limit: usize,
    },
    /// The backing file ended before the declared data window could be read.
    TruncatedStreamData {
        chunk_index: usize,
        expected: usize,
        actual: usize,
    },
    /// Per-chunk normalization failed; sample-indexed errors are offset to the global interleaved sample index.
    ChunkDecode {
        chunk_index: usize,
        error: AudioInputError,
    },
    DecodedFrameMismatch {
        expected: usize,
        actual: usize,
        sample_rate_matches: bool,
        channels_match: bool,
    },
}
impl fmt::Display for AudioStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for AudioStreamError {}
impl From<AudioInputError> for AudioStreamError {
    fn from(error: AudioInputError) -> Self {
        Self::Input(error)
    }
}

/// An open, validated file stream. Fields are private; reading advances only by whole frames.
#[derive(Debug)]
pub struct AudioFileStream {
    file: File,
    fmt_payload: Vec<u8>,
    data_offset: u64,
    data_bytes: u64,
    max_chunk_bytes: usize,
    block_align: usize,
    sample_rate: u32,
    channels: u16,
    total_frames: u64,
    next_frame: u64,
    chunk_index: usize,
    bytes_read: u64,
}
impl AudioFileStream {
    /// Open a real file, bound-check it, and locate/validate `fmt ` and `data`.
    /// No PCM data bytes are read here; only headers and the small fmt payload are read.
    pub fn open(
        path: impl AsRef<Path>,
        config: AudioStreamConfig,
    ) -> Result<Self, AudioStreamError> {
        if config.max_chunk_bytes == 0 || config.max_chunk_bytes > MAX_AUDIO_STREAM_CHUNK_BYTES {
            return Err(AudioStreamError::InvalidChunkBytes {
                requested: config.max_chunk_bytes,
                max: MAX_AUDIO_STREAM_CHUNK_BYTES,
            });
        }
        let mut file = File::open(path.as_ref()).map_err(|e| AudioInputError::Io(e.to_string()))?;
        let file_len = file
            .metadata()
            .map_err(|e| AudioInputError::Io(e.to_string()))?
            .len();
        if file_len > MAX_AUDIO_FILE_BYTES as u64 {
            return Err(AudioInputError::FileTooLarge {
                bytes: file_len,
                limit: MAX_AUDIO_FILE_BYTES,
            }
            .into());
        }
        let mut bytes_read = 0u64;
        let mut riff = [0u8; 12];
        let got =
            fill_at(&mut file, 0, &mut riff, &mut bytes_read).map_err(AudioStreamError::Input)?;
        if got < 12 {
            return Err(AudioInputError::TooShort.into());
        }
        if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
            return Err(AudioInputError::NotRiffWave.into());
        }
        let declared = u64::from(u32::from_le_bytes([riff[4], riff[5], riff[6], riff[7]])) + 8;
        if declared != file_len {
            return Err(AudioInputError::RiffSizeMismatch {
                declared,
                actual: file_len,
            }
            .into());
        }
        let mut fmt_payload: Option<Vec<u8>> = None;
        let mut data_loc: Option<(u64, u64)> = None;
        let mut at = 12u64;
        while at < file_len {
            if file_len - at < 8 {
                return Err(AudioInputError::TruncatedChunk { id: [0; 4] }.into());
            }
            let mut h = [0u8; 8];
            let got =
                fill_at(&mut file, at, &mut h, &mut bytes_read).map_err(AudioStreamError::Input)?;
            if got < 8 {
                return Err(AudioInputError::TruncatedChunk { id: [0; 4] }.into());
            }
            let mut id = [0u8; 4];
            id.copy_from_slice(&h[0..4]);
            let size = u64::from(u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
            let start = at.checked_add(8).ok_or(AudioInputError::ChunkOverflow)?;
            let end = start
                .checked_add(size)
                .ok_or(AudioInputError::ChunkOverflow)?;
            if end > file_len {
                return Err(AudioInputError::TruncatedChunk { id }.into());
            }
            if &id == b"fmt " {
                if fmt_payload.is_some() {
                    return Err(AudioInputError::DuplicateFormat.into());
                }
                if size > MAX_AUDIO_STREAM_FMT_BYTES as u64 {
                    return Err(AudioStreamError::FormatChunkTooLarge {
                        bytes: size as usize,
                        limit: MAX_AUDIO_STREAM_FMT_BYTES,
                    });
                }
                let mut payload = vec![0u8; size as usize];
                let got = fill_at(&mut file, start, &mut payload, &mut bytes_read)
                    .map_err(AudioStreamError::Input)?;
                if got as u64 != size {
                    return Err(AudioInputError::TruncatedChunk { id }.into());
                }
                fmt_payload = Some(payload);
            } else if &id == b"data" {
                if data_loc.is_some() {
                    return Err(AudioInputError::DuplicateData.into());
                }
                data_loc = Some((start, size));
            }
            at = end + (size & 1);
            if at > file_len {
                return Err(AudioInputError::TruncatedChunk { id }.into());
            }
        }
        let fmt_payload = fmt_payload.ok_or(AudioInputError::MissingFormat)?;
        let (data_offset, data_bytes) = data_loc.ok_or(AudioInputError::MissingData)?;
        if fmt_payload.len() < 16 {
            return Err(AudioInputError::FormatTooShort.into());
        }
        let declared_align = u16::from_le_bytes([fmt_payload[12], fmt_payload[13]]) as usize;
        // Validate the original fmt through the same public decoder and caps. One
        // synthetically zero raw frame is enough for metadata validation; fixed
        // float samples 0.0 and PCM padding bits zero are valid for normal formats.
        let probe_raw_len = if declared_align == 0 {
            1
        } else {
            declared_align
        };
        let probe_raw = vec![0u8; probe_raw_len];
        let probe = decode_wav(&wrap_wave_chunk(&fmt_payload, &probe_raw))?;
        let channels = probe.channels();
        let sample_rate = probe.sample_rate();
        if channels == 0 || channels > MAX_AUDIO_CHANNELS {
            return Err(AudioInputError::InvalidChannels(channels).into());
        }
        let block_align = declared_align;
        if config.max_chunk_bytes < block_align {
            return Err(AudioStreamError::ChunkBoundBelowFrame {
                requested: config.max_chunk_bytes,
                frame_bytes: block_align,
            });
        }
        if data_bytes == 0 {
            return Err(AudioInputError::EmptyPcm.into());
        }
        if data_bytes % block_align as u64 != 0 {
            return Err(AudioInputError::PcmNotFrameAligned {
                bytes: data_bytes as usize,
                block_align: block_align as u16,
            }
            .into());
        }
        let total_frames = data_bytes / block_align as u64;
        let total_decoded = usize::try_from(total_frames)
            .ok()
            .and_then(|n| n.checked_mul(channels as usize))
            .and_then(|n| n.checked_mul(2))
            .ok_or(AudioInputError::DecodedPcmTooLarge {
                bytes: usize::MAX,
                limit: MAX_CAPTURE_PCM_BYTES,
            })?;
        if total_decoded > MAX_CAPTURE_PCM_BYTES {
            return Err(AudioInputError::DecodedPcmTooLarge {
                bytes: total_decoded,
                limit: MAX_CAPTURE_PCM_BYTES,
            }
            .into());
        }
        Ok(Self {
            file,
            fmt_payload,
            data_offset,
            data_bytes,
            max_chunk_bytes: config.max_chunk_bytes,
            block_align,
            sample_rate,
            channels,
            total_frames,
            next_frame: 0,
            chunk_index: 0,
            bytes_read,
        })
    }
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    pub fn channels(&self) -> u16 {
        self.channels
    }
    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }
    pub fn remaining_frames(&self) -> u64 {
        self.total_frames - self.next_frame
    }
    pub fn frames_emitted(&self) -> u64 {
        self.next_frame
    }
    pub fn chunks_emitted(&self) -> usize {
        self.chunk_index
    }
    pub fn max_chunk_bytes(&self) -> usize {
        self.max_chunk_bytes
    }
    /// Largest whole-frame raw payload a non-final chunk can emit.
    pub fn max_frames_per_chunk(&self) -> usize {
        self.max_chunk_bytes / self.block_align
    }
    /// Bytes actually read from disk so far (header, fmt, emitted data chunks).
    /// Seeks over unknown/data payloads do not count; clean EOF needs no read.
    pub fn bytes_read(&self) -> u64 {
        self.bytes_read
    }
    pub fn data_bytes(&self) -> u64 {
        self.data_bytes
    }
    /// Read the next frame-aligned raw data chunk and normalize it through the
    /// shared decoder. `Ok(None)` means all declared frames were emitted; further
    /// calls stay at EOF without reading. A failed read/decode emits nothing and
    /// does not advance the frame cursor, so a retry fails on the same position.
    pub fn next_chunk(&mut self) -> Result<Option<CapturedAudio>, AudioStreamError> {
        if self.next_frame >= self.total_frames {
            return Ok(None);
        }
        let max_frames = self.max_chunk_bytes / self.block_align;
        let frames = (self.total_frames - self.next_frame).min(max_frames as u64) as usize;
        let expected_bytes = frames
            .checked_mul(self.block_align)
            .ok_or(AudioInputError::ChunkOverflow)?;
        let offset = self.data_offset + self.next_frame * self.block_align as u64;
        let mut raw = vec![0u8; expected_bytes];
        let actual = fill_at(&mut self.file, offset, &mut raw, &mut self.bytes_read)
            .map_err(AudioStreamError::Input)?;
        if actual != expected_bytes {
            return Err(AudioStreamError::TruncatedStreamData {
                chunk_index: self.chunk_index,
                expected: expected_bytes,
                actual,
            });
        }
        let wrapped = wrap_wave_chunk(&self.fmt_payload, &raw);
        let base_sample_index = self.next_frame as usize * self.channels as usize;
        let decoded = decode_wav(&wrapped).map_err(|error| AudioStreamError::ChunkDecode {
            chunk_index: self.chunk_index,
            error: offset_sample_error(error, base_sample_index),
        })?;
        if decoded.frames() != frames
            || decoded.sample_rate() != self.sample_rate
            || decoded.channels() != self.channels
        {
            return Err(AudioStreamError::DecodedFrameMismatch {
                expected: frames,
                actual: decoded.frames(),
                sample_rate_matches: decoded.sample_rate() == self.sample_rate,
                channels_match: decoded.channels() == self.channels,
            });
        }
        self.next_frame += frames as u64;
        self.chunk_index += 1;
        Ok(Some(decoded))
    }
}

fn offset_sample_error(error: AudioInputError, base: usize) -> AudioInputError {
    match error {
        AudioInputError::NonZeroPcmPadding {
            sample_index,
            container_bits,
            valid_bits,
            raw_bits,
        } => AudioInputError::NonZeroPcmPadding {
            sample_index: base + sample_index,
            container_bits,
            valid_bits,
            raw_bits,
        },
        AudioInputError::NonFiniteFloat { sample_index, bits } => AudioInputError::NonFiniteFloat {
            sample_index: base + sample_index,
            bits,
        },
        AudioInputError::FloatOutOfRange { sample_index, bits } => {
            AudioInputError::FloatOutOfRange {
                sample_index: base + sample_index,
                bits,
            }
        }
        other => other,
    }
}
/// Fill `buf` from absolute offset; returns bytes actually read. Short EOF is
/// reported to the caller so data chunks can produce a typed TruncatedStreamData.
fn fill_at(
    file: &mut File,
    offset: u64,
    buf: &mut [u8],
    bytes_read: &mut u64,
) -> Result<usize, AudioInputError> {
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| AudioInputError::Io(e.to_string()))?;
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => {
                filled += n;
                *bytes_read = bytes_read.saturating_add(n as u64);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(AudioInputError::Io(e.to_string())),
        }
    }
    Ok(filled)
}
/// Wrap raw bytes with the original fmt chunk in a small valid RIFF container for
/// reuse of `decode_wav`. Odd fmt/data sizes include their RIFF pad byte.
fn wrap_wave_chunk(fmt_payload: &[u8], raw: &[u8]) -> Vec<u8> {
    let fmt_pad = fmt_payload.len() & 1;
    let data_pad = raw.len() & 1;
    let size_after_riff = 4u64
        + 8
        + fmt_payload.len() as u64
        + fmt_pad as u64
        + 8
        + raw.len() as u64
        + data_pad as u64;
    let mut v = Vec::with_capacity(8 + size_after_riff as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(size_after_riff as u32).to_le_bytes());
    v.extend_from_slice(b"WAVE");
    v.extend_from_slice(b"fmt ");
    v.extend_from_slice(&(fmt_payload.len() as u32).to_le_bytes());
    v.extend_from_slice(fmt_payload);
    if fmt_pad == 1 {
        v.push(0);
    }
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    v.extend_from_slice(raw);
    if data_pad == 1 {
        v.push(0);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::audio::{
        AUDIO_WAV_DATA_URL_PREFIX, KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE,
    };
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct TempWav(PathBuf);
    impl Drop for TempWav {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    fn temp_wav(bytes: &[u8]) -> TempWav {
        let path = std::env::temp_dir().join(format!(
            "hr-phase52-stream-{}-{}.wav",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, bytes).unwrap();
        TempWav(path)
    }
    fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(id);
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
        if payload.len() & 1 == 1 {
            v.push(0);
        }
        v
    }
    fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body: usize = chunks.iter().map(Vec::len).sum();
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&((4 + body) as u32).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        for c in chunks {
            v.extend_from_slice(c);
        }
        v
    }
    fn pcm_fmt(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
        let align = channels * bits / 8;
        let mut f = Vec::new();
        f.extend_from_slice(&tag.to_le_bytes());
        f.extend_from_slice(&channels.to_le_bytes());
        f.extend_from_slice(&rate.to_le_bytes());
        f.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        f.extend_from_slice(&align.to_le_bytes());
        f.extend_from_slice(&bits.to_le_bytes());
        f
    }
    fn ext_fmt(guid: &[u8; 16], channels: u16, rate: u32, bits: u16, valid: u16) -> Vec<u8> {
        let mut f = pcm_fmt(WAVE_FORMAT_EXTENSIBLE, channels, rate, bits);
        f.extend_from_slice(&22u16.to_le_bytes());
        f.extend_from_slice(&valid.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(guid);
        assert_eq!(f.len(), 40);
        f
    }
    #[test]
    fn streams_frame_aligned_chunks_in_order_fraction_unknown_odd_seek_and_eof() {
        let samples: Vec<i16> = vec![
            0, 1, -1, 100, -100, 32767, -32768, 1234, -2345, 30000, -30000, 7, -7, 42,
        ];
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let fmt = chunk(b"fmt ", &pcm_fmt(1, 2, 44_100, 16));
        // Unknown odd chunks before fmt and after data: open reads only their headers, seeks over payload/pad.
        let junk = chunk(b"JUNK", &[0x11, 0x22, 0x33]);
        let tail = chunk(b"LIST", &[1, 2, 3, 4, 5]);
        let bytes = riff(&[
            junk.clone(),
            fmt.clone(),
            chunk(b"data", &data),
            tail.clone(),
        ]);
        let t = temp_wav(&bytes);
        let mut stream = AudioFileStream::open(&t.0, AudioStreamConfig::new(8)).unwrap();
        assert_eq!(
            (
                stream.sample_rate(),
                stream.channels(),
                stream.total_frames()
            ),
            (44_100, 2, 7)
        );
        assert_eq!(
            (
                stream.max_frames_per_chunk(),
                stream.max_chunk_bytes(),
                stream.remaining_frames()
            ),
            (2, 8, 7)
        );
        assert_eq!(stream.data_bytes(), 28);
        // Header 12 + JUNK hdr8 + fmt hdr8/payload16 + data hdr8 + tail hdr8 =60; none of the payload/pad of unknown/data chunks was read.
        assert_eq!(stream.bytes_read(), 60);
        assert!(stream.bytes_read() < bytes.len() as u64);
        let mut expected_frames = 0usize;
        let mut sizes = Vec::new();
        let mut read_after_chunks = 0u64;
        let mut index = 0usize;
        while let Some(chunk_audio) = stream.next_chunk().unwrap() {
            let frames = (7 - expected_frames).min(2);
            let count = frames * 2;
            assert_eq!(
                chunk_audio.samples(),
                &samples[expected_frames * 2..expected_frames * 2 + count],
                "chunk {index} preserves order/endian/framing"
            );
            assert_eq!(
                (
                    chunk_audio.sample_rate(),
                    chunk_audio.channels(),
                    chunk_audio.frames()
                ),
                (44_100, 2, frames)
            );
            assert_eq!(
                decode_wav(&chunk_audio.canonical_wav()).unwrap(),
                chunk_audio
            );
            assert!(
                chunk_audio
                    .data_url()
                    .starts_with(AUDIO_WAV_DATA_URL_PREFIX)
            );
            sizes.push(frames * 4);
            read_after_chunks += (frames * 4) as u64;
            expected_frames += frames;
            index += 1;
            assert_eq!(stream.frames_emitted(), expected_frames as u64);
            assert_eq!(stream.chunks_emitted(), index);
            assert_eq!(stream.bytes_read(), 60 + read_after_chunks);
        }
        assert_eq!(
            sizes,
            vec![8, 8, 8, 4],
            "two-frame chunks then fractional last one-frame chunk"
        );
        assert_eq!(expected_frames, 7);
        assert_eq!(stream.frames_emitted(), 7);
        assert_eq!(stream.chunks_emitted(), 4);
        assert_eq!(stream.bytes_read(), 60 + 28);
        assert_eq!(
            stream.bytes_read(),
            bytes.len() as u64 - 10,
            "unknown payloads and RIFF padding remain unread"
        );
        assert!(stream.next_chunk().unwrap().is_none());
        assert!(stream.next_chunk().unwrap().is_none(), "EOF is idempotent");
        assert_eq!(stream.bytes_read(), 88);
    }
    #[test]
    fn extensible_pcm_valid12_and_float32_stream_reuse_exact_normalization() {
        let raw_pcm: Vec<u32> = vec![
            0x0000, 0x1000, 0x7ff0, 0x8000, 0xfff0, 0x1230, 0x0000, 0xabc0, 0x8000, 0x7ff0,
        ];
        let pcm_data: Vec<u8> = raw_pcm
            .iter()
            .flat_map(|v| (*v as u16).to_le_bytes())
            .collect();
        let pcm_expected: Vec<i16> = raw_pcm.iter().map(|v| *v as u16 as i16).collect();
        let pcm_file = riff(&[
            chunk(
                b"fmt ",
                &ext_fmt(&KSDATAFORMAT_SUBTYPE_PCM, 2, 48_000, 16, 12),
            ),
            chunk(b"data", &pcm_data),
        ]);
        let t = temp_wav(&pcm_file);
        let mut s = AudioFileStream::open(&t.0, AudioStreamConfig::new(8)).unwrap();
        assert_eq!((s.channels(), s.total_frames()), (2, 5));
        let mut got = Vec::new();
        let mut frames_per = Vec::new();
        let mut flags = Vec::new();
        while let Some(c) = s.next_chunk().unwrap() {
            frames_per.push(c.frames());
            got.extend_from_slice(c.samples());
            flags.push(decode_wav(&c.canonical_wav()).unwrap() == c);
        }
        assert_eq!(frames_per, vec![2, 2, 1]);
        assert_eq!(got, pcm_expected);
        assert!(flags.iter().all(|x| *x));
        // Classic IEEE float32 mono, odd five frames. Values are strict finite normalized.
        let values = [0.0f32, 0.25, -0.25, 1.0, -1.0];
        let float_data: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let float_file = riff(&[
            chunk(b"fmt ", &pcm_fmt(3, 1, 16_000, 32)),
            chunk(b"data", &float_data),
        ]);
        let t = temp_wav(&float_file);
        let mut s = AudioFileStream::open(&t.0, AudioStreamConfig::new(8)).unwrap();
        assert_eq!(s.channels(), 1);
        let mut out = Vec::new();
        let mut counts = Vec::new();
        while let Some(c) = s.next_chunk().unwrap() {
            counts.push(c.frames());
            assert_eq!(decode_wav(&c.canonical_wav()).unwrap(), c);
            out.extend_from_slice(c.samples());
        }
        assert_eq!(counts, vec![2, 2, 1]);
        assert_eq!(out, vec![0, 8192, -8192, 32767, -32768]);
    }
    #[test]
    fn chunk_normalization_errors_are_typed_global_and_do_not_advance() {
        // Float: first one-frame chunk succeeds, second frame is +Inf -> global sample index 1.
        let mut data = Vec::new();
        for v in [0.25f32, f32::INFINITY, 0.5] {
            data.extend_from_slice(&v.to_le_bytes());
        }
        let file = riff(&[
            chunk(b"fmt ", &pcm_fmt(3, 1, 8_000, 32)),
            chunk(b"data", &data),
        ]);
        let t = temp_wav(&file);
        let mut s = AudioFileStream::open(&t.0, AudioStreamConfig::new(4)).unwrap();
        assert_eq!(s.next_chunk().unwrap().unwrap().samples(), &[8192]);
        let err = AudioStreamError::ChunkDecode {
            chunk_index: 1,
            error: AudioInputError::NonFiniteFloat {
                sample_index: 1,
                bits: 0x7f80_0000,
            },
        };
        assert_eq!(s.next_chunk().unwrap_err(), err);
        assert_eq!(
            s.next_chunk().unwrap_err(),
            err,
            "failed chunk retries same position"
        );
        assert_eq!(
            (s.frames_emitted(), s.chunks_emitted(), s.remaining_frames()),
            (1, 1, 2)
        );
        // Extensible PCM16 valid12: first stereo frame good; second frame has nonzero low padding in first channel (global sample index 2).
        let raw: Vec<u16> = vec![0x1000, 0x2000, 0x3001, 0x4000];
        let pcm_data: Vec<u8> = raw.iter().flat_map(|v| v.to_le_bytes()).collect();
        let file = riff(&[
            chunk(
                b"fmt ",
                &ext_fmt(&KSDATAFORMAT_SUBTYPE_PCM, 2, 48_000, 16, 12),
            ),
            chunk(b"data", &pcm_data),
        ]);
        let t = temp_wav(&file);
        let mut s = AudioFileStream::open(&t.0, AudioStreamConfig::new(4)).unwrap();
        assert_eq!(s.next_chunk().unwrap().unwrap().samples(), &[4096, 8192]);
        let err = AudioStreamError::ChunkDecode {
            chunk_index: 1,
            error: AudioInputError::NonZeroPcmPadding {
                sample_index: 2,
                container_bits: 16,
                valid_bits: 12,
                raw_bits: 0x3001,
            },
        };
        assert_eq!(s.next_chunk().unwrap_err(), err);
        assert_eq!(s.next_chunk().unwrap_err(), err);
        assert_eq!((s.frames_emitted(), s.chunks_emitted()), (1, 1));
    }
    #[test]
    fn config_raw_decoded_and_format_chunk_bounds_fail_closed() {
        let good = riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 2, 44_100, 16)),
            chunk(b"data", &[0u8; 16]),
        ]);
        let t = temp_wav(&good);
        assert_eq!(
            AudioFileStream::open(&t.0, AudioStreamConfig::new(0)).unwrap_err(),
            AudioStreamError::InvalidChunkBytes {
                requested: 0,
                max: MAX_AUDIO_STREAM_CHUNK_BYTES
            }
        );
        assert_eq!(
            AudioFileStream::open(
                &t.0,
                AudioStreamConfig::new(MAX_AUDIO_STREAM_CHUNK_BYTES + 1)
            )
            .unwrap_err(),
            AudioStreamError::InvalidChunkBytes {
                requested: MAX_AUDIO_STREAM_CHUNK_BYTES + 1,
                max: MAX_AUDIO_STREAM_CHUNK_BYTES
            }
        );
        assert_eq!(
            AudioFileStream::open(&t.0, AudioStreamConfig::new(2)).unwrap_err(),
            AudioStreamError::ChunkBoundBelowFrame {
                requested: 2,
                frame_bytes: 4
            }
        );
        // Whole raw file cap is checked from metadata before reading (sparse oversized file is enough).
        let raw_path = std::env::temp_dir().join(format!(
            "hr-phase52-stream-rawcap-{}.wav",
            std::process::id()
        ));
        let _ = fs::remove_file(&raw_path);
        let f = File::create(&raw_path).unwrap();
        f.set_len(MAX_AUDIO_FILE_BYTES as u64 + 1).unwrap();
        drop(f);
        assert_eq!(
            AudioFileStream::open(&raw_path, AudioStreamConfig::default()).unwrap_err(),
            AudioStreamError::Input(AudioInputError::FileTooLarge {
                bytes: MAX_AUDIO_FILE_BYTES as u64 + 1,
                limit: MAX_AUDIO_FILE_BYTES
            })
        );
        let _ = fs::remove_file(&raw_path);
        // 8-bit mono data expands 2x: valid raw file under16MiB but decoded total exceeds16MiB before any chunk.
        let expanded = MAX_CAPTURE_PCM_BYTES / 2 + 1;
        let large = riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 8)),
            chunk(b"data", &vec![128u8; expanded]),
        ]);
        let t = temp_wav(&large);
        assert!(large.len() < MAX_AUDIO_FILE_BYTES);
        assert_eq!(
            AudioFileStream::open(&t.0, AudioStreamConfig::default()).unwrap_err(),
            AudioStreamError::Input(AudioInputError::DecodedPcmTooLarge {
                bytes: MAX_CAPTURE_PCM_BYTES + 2,
                limit: MAX_CAPTURE_PCM_BYTES
            })
        );
        assert_eq!(t.0.exists(), true);
        // Boundary file total raw exactly16MiB accepted as PCM32 mono; declared total decoded bytes is half the raw data < cap.
        let boundary_data_len = MAX_AUDIO_FILE_BYTES - 44;
        let boundary = riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 32)),
            chunk(b"data", &vec![0u8; boundary_data_len]),
        ]);
        assert_eq!(boundary.len(), MAX_AUDIO_FILE_BYTES);
        let t = temp_wav(&boundary);
        let s = AudioFileStream::open(&t.0, AudioStreamConfig::default()).unwrap();
        assert_eq!(s.total_frames() as usize, boundary_data_len / 4);
        // Oversized fmt chunk is refused without reading its payload (raw file itself is small).
        let huge_fmt = riff(&[
            chunk(b"fmt ", &vec![0u8; MAX_AUDIO_STREAM_FMT_BYTES + 1]),
            chunk(b"data", &[0u8; 4]),
        ]);
        let t = temp_wav(&huge_fmt);
        assert_eq!(
            AudioFileStream::open(&t.0, AudioStreamConfig::default()).unwrap_err(),
            AudioStreamError::FormatChunkTooLarge {
                bytes: MAX_AUDIO_STREAM_FMT_BYTES + 1,
                limit: MAX_AUDIO_STREAM_FMT_BYTES
            }
        );
    }
    #[test]
    fn malformed_chunk_addressing_truncation_padding_and_shrunk_backing_file_are_typed() {
        let fmt = chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 16));
        // Odd unknown tail with its mandatory RIFF pad byte omitted: riff size still matches actual bytes.
        let mut bad_tail = Vec::new();
        bad_tail.extend_from_slice(b"JUNK");
        bad_tail.extend_from_slice(&3u32.to_le_bytes());
        bad_tail.extend_from_slice(&[1, 2, 3]);
        let t = temp_wav(&riff(&[fmt.clone(), chunk(b"data", &[1, 0]), bad_tail]));
        assert_eq!(
            AudioFileStream::open(&t.0, AudioStreamConfig::default()).unwrap_err(),
            AudioStreamError::Input(AudioInputError::TruncatedChunk { id: *b"JUNK" })
        );
        // Declared data size exceeds actual payload even though RIFF declared size matches available bytes.
        let mut short_data = Vec::new();
        short_data.extend_from_slice(b"data");
        short_data.extend_from_slice(&10u32.to_le_bytes());
        short_data.extend_from_slice(&[0u8; 6]);
        let t = temp_wav(&riff(&[fmt.clone(), short_data]));
        assert_eq!(
            AudioFileStream::open(&t.0, AudioStreamConfig::default()).unwrap_err(),
            AudioStreamError::Input(AudioInputError::TruncatedChunk { id: *b"data" })
        );
        // PCM8 frame bytes=1, declared data size odd3 but the data chunk pad byte is missing.
        let fmt8 = chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 8));
        let mut no_pad = Vec::new();
        no_pad.extend_from_slice(b"data");
        no_pad.extend_from_slice(&3u32.to_le_bytes());
        no_pad.extend_from_slice(&[128, 128, 128]);
        let t = temp_wav(&riff(&[fmt8.clone(), no_pad]));
        assert_eq!(
            AudioFileStream::open(&t.0, AudioStreamConfig::default()).unwrap_err(),
            AudioStreamError::Input(AudioInputError::TruncatedChunk { id: *b"data" })
        );
        // Odd data payload WITH pad is legal (block_align1); next_chunk gets all three raw bytes and canonicalizes them.
        let file = riff(&[fmt8, chunk(b"data", &[128, 128, 128])]);
        let t = temp_wav(&file);
        let mut s = AudioFileStream::open(&t.0, AudioStreamConfig::new(2)).unwrap();
        let mut frames = Vec::new();
        while let Some(c) = s.next_chunk().unwrap() {
            frames.push(c.frames());
        }
        assert_eq!(frames, vec![2, 1]);
        // Truncate backing storage after open: next chunk reports actual bytes read, emits nothing, keeps cursor.
        let file = riff(&[fmt, chunk(b"data", &[0u8; 16])]);
        let t = temp_wav(&file);
        let mut s = AudioFileStream::open(&t.0, AudioStreamConfig::new(8)).unwrap();
        let f = fs::OpenOptions::new().write(true).open(&t.0).unwrap();
        f.set_len(12 + 8 + 16 + 8 + 4).unwrap();
        drop(f);
        assert_eq!(
            s.next_chunk().unwrap_err(),
            AudioStreamError::TruncatedStreamData {
                chunk_index: 0,
                expected: 8,
                actual: 4
            }
        );
        assert_eq!((s.frames_emitted(), s.chunks_emitted()), (0, 0));
        assert_eq!(
            s.next_chunk().unwrap_err(),
            AudioStreamError::TruncatedStreamData {
                chunk_index: 0,
                expected: 8,
                actual: 4
            }
        );
    }
}
