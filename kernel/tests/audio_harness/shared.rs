//! Shared WAVE-fixture and PCM helpers for `audio_file_cli.rs` and
//! `audio_formal_request_cli.rs`.
//!
//! Both integration tests include this file with
//! `#[path = "audio_harness/shared.rs"] mod shared;`, so it is not an
//! integration test target of its own. Test cases, assertions and
//! file-specific helpers (`run`, `temp`, `records`/`rows`, `config`) stay in
//! the two test files.

use hyperreactor_kernel::{
    checkpoint::hex_bytes,
    media::audio::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE},
    native::sha256,
};
use std::{fs, path::PathBuf, sync::atomic::AtomicU64};

pub(crate) static NEXT: AtomicU64 = AtomicU64::new(0);
pub(crate) struct Temp(pub(crate) PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
pub(crate) fn digest(bytes: &[u8]) -> String {
    hex_bytes(&sha256(bytes))
}
pub(crate) fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(id);
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    if payload.len() & 1 == 1 {
        v.push(0);
    }
    v
}
pub(crate) fn riff(parts: &[Vec<u8>]) -> Vec<u8> {
    let body: usize = parts.iter().map(Vec::len).sum();
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&((4 + body) as u32).to_le_bytes());
    v.extend_from_slice(b"WAVE");
    for p in parts {
        v.extend_from_slice(p);
    }
    v
}
pub(crate) fn pcm_fmt(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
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
pub(crate) fn ext_pcm12_fmt(channels: u16, rate: u32) -> Vec<u8> {
    let mut f = pcm_fmt(WAVE_FORMAT_EXTENSIBLE, channels, rate, 16);
    f.extend_from_slice(&22u16.to_le_bytes());
    f.extend_from_slice(&12u16.to_le_bytes());
    f.extend_from_slice(&0u32.to_le_bytes());
    f.extend_from_slice(&KSDATAFORMAT_SUBTYPE_PCM);
    f
}
pub(crate) fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}
pub(crate) fn canonical_wav(rate: u32, channels: u16, pcm: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&channels.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    v.extend_from_slice(&(channels * 2).to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    v.extend_from_slice(pcm);
    v
}
