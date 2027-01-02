//! Drives a reader through the SSE parser and the Responses mapper while
//! honouring cancellation, connection interruption and timeouts.
//!
//! The pump is synchronous and knows nothing about HTTP. It reads until the
//! source ends, a terminal event arrives, the request is cancelled or the
//! reader fails. After a terminal event it keeps reading and discarding for
//! a bounded number of bytes, so that a transport which reuses connections
//! only when a body was read to its end can do so.

use super::{CancelToken, ResponseMapper, TransportEvent, events::MapStatus, sse::SseParser};
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PumpOptions {
    /// Maximum bytes accepted before a terminal event is observed.
    ///
    /// Bytes read during the bounded post-terminal drain are governed by
    /// [`Self::drain_limit`] instead, so keep-alive bytes do not make an
    /// otherwise completed response look oversized.
    pub max_stream_bytes: u64,
    /// Bytes discarded after the terminal event before the pump gives up on
    /// reaching the end of the body.
    pub drain_limit: u64,
    /// Size of one read.
    pub read_chunk: usize,
}

impl Default for PumpOptions {
    fn default() -> Self {
        Self {
            max_stream_bytes: 4 << 20,
            drain_limit: 64 << 10,
            read_chunk: 4096,
        }
    }
}

/// How a stream ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEnd {
    /// A terminal event was delivered.
    Completed,
    /// The stream ended without a terminal event; the reason is the `error`
    /// of the `Failed` event that was delivered.
    Failed(String),
    /// The request was cancelled. The terminal event is
    /// [`TransportEvent::Cancelled`] unless one was already delivered.
    Cancelled,
    /// The receiver went away.
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PumpReport {
    pub end: StreamEnd,
    /// The source returned end-of-file.
    pub eof: bool,
    pub bytes: u64,
    pub frames: u64,
    pub drained: u64,
    /// The source ended inside an event that was never dispatched.
    pub truncated_frame: bool,
    /// Frames per resolved event name.
    pub counts: BTreeMap<String, u64>,
}

/// Streams `reader` into `emit`.
///
/// `emit` returns `false` when the receiver is gone; the pump then stops.
pub fn pump<R: Read>(
    reader: &mut R,
    cancel: &CancelToken,
    options: &PumpOptions,
    mut emit: impl FnMut(TransportEvent) -> bool,
) -> PumpReport {
    let mut parser = SseParser::new();
    let mut mapper = ResponseMapper::new();
    let mut out = Vec::new();
    let mut buf = vec![0u8; options.read_chunk.max(1)];
    let mut terminal: Option<StreamEnd> = None;
    let mut bytes = 0u64;
    let mut drained = 0u64;
    let mut eof = false;
    let end = 'stream: loop {
        if cancel.is_cancelled() {
            if terminal.is_none() {
                emit(TransportEvent::Cancelled);
            }
            break StreamEnd::Cancelled;
        }
        let read = match reader.read(&mut buf) {
            Ok(read) => read,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                // An interrupt closes the read end. That is a cancellation,
                // not a failure, however the read reports it.
                if cancel.is_cancelled() {
                    if terminal.is_none() {
                        emit(TransportEvent::Cancelled);
                    }
                    break StreamEnd::Cancelled;
                }
                break match &terminal {
                    Some(end) => end.clone(),
                    None => {
                        let error =
                            if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                                "read timeout".to_owned()
                            } else if e.kind() == ErrorKind::Other {
                                let detail = super::sanitize(&e.to_string(), 200);
                                if detail.is_empty() {
                                    "connection interrupted (Other)".to_owned()
                                } else {
                                    format!("connection interrupted (Other: {detail})")
                                }
                            } else {
                                format!("connection interrupted ({:?})", e.kind())
                            };
                        emit(TransportEvent::Failed {
                            error: error.clone(),
                        });
                        StreamEnd::Failed(error)
                    }
                };
            }
        };
        // The cancel may have arrived while the read was blocked, and the
        // read may then return end of file or bytes already in flight.
        if cancel.is_cancelled() {
            if terminal.is_none() {
                emit(TransportEvent::Cancelled);
            }
            break StreamEnd::Cancelled;
        }
        if read == 0 {
            eof = true;
            break match &terminal {
                Some(end) => end.clone(),
                None => {
                    let detail = if parser.has_pending() {
                        "connection closed inside an event"
                    } else {
                        "connection closed before completion"
                    };
                    let error = format!("incomplete stream: {detail}");
                    emit(TransportEvent::Failed {
                        error: error.clone(),
                    });
                    StreamEnd::Failed(error)
                }
            };
        }
        bytes += read as u64;
        if let Some(end) = &terminal {
            drained += read as u64;
            if drained > options.drain_limit {
                break end.clone();
            }
            continue;
        }
        if bytes > options.max_stream_bytes {
            let error = "stream too large".to_owned();
            emit(TransportEvent::Failed {
                error: error.clone(),
            });
            break StreamEnd::Failed(error);
        }
        if let Err(e) = parser.feed(&buf[..read]) {
            let error = format!("invalid event: {e}");
            emit(TransportEvent::Failed {
                error: error.clone(),
            });
            break StreamEnd::Failed(error);
        }
        'frames: while let Some(frame) = parser.next_frame() {
            out.clear();
            let status = mapper.map(&frame, &mut out);
            let terminal_end = (status == MapStatus::Terminal).then(|| match out.last() {
                Some(TransportEvent::Failed { error }) => StreamEnd::Failed(error.clone()),
                _ => StreamEnd::Completed,
            });
            for event in out.drain(..) {
                if !emit(event) {
                    break 'stream StreamEnd::Closed;
                }
            }
            match status {
                MapStatus::Event => {}
                MapStatus::Terminal => {
                    terminal = terminal_end;
                    // Whatever else this chunk holds belongs to no stream.
                    break 'frames;
                }
                MapStatus::Done if terminal.is_some() => {}
                MapStatus::Done => {
                    let error = "incomplete stream: [DONE] before a completion event".to_owned();
                    emit(TransportEvent::Failed {
                        error: error.clone(),
                    });
                    break 'stream StreamEnd::Failed(error);
                }
                MapStatus::Invalid(reason) => {
                    let error = format!("invalid event: {reason}");
                    emit(TransportEvent::Failed {
                        error: error.clone(),
                    });
                    break 'stream StreamEnd::Failed(error);
                }
            }
        }
    };
    PumpReport {
        end,
        eof,
        bytes,
        frames: parser.stats().frames,
        drained,
        truncated_frame: eof && parser.has_pending(),
        counts: mapper.counts().clone(),
    }
}
