//! Video-to-image encodings and the frame timeline (ring buffer and sampling).
//!
//! Owned by tasks T-V1 and T-V2. See `docs/ARCHITECTURE.md` section 10.
//! `observer` is a read-only test and diagnosis tool; see `docs/TIMELINE.md`.
pub mod encode;
pub mod codec;
pub mod frame;
pub mod audio;
pub mod audio_stream;
pub mod observer;
pub mod ready;
pub mod timeline;
