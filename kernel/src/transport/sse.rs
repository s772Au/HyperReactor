//! Incremental Server-Sent Events parser following the WHATWG event stream
//! rules: `event:` lines, multi-line `data:`, comments and heartbeats, the
//! three line terminators (LF, CR, CRLF), arbitrary chunk boundaries and
//! multi-byte UTF-8 split across chunks.
//!
//! The parser is pure. It never touches the network and can be fed from any
//! byte source, one chunk at a time, including a single byte per call.
//!
//! Framing rules that matter to callers:
//!
//! * A frame is dispatched on the empty line that ends it. A frame still
//!   pending when the source ends is discarded, as the specification
//!   requires; [`has_pending`](SseParser::has_pending) reports it.
//! * An event name is the last `event:` value before the dispatch, or
//!   `message` when none was given.
//! * `data:` values are joined with a single LF.
//! * A line that is not valid UTF-8, an over-long line and an over-large
//!   data buffer are errors: the stream cannot be trusted after them.

use std::collections::VecDeque;
use std::fmt;

/// One dispatched event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    /// Event name from the `event:` field, or `message` when absent.
    pub event: String,
    /// Data payload: every `data:` value of the frame joined with LF.
    pub data: String,
    /// Last `id:` value seen before the dispatch, if any.
    pub id: Option<String>,
}

/// Framing errors. Each one is fatal for the stream that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseError {
    LineTooLong { limit: usize },
    DataTooLarge { limit: usize },
    InvalidUtf8,
}

impl fmt::Display for SseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLong { limit } => write!(f, "event line longer than {limit} bytes"),
            Self::DataTooLarge { limit } => write!(f, "event data larger than {limit} bytes"),
            Self::InvalidUtf8 => f.write_str("event line is not valid UTF-8"),
        }
    }
}

impl std::error::Error for SseError {}

/// Memory bounds for one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SseLimits {
    pub max_line_bytes: usize,
    pub max_data_bytes: usize,
}

impl Default for SseLimits {
    fn default() -> Self {
        Self {
            max_line_bytes: 1 << 20,
            max_data_bytes: 4 << 20,
        }
    }
}

/// Counters for diagnostics and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SseStats {
    pub bytes: u64,
    pub lines: u64,
    pub comments: u64,
    pub frames: u64,
}

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// Byte-at-a-time state machine. Complete lines are decoded as UTF-8; line
/// terminators are ASCII and never occur inside a multi-byte sequence, so
/// scanning bytes for them is safe for text split at any boundary.
#[derive(Debug)]
pub struct SseParser {
    limits: SseLimits,
    line: Vec<u8>,
    data: String,
    event: String,
    last_id: Option<String>,
    pending_cr: bool,
    first_line: bool,
    ready: VecDeque<SseFrame>,
    stats: SseStats,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    pub fn new() -> Self {
        Self::with_limits(SseLimits::default())
    }

    pub fn with_limits(limits: SseLimits) -> Self {
        Self {
            limits,
            line: Vec::new(),
            data: String::new(),
            event: String::new(),
            last_id: None,
            pending_cr: false,
            first_line: true,
            ready: VecDeque::new(),
            stats: SseStats::default(),
        }
    }

    /// Feeds one chunk. Frames completed by this chunk become available
    /// through [`next_frame`](Self::next_frame).
    pub fn feed(&mut self, chunk: &[u8]) -> Result<(), SseError> {
        self.stats.bytes += chunk.len() as u64;
        for &byte in chunk {
            match byte {
                b'\n' => {
                    if self.pending_cr {
                        self.pending_cr = false;
                    } else {
                        self.end_line()?;
                    }
                }
                b'\r' => {
                    self.pending_cr = false;
                    self.end_line()?;
                    // A CR may be the first half of CRLF; the next byte decides.
                    self.pending_cr = true;
                }
                _ => {
                    self.pending_cr = false;
                    self.line.push(byte);
                    if self.line.len() > self.limits.max_line_bytes {
                        return Err(SseError::LineTooLong {
                            limit: self.limits.max_line_bytes,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Pops the oldest dispatched frame.
    pub fn next_frame(&mut self) -> Option<SseFrame> {
        self.ready.pop_front()
    }

    /// True when a frame was started but not yet terminated. Such a frame is
    /// discarded when the source ends.
    pub fn has_pending(&self) -> bool {
        !self.line.is_empty() || !self.data.is_empty()
    }

    pub fn stats(&self) -> SseStats {
        self.stats
    }

    pub fn limits(&self) -> SseLimits {
        self.limits
    }

    fn end_line(&mut self) -> Result<(), SseError> {
        self.stats.lines += 1;
        let mut line = std::mem::take(&mut self.line);
        if self.first_line {
            self.first_line = false;
            if line.starts_with(BOM) {
                line.drain(..BOM.len());
            }
        }
        if line.is_empty() {
            self.dispatch();
            return Ok(());
        }
        if line[0] == b':' {
            self.stats.comments += 1;
            return Ok(());
        }
        let (field, value) = match line.iter().position(|&c| c == b':') {
            Some(colon) => (&line[..colon], &line[colon + 1..]),
            None => (&line[..], &[][..]),
        };
        let value = if value.first() == Some(&b' ') {
            &value[1..]
        } else {
            value
        };
        match field {
            b"event" => self.event = decode(value)?.to_owned(),
            b"data" => {
                self.data.push_str(decode(value)?);
                self.data.push('\n');
                if self.data.len() > self.limits.max_data_bytes {
                    return Err(SseError::DataTooLarge {
                        limit: self.limits.max_data_bytes,
                    });
                }
            }
            b"id" => {
                if !value.contains(&0) {
                    self.last_id = Some(decode(value)?.to_owned());
                }
            }
            // `retry` only matters to a client that reconnects on its own; this
            // transport never does. Unknown fields are ignored.
            _ => {}
        }
        Ok(())
    }

    fn dispatch(&mut self) {
        let event = if self.event.is_empty() {
            "message".to_owned()
        } else {
            std::mem::take(&mut self.event)
        };
        self.event.clear();
        if self.data.is_empty() {
            return;
        }
        if self.data.ends_with('\n') {
            self.data.pop();
        }
        self.stats.frames += 1;
        self.ready.push_back(SseFrame {
            event,
            data: std::mem::take(&mut self.data),
            id: self.last_id.clone(),
        });
    }
}

fn decode(value: &[u8]) -> Result<&str, SseError> {
    std::str::from_utf8(value).map_err(|_| SseError::InvalidUtf8)
}

/// Parses a complete byte string. A trailing unterminated frame is discarded.
pub fn parse_all(bytes: &[u8]) -> Result<Vec<SseFrame>, SseError> {
    let mut parser = SseParser::new();
    parser.feed(bytes)?;
    let mut frames = Vec::new();
    while let Some(frame) = parser.next_frame() {
        frames.push(frame);
    }
    Ok(frames)
}
