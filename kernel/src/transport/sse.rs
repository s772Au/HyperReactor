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
        let mut pos = 0;
        if self.pending_cr && pos < chunk.len() {
            self.pending_cr = false;
            if chunk[pos] == b'\n' {
                pos += 1;
            }
        }
        while pos < chunk.len() {
            let rest = &chunk[pos..];
            match rest.iter().position(|&b| b == b'\n' || b == b'\r') {
                Some(idx) => {
                    let delim = rest[idx];
                    let span = &rest[..idx];
                    self.complete_span(span)?;
                    pos += idx + 1;
                    if delim == b'\r' {
                        if pos < chunk.len() {
                            if chunk[pos] == b'\n' {
                                pos += 1;
                            }
                        } else {
                            // A CR at chunk end may pair with a leading LF next chunk.
                            self.pending_cr = true;
                        }
                    }
                }
                None => {
                    let total = self.line.len().saturating_add(rest.len());
                    if total > self.limits.max_line_bytes {
                        return Err(SseError::LineTooLong {
                            limit: self.limits.max_line_bytes,
                        });
                    }
                    self.line.extend_from_slice(rest);
                    break;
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
        !self.line.is_empty() || !self.data.is_empty() || !self.event.is_empty()
    }

    pub fn stats(&self) -> SseStats {
        self.stats
    }

    pub fn limits(&self) -> SseLimits {
        self.limits
    }

    fn complete_span(&mut self, span: &[u8]) -> Result<(), SseError> {
        if self.line.is_empty() {
            if span.len() > self.limits.max_line_bytes {
                return Err(SseError::LineTooLong {
                    limit: self.limits.max_line_bytes,
                });
            }
            return self.process_line(span);
        }
        let total = self.line.len().saturating_add(span.len());
        if total > self.limits.max_line_bytes {
            return Err(SseError::LineTooLong {
                limit: self.limits.max_line_bytes,
            });
        }
        self.line.extend_from_slice(span);
        // Move `line` out temporarily so `process_line` can mutate `&mut self`
        // while retaining the scratch capacity across subsequent split lines.
        let mut line = std::mem::take(&mut self.line);
        let result = self.process_line(&line);
        line.clear();
        self.line = line;
        result
    }

    fn process_line(&mut self, mut line: &[u8]) -> Result<(), SseError> {
        self.stats.lines += 1;
        if self.first_line {
            self.first_line = false;
            if let Some(stripped) = line.strip_prefix(BOM) {
                line = stripped;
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
            None => (line, &[][..]),
        };
        let value = value.strip_prefix(b" ").unwrap_or(value);
        match field {
            b"event" => {
                let text = decode(value)?;
                self.event.clear();
                self.event.push_str(text);
            }
            b"data" => {
                let text = decode(value)?;
                let Some(needed) = text.len().checked_add(1) else {
                    return Err(SseError::DataTooLarge {
                        limit: self.limits.max_data_bytes,
                    });
                };
                if self
                    .data
                    .len()
                    .checked_add(needed)
                    .is_none_or(|total| total > self.limits.max_data_bytes)
                {
                    return Err(SseError::DataTooLarge {
                        limit: self.limits.max_data_bytes,
                    });
                }
                self.data.push_str(text);
                self.data.push('\n');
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_crlf_and_bom_match_byte_by_byte_framing() {
        let payload = concat!(
            "\u{feff}: keepalive\r\n",
            "id: 7\r",
            "event: delta\r\n",
            "data: hello\r\n",
            "data: world\r\n",
            "\r\n",
            "data: 含中文\n\n"
        )
        .as_bytes();

        for chunk_size in [1, 2, 3, 5, 13, payload.len()] {
            let mut parser = SseParser::new();
            for chunk in payload.chunks(chunk_size) {
                parser.feed(chunk).unwrap();
            }
            let mut frames = Vec::new();
            while let Some(frame) = parser.next_frame() {
                frames.push(frame);
            }
            assert_eq!(
                frames,
                vec![
                    SseFrame {
                        event: "delta".to_owned(),
                        data: "hello\nworld".to_owned(),
                        id: Some("7".to_owned()),
                    },
                    SseFrame {
                        event: "message".to_owned(),
                        data: "含中文".to_owned(),
                        id: Some("7".to_owned()),
                    },
                ],
                "chunk_size={chunk_size}"
            );
            assert_eq!(parser.stats().comments, 1);
            assert_eq!(parser.stats().frames, 2);
            assert!(!parser.has_pending());
        }
    }

    #[test]
    fn line_too_long_fails_without_buffering_past_limit() {
        let mut parser = SseParser::with_limits(SseLimits {
            max_line_bytes: 8,
            max_data_bytes: 64,
        });
        parser.feed(b"data:").unwrap();
        assert!(matches!(
            parser.feed(b"0123456789\n"),
            Err(SseError::LineTooLong { limit: 8 })
        ));
    }

    #[test]
    fn data_limit_fails_before_appending_the_oversized_line() {
        let mut parser = SseParser::with_limits(SseLimits {
            max_line_bytes: 64,
            max_data_bytes: 3,
        });
        assert!(matches!(
            parser.feed(b"data:123\n"),
            Err(SseError::DataTooLarge { limit: 3 })
        ));
        assert!(!parser.has_pending());
    }

    #[test]
    fn event_only_frame_is_pending_until_the_empty_line_dispatches_it() {
        let mut parser = SseParser::new();
        parser.feed(b"event: delta\n").unwrap();
        assert!(parser.has_pending());
        assert!(parser.next_frame().is_none());

        parser.feed(b"\n").unwrap();
        assert!(!parser.has_pending());
        assert!(
            parser.next_frame().is_none(),
            "an event-only frame has no data payload"
        );
    }
}
