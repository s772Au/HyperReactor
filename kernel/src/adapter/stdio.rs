//! Stdio adapter: the device runs as a child process speaking NDJSON on its
//! standard input and output.
//!
//! Three threads sit behind one mutex: a reader (stdout), a writer (stdin)
//! and a reaper. `send`, `poll`, `cancel` and `estop` only touch in-memory
//! queues, so they never block on the device. `estop` and `cancel` travel on
//! an urgent queue that the writer drains before any ordinary request, and
//! unsolicited `event` and `estop` messages are delivered before responses
//! collected in the same batch.
//!
//! When the stream ends, every request still in flight is settled exactly
//! once: `rejected` if it never reached the device, `uncertain` if it did.
//! Nothing is replayed.

use super::clock::ClockSync;
use super::protocol::{
    self, ActReply, ActStatus, Caps, Decoded, DeviceMessage, DeviceRequest, Failure, Log, LogLevel,
    LogOrigin, Response, ResponseBody, Ticket,
};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fmt;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

/// stderr lines kept for a failed start.
const STDERR_TAIL: usize = 5;
/// Longest stderr line forwarded; the rest of the line is dropped.
const MAX_STDERR_LINE_BYTES: usize = 16 * 1024;

/// Tuning of one adapter process.
#[derive(Debug, Clone)]
pub struct StdioOptions {
    /// How long `spawn` waits for the `hello` reply.
    pub hello_timeout: Duration,
    /// How long the reaper lets a closing device exit before killing it.
    pub shutdown_timeout: Duration,
    /// Requests beyond this many in flight are refused with `overloaded`.
    pub max_pending: usize,
    /// Longest accepted line; a longer one is dropped with a log message.
    pub max_line_bytes: usize,
}

impl Default for StdioOptions {
    fn default() -> Self {
        Self {
            hello_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_secs(5),
            max_pending: 1024,
            max_line_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Why an adapter could not be started.
#[derive(Debug)]
pub enum SpawnError {
    Io(std::io::Error),
    /// The device closed before `hello` completed.
    Closed(String),
    /// No `hello` reply arrived in time.
    HelloTimeout(Duration),
    Protocol(String),
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpawnError::Io(error) => write!(f, "cannot start the device: {error}"),
            SpawnError::Closed(reason) => write!(f, "the device closed during hello: {reason}"),
            SpawnError::HelloTimeout(limit) => {
                write!(f, "the device did not answer hello within {limit:?}")
            }
            SpawnError::Protocol(message) => write!(f, "device protocol error: {message}"),
        }
    }
}

impl std::error::Error for SpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SpawnError::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// How far a request has travelled. Anything past `Queued` may have been
/// seen by the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Queued,
    Writing,
    Sent,
}

#[derive(Debug)]
struct Pending {
    ticket: Ticket,
    sent_us: u64,
    is_act: bool,
    stage: Stage,
}

#[derive(Debug)]
struct Outgoing {
    /// `None` for messages that expect no reply.
    id: Option<u64>,
    line: String,
}

#[derive(Debug)]
struct HelloReply {
    caps: Caps,
    clock_ns: u64,
    local_after_ns: u64,
}

#[derive(Debug)]
struct State {
    next_id: u64,
    urgent: VecDeque<Outgoing>,
    normal: VecDeque<Outgoing>,
    pending: HashMap<u64, Pending>,
    /// Unsolicited `event` and `estop` messages.
    priority: VecDeque<DeviceMessage>,
    /// Responses, logs and the final `Closed` marker.
    inbox: VecDeque<DeviceMessage>,
    hello_id: Option<u64>,
    hello: Option<HelloReply>,
    want_bye: bool,
    bye_id: Option<u64>,
    closed: Option<String>,
    reaped: bool,
    /// The last few stderr lines, for a start that fails.
    stderr_tail: VecDeque<String>,
    /// stderr lines that were cut at `MAX_STDERR_LINE_BYTES`.
    stderr_truncated: u64,
}

impl State {
    fn new() -> Self {
        Self {
            next_id: 1,
            urgent: VecDeque::new(),
            normal: VecDeque::new(),
            pending: HashMap::new(),
            priority: VecDeque::new(),
            inbox: VecDeque::new(),
            hello_id: None,
            hello: None,
            want_bye: false,
            bye_id: None,
            closed: None,
            reaped: false,
            stderr_tail: VecDeque::new(),
            stderr_truncated: 0,
        }
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    clock: OnceLock<ClockSync>,
    options: StdioOptions,
    #[cfg(windows)]
    tree: windows::DeviceTree,
    #[cfg(unix)]
    tree: unix::DeviceTree,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn clock(&self) -> ClockSync {
        self.clock.get().copied().unwrap_or(ClockSync::IDENTITY)
    }

    fn log(&self, state: &mut State, level: LogLevel, message: String) {
        state.inbox.push_back(DeviceMessage::Log(Log {
            origin: LogOrigin::Transport,
            level,
            message,
        }));
    }

    /// Ends the session. Idempotent: the first reason wins, every pending
    /// request is settled once in ticket order, and `Closed` follows.
    fn close(&self, reason: &str, bye: bool) {
        let mut state = self.lock();
        if state.closed.is_some() {
            return;
        }
        state.want_bye = bye;
        let mut pending: Vec<Pending> =
            state.pending.drain().map(|(_, pending)| pending).collect();
        pending.sort_unstable_by_key(|pending| pending.ticket.get());
        for pending in pending {
            state
                .inbox
                .push_back(DeviceMessage::Response(Response {
                    ticket: pending.ticket,
                    sent_us: pending.sent_us,
                    body: settle(pending.is_act, pending.stage, "device_closed", reason),
                }));
        }
        state.urgent.clear();
        state.normal.clear();
        state.closed = Some(reason.to_owned());
        state.inbox.push_back(DeviceMessage::Closed {
            reason: reason.to_owned(),
        });
        drop(state);
        #[cfg(windows)]
        self.tree.notify_close();
        self.changed.notify_all();
    }
}

/// The receipt for a request that will never get a device reply.
fn settle(is_act: bool, stage: Stage, code: &str, reason: &str) -> ResponseBody {
    let sent = stage != Stage::Queued;
    if is_act {
        ResponseBody::Act(ActReply {
            status: if sent {
                ActStatus::Uncertain
            } else {
                ActStatus::Rejected
            },
            detail: if sent {
                format!("{reason}; the request was sent, its outcome is unknown and it is not replayed")
            } else {
                format!("{reason}; the request was never sent")
            },
            code: Some(code.to_owned()),
            started_us: 0,
            finished_us: 0,
        })
    } else {
        ResponseBody::Failed(Failure {
            code: code.to_owned(),
            message: if sent {
                format!("{reason}; the request was sent and no reply came")
            } else {
                format!("{reason}; the request was never sent")
            },
        })
    }
}

fn local_ns(epoch: Instant) -> u64 {
    epoch.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

/// A deadline for a caller-supplied timeout. `Instant` addition panics on
/// overflow, so an implausibly large limit falls back to one hour, matching
/// the cancel token's acknowledgement wait.
fn deadline_after(limit: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(limit)
        .unwrap_or_else(|| now + Duration::from_secs(3600))
}

enum Line {
    Ready,
    TooLong,
    Eof,
}

/// Reads one line into `buffer`, dropping it when it exceeds `limit` bytes. A
/// final line without a newline is kept as it is.
fn read_line(reader: &mut impl BufRead, limit: usize, buffer: &mut Vec<u8>) -> std::io::Result<Line> {
    buffer.clear();
    let mut overflow = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            return Ok(if overflow {
                Line::TooLong
            } else if buffer.is_empty() {
                Line::Eof
            } else {
                Line::Ready
            });
        }
        let (chunk, done) = match available.iter().position(|&byte| byte == b'\n') {
            Some(end) => (&available[..=end], true),
            None => (available, false),
        };
        if !overflow {
            // The newline terminates the line; it is not part of its length.
            let content = if done { &chunk[..chunk.len() - 1] } else { chunk };
            if buffer.len() + content.len() > limit {
                overflow = true;
                buffer.clear();
            } else {
                buffer.extend_from_slice(chunk);
            }
        }
        let consumed = chunk.len();
        reader.consume(consumed);
        if done {
            return Ok(if overflow {
                Line::TooLong
            } else {
                Line::Ready
            });
        }
    }
}

fn dispatch(shared: &Shared, text: &str, epoch: Instant) {
    let decoded = protocol::decode(text, shared.clock());
    let mut state = shared.lock();
    if state.closed.is_some() {
        return;
    }
    match decoded {
        Decoded::Hello { id, caps, clock_ns } => {
            if state.hello_id == Some(id) && state.hello.is_none() {
                state.hello = Some(HelloReply {
                    caps,
                    clock_ns,
                    local_after_ns: local_ns(epoch),
                });
                shared.changed.notify_all();
            } else {
                shared.log(
                    &mut state,
                    LogLevel::Warn,
                    format!("unexpected hello reply {id}"),
                );
            }
        }
        Decoded::Response { id, body } => {
            if state.bye_id == Some(id) {
                return;
            }
            match state.pending.remove(&id) {
                Some(pending) => state.inbox.push_back(DeviceMessage::Response(Response {
                    ticket: pending.ticket,
                    sent_us: pending.sent_us,
                    body,
                })),
                None => shared.log(
                    &mut state,
                    LogLevel::Warn,
                    format!("response for unknown or already settled request {id}"),
                ),
            }
        }
        // The host learns about cancelled requests through their own receipts.
        Decoded::Cancel { .. } | Decoded::Bye => {}
        Decoded::Event(event) => state.priority.push_back(DeviceMessage::Event(event)),
        Decoded::Estop { reason } => state.priority.push_back(DeviceMessage::Estop { reason }),
        Decoded::Log { level, message } => state.inbox.push_back(DeviceMessage::Log(Log {
            origin: LogOrigin::Adapter,
            level,
            message,
        })),
        Decoded::Unknown { kind, id } => {
            let pending = match id {
                Some(id) => state.pending.remove(&id),
                None => None,
            };
            shared.log(
                &mut state,
                LogLevel::Warn,
                format!("unknown message type `{kind}`"),
            );
            if let Some(pending) = pending {
                // Fail closed: a receipt that cannot be read never looks like
                // "not applied".
                let body = if pending.is_act {
                    ResponseBody::Act(ActReply {
                        status: ActStatus::Uncertain,
                        detail: format!("the device answered with unknown type `{kind}`"),
                        code: Some("protocol".to_owned()),
                        started_us: 0,
                        finished_us: 0,
                    })
                } else {
                    ResponseBody::Failed(Failure {
                        code: "protocol".to_owned(),
                        message: format!("the device answered with unknown type `{kind}`"),
                    })
                };
                state.inbox.push_back(DeviceMessage::Response(Response {
                    ticket: pending.ticket,
                    sent_us: pending.sent_us,
                    body,
                }));
            }
        }
        Decoded::Malformed { message } => shared.log(&mut state, LogLevel::Warn, message),
    }
}

fn reader_loop(shared: &Shared, stdout: ChildStdout, epoch: Instant, child: &Mutex<Child>) {
    let mut reader = BufReader::new(stdout);
    let mut buffer = Vec::new();
    let mut end = "the device closed its output".to_owned();
    loop {
        match read_line(&mut reader, shared.options.max_line_bytes, &mut buffer) {
            Ok(Line::Ready) => match std::str::from_utf8(&buffer) {
                Ok(text) => dispatch(shared, text, epoch),
                Err(_) => dispatch(shared, &String::from_utf8_lossy(&buffer), epoch),
            },
            Ok(Line::TooLong) => {
                let mut state = shared.lock();
                shared.log(
                    &mut state,
                    LogLevel::Warn,
                    format!(
                        "dropped a line longer than {} bytes",
                        shared.options.max_line_bytes
                    ),
                );
            }
            Ok(Line::Eof) => break,
            Err(error) => {
                end = format!("reading the device failed: {error}");
                break;
            }
        }
    }
    // The output can close a moment before the process is gone.
    let deadline = Instant::now() + Duration::from_millis(200);
    #[cfg(not(unix))]
    loop {
        let status = child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_wait();
        if let Ok(Some(status)) = status {
            end = match status.code() {
                Some(code) => format!("the device exited with code {code}"),
                None => "the device exited".to_owned(),
            };
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    #[cfg(unix)]
    {
        // The device is reaped only after its process group was killed, so
        // never reap it from here. Take the reason the cleanup published
        // instead, giving it a moment to run.
        let _ = child;
        let mut state = shared.lock();
        loop {
            if let Some(reason) = shared.tree.ended() {
                end = reason;
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
    }
    shared.close(&end, false);
}

fn writer_loop(shared: &Shared, mut stdin: ChildStdin) {
    // Reuse one framing buffer for the writer's lifetime. Requests are already
    // encoded as owned strings, so only the newline framing needs to be added
    // for each write.
    let mut line = Vec::new();
    loop {
        let outgoing = {
            let mut state = shared.lock();
            loop {
                if let Some(outgoing) = state.urgent.pop_front() {
                    break Some(outgoing);
                }
                if let Some(outgoing) = state.normal.pop_front() {
                    if let Some(id) = outgoing.id
                        && let Some(pending) = state.pending.get_mut(&id)
                    {
                        // Conservative: from here on the device may have seen it.
                        pending.stage = Stage::Writing;
                    }
                    break Some(outgoing);
                }
                if state.closed.is_some() {
                    break None;
                }
                state = shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        let Some(outgoing) = outgoing else {
            let bye = {
                let mut state = shared.lock();
                if state.want_bye && state.bye_id.is_none() {
                    let id = state.take_id();
                    state.bye_id = Some(id);
                    Some(id)
                } else {
                    None
                }
            };
            if let Some(id) = bye {
                let encoded = protocol::encode_bye(id);
                line.clear();
                line.extend_from_slice(encoded.as_bytes());
                line.push(b'\n');
                let _ = stdin.write_all(&line);
            }
            break;
        };
        line.clear();
        line.extend_from_slice(outgoing.line.as_bytes());
        line.push(b'\n');
        match stdin.write_all(&line) {
            Ok(()) => {
                if let Some(id) = outgoing.id {
                    let mut state = shared.lock();
                    if let Some(pending) = state.pending.get_mut(&id) {
                        pending.stage = Stage::Sent;
                    }
                }
            }
            Err(error) => {
                // A line that was not written completely is never executed by
                // a line-oriented device.
                if let Some(id) = outgoing.id {
                    let mut state = shared.lock();
                    if let Some(pending) = state.pending.get_mut(&id) {
                        pending.stage = Stage::Queued;
                    }
                }
                shared.close(&format!("writing to the device failed: {error}"), false);
                break;
            }
        }
    }
}

/// Reads one line into `buffer`. At most `limit` bytes are kept and the rest
/// of the line is dropped; returns `Some(truncated)` for each line, or `None`
/// at the end of the stream.
fn read_stderr_line(
    reader: &mut impl BufRead,
    limit: usize,
    buffer: &mut Vec<u8>,
) -> std::io::Result<Option<bool>> {
    buffer.clear();
    let mut truncated = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            return Ok(if buffer.is_empty() && !truncated {
                None
            } else {
                Some(truncated)
            });
        }
        let (chunk, done) = match available.iter().position(|&byte| byte == b'\n') {
            Some(end) => (&available[..=end], true),
            None => (available, false),
        };
        if buffer.len() < limit {
            let kept = (limit - buffer.len()).min(chunk.len());
            buffer.extend_from_slice(&chunk[..kept]);
            truncated |= kept < chunk.len();
        } else {
            truncated = true;
        }
        let consumed = chunk.len();
        reader.consume(consumed);
        if done {
            return Ok(Some(truncated));
        }
    }
}

/// Forwards the device's diagnostics as host log events. It reads bytes and
/// converts them leniently, so a device that writes some other encoding never
/// silences this thread; only the end of the stream or a real read error
/// stops it. A device that writes synchronously is never left blocked on a
/// pipe nobody reads.
fn stderr_loop(shared: &Shared, stderr: std::process::ChildStderr) {
    let mut reader = BufReader::new(stderr);
    let mut bytes = Vec::new();
    while let Ok(Some(truncated)) = read_stderr_line(&mut reader, MAX_STDERR_LINE_BYTES, &mut bytes)
    {
        let trimmed = String::from_utf8_lossy(&bytes);
        let message = trimmed.trim_end();
        let mut state = shared.lock();
        if truncated {
            state.stderr_truncated += 1;
        }
        if message.is_empty() {
            continue;
        }
        let message = message.to_owned();
        if state.stderr_tail.len() == STDERR_TAIL {
            state.stderr_tail.pop_front();
        }
        if state.closed.is_none() {
            let suffix = if truncated {
                format!(" … [truncated to {MAX_STDERR_LINE_BYTES} bytes]")
            } else {
                String::new()
            };
            state.inbox.push_back(DeviceMessage::Log(Log {
                origin: LogOrigin::Adapter,
                level: LogLevel::Warn,
                message: format!("[stderr] {message}{suffix}"),
            }));
        }
        state.stderr_tail.push_back(message);
    }
}

/// Waits for the session to close, then lets the device exit on its own and
/// kills it if it overstays `shutdown_timeout`.
fn reaper_loop(shared: &Shared, child: &Mutex<Child>) {
    // A helper may keep stdout open after the device exits. Observe the
    // process separately and let the reader drain any final replies to EOF.
    #[cfg(windows)]
    if shared.tree.wait_for_exit_or_close().is_err() {
        shared.close("waiting for the device to exit failed", false);
    }
    #[cfg(unix)]
    {
        // The watcher reports the device exit without reaping it; closing
        // the session is the other way out. Both paths notify `changed`
        // while holding its mutex, so no wake-up can fall between the check
        // and the wait.
        let mut state = shared.lock();
        while state.closed.is_none() && shared.tree.ended().is_none() {
            state = shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
    #[cfg(all(not(windows), not(unix)))]
    {
        let mut state = shared.lock();
        while state.closed.is_none() {
            state = shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
    let deadline = deadline_after(shared.options.shutdown_timeout);
    #[cfg(not(unix))]
    loop {
        {
            let mut child = child.lock().unwrap_or_else(PoisonError::into_inner);
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => {}
            }
        }
        if Instant::now() >= deadline {
            let mut child = child.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    #[cfg(unix)]
    {
        // A device that exits on its own is cleaned up by the watcher. When
        // the session closes first, give the device `shutdown_timeout` to
        // exit; then kill what is left of its process group and reap it.
        let mut state = shared.lock();
        while shared.tree.ended().is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, _) = shared
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
        drop(state);
        shared.tree.finish(child);
    }
    #[cfg(windows)]
    shared.tree.finish_helpers();
    shared.lock().reaped = true;
    shared.changed.notify_all();
}

fn spawn_thread(
    name: &str,
    body: impl FnOnce() + Send + 'static,
) -> Result<thread::JoinHandle<()>, SpawnError> {
    thread::Builder::new()
        .name(name.to_owned())
        .spawn(body)
        .map_err(SpawnError::Io)
}

/// A device driven over the standard streams of a child process.
pub struct StdioAdapter {
    shared: Arc<Shared>,
    caps: Caps,
    clock: ClockSync,
}

impl StdioAdapter {
    /// Starts `program` with `args`, completes the `hello` exchange and
    /// returns the adapter. `now_us` is the host reading at the moment the
    /// device starts; it anchors the conversion of the device's timestamps.
    pub fn spawn<P: AsRef<OsStr>, A: AsRef<OsStr>>(
        program: P,
        args: &[A],
        now_us: u64,
    ) -> Result<Self, SpawnError> {
        Self::spawn_with(program, args, StdioOptions::default(), now_us)
    }

    pub fn spawn_with<P: AsRef<OsStr>, A: AsRef<OsStr>>(
        program: P,
        args: &[A],
        options: StdioOptions,
        now_us: u64,
    ) -> Result<Self, SpawnError> {
        Self::spawn_command(Command::new(program).args(args), options, now_us)
    }

    /// Start a trusted adapter with the caller's working directory and
    /// environment. The transport owns its pipes, startup and shutdown.
    pub fn spawn_command(
        command: &mut Command,
        options: StdioOptions,
        now_us: u64,
    ) -> Result<Self, SpawnError> {
        let epoch = Instant::now();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        let (mut child, tree) = windows::DeviceTree::spawn(command).map_err(SpawnError::Io)?;
        #[cfg(unix)]
        let (mut child, tree) = unix::DeviceTree::spawn(command).map_err(SpawnError::Io)?;
        #[cfg(not(any(windows, unix)))]
        let mut child = command.spawn().map_err(SpawnError::Io)?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SpawnError::Protocol(
                "the child process has no standard pipes".to_owned(),
            ));
        };
        let child = Arc::new(Mutex::new(child));
        let shared = Arc::new(Shared {
            state: Mutex::new(State::new()),
            changed: Condvar::new(),
            clock: OnceLock::new(),
            options,
            #[cfg(windows)]
            tree,
            #[cfg(unix)]
            tree,
        });
        let mut threads: Vec<thread::JoinHandle<()>> = Vec::new();
        let started = (|| {
            #[cfg(unix)]
            threads.push(spawn_thread("adapter-watch", {
                let shared = Arc::clone(&shared);
                let child = Arc::clone(&child);
                move || {
                    shared.tree.watch(&child);
                    // Publish after the watcher set `ended`; taking the
                    // state mutex closes the check-then-wait race with the
                    // reaper and reader.
                    let _state = shared.lock();
                    shared.changed.notify_all();
                }
            })?);
            threads.push(spawn_thread("adapter-writer", {
                let shared = Arc::clone(&shared);
                move || writer_loop(&shared, stdin)
            })?);
            threads.push(spawn_thread("adapter-reader", {
                let shared = Arc::clone(&shared);
                let child = Arc::clone(&child);
                move || reader_loop(&shared, stdout, epoch, &child)
            })?);
            threads.push(spawn_thread("adapter-stderr", {
                let shared = Arc::clone(&shared);
                move || stderr_loop(&shared, stderr)
            })?);
            threads.push(spawn_thread("adapter-reaper", {
                let shared = Arc::clone(&shared);
                let child = Arc::clone(&child);
                move || reaper_loop(&shared, &child)
            })?);
            Ok::<(), SpawnError>(())
        })();
        // No thread may outlive a failed start, and neither may the device.
        if let Err(error) = started {
            teardown(&shared, &child, threads);
            return Err(error);
        }
        match handshake(&shared, epoch, now_us) {
            Ok((caps, clock)) => Ok(Self {
                shared,
                caps,
                clock,
            }),
            Err(error) => {
                teardown(&shared, &child, threads);
                Err(match error {
                    SpawnError::Closed(reason) => closed_error(&shared, &reason),
                    other => other,
                })
            }
        }
    }

    /// Closes the session gracefully: `bye`, then end of input, then wait
    /// until the device process is gone. Returns when nothing is left running.
    pub fn shutdown(&self) {
        self.shared.close("the adapter was shut down", true);
        let limit = self
            .shared
            .options
            .shutdown_timeout
            .saturating_add(Duration::from_secs(5));
        let deadline = deadline_after(limit);
        let mut state = self.shared.lock();
        while !state.reaped {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    pub fn is_closed(&self) -> bool {
        self.shared.lock().closed.is_some()
    }

    /// Requests that are neither answered nor settled yet.
    pub fn pending(&self) -> usize {
        self.shared.lock().pending.len()
    }

    pub fn clock(&self) -> ClockSync {
        self.clock
    }

    /// stderr lines that were cut at the forwarding limit.
    pub fn stderr_truncated(&self) -> u64 {
        self.shared.lock().stderr_truncated
    }
}

/// Ends a failed start: closes the session, kills the device and waits for
/// every thread the start created.
fn teardown(shared: &Shared, child: &Mutex<Child>, threads: Vec<thread::JoinHandle<()>>) {
    shared.close("the adapter did not start", false);
    #[cfg(unix)]
    shared.tree.finish(child);
    #[cfg(not(unix))]
    {
        let mut child = child.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = child.kill();
        let _ = child.wait();
    }
    // A helper can hold a pipe open even after the device itself exited.
    #[cfg(windows)]
    shared.tree.finish_helpers();
    for thread in threads {
        let _ = thread.join();
    }
}

/// What the device said before it went away: its own estop reason and its
/// last diagnostics.
fn closed_error(shared: &Shared, reason: &str) -> SpawnError {
    use fmt::Write as _;
    let state = shared.lock();
    let estop = state
        .priority
        .iter()
        .find_map(|message| match message {
            DeviceMessage::Estop { reason } => Some(reason.as_str()),
            _ => None,
        })
        .filter(|reason| !reason.is_empty());
    let mut detail = reason.to_owned();
    if let Some(estop) = estop {
        let _ = write!(detail, "; the device reported an estop: {estop}");
    }
    let mut tail = state.stderr_tail.iter();
    if let Some(first) = tail.next() {
        let _ = write!(detail, "; stderr: {first}");
        for line in tail {
            detail.push_str(" | ");
            detail.push_str(line);
        }
    }
    SpawnError::Closed(detail)
}

/// How long the second `hello` waits before the first exchange's offset is
/// kept instead.
const SECOND_HELLO_TIMEOUT: Duration = Duration::from_secs(2);

/// One `hello` exchange: the local reading sent with it, and the reply.
fn exchange(
    shared: &Shared,
    epoch: Instant,
    deadline: Instant,
) -> Result<(u64, HelloReply), SpawnError> {
    let before = local_ns(epoch);
    {
        let mut state = shared.lock();
        let id = state.take_id();
        state.hello_id = Some(id);
        state.hello = None;
        state.normal.push_back(Outgoing {
            id: None,
            line: protocol::encode_hello(id, before),
        });
    }
    shared.changed.notify_all();
    let mut state = shared.lock();
    loop {
        if let Some(reply) = state.hello.take() {
            return Ok((before, reply));
        }
        if let Some(reason) = state.closed.clone() {
            return Err(SpawnError::Closed(reason));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(SpawnError::HelloTimeout(shared.options.hello_timeout));
        }
        state = shared
            .changed
            .wait_timeout(state, deadline - now)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

fn handshake(
    shared: &Shared,
    epoch: Instant,
    now_us: u64,
) -> Result<(Caps, ClockSync), SpawnError> {
    // The first exchange learns the capabilities. Its round trip is dominated
    // by the adapter's start-up, so it bounds the clock error only loosely.
    let (first_before, first) = exchange(
        shared,
        epoch,
        deadline_after(shared.options.hello_timeout),
    )?;
    // The adapter is running now. A second exchange measures the offset with
    // a round trip that is just the wire and two wake-ups, and that round trip
    // is what bounds the error of every mapped reading. A device that does
    // not answer a repeated `hello`, or that went away right after the first
    // one, keeps the first exchange's offset and its looser bound.
    let clock = match exchange(shared, epoch, deadline_after(SECOND_HELLO_TIMEOUT)) {
        Ok((before, reply)) => {
            ClockSync::from_reply(before, reply.local_after_ns, reply.clock_ns, now_us)
        }
        Err(_) => ClockSync::from_reply(
            first_before,
            first.local_after_ns,
            first.clock_ns,
            now_us,
        ),
    };
    let _ = shared.clock.set(clock);
    Ok((first.caps, clock))
}

impl super::Device for StdioAdapter {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        let is_act = request.is_act();
        let mut state = self.shared.lock();
        let id = state.take_id();
        let ticket = Ticket::new(id);
        let refusal = if state.closed.is_some() {
            Some(("device_closed", "the device is closed"))
        } else if state.pending.len() >= self.shared.options.max_pending {
            Some(("overloaded", "too many requests are in flight"))
        } else {
            None
        };
        if let Some((code, reason)) = refusal {
            state.inbox.push_back(DeviceMessage::Response(Response {
                ticket,
                sent_us: now_us,
                body: settle(is_act, Stage::Queued, code, reason),
            }));
            return ticket;
        }
        state.pending.insert(
            id,
            Pending {
                ticket,
                sent_us: now_us,
                is_act,
                stage: Stage::Queued,
            },
        );
        state.normal.push_back(Outgoing {
            id: Some(id),
            line: protocol::encode_request(id, &request),
        });
        drop(state);
        self.shared.changed.notify_all();
        ticket
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        let mut state = self.shared.lock();
        let mut messages = Vec::with_capacity(state.priority.len() + state.inbox.len());
        messages.extend(state.priority.drain(..));
        messages.extend(state.inbox.drain(..));
        messages
    }

    fn cancel(&self, tickets: &[Ticket]) {
        let mut state = self.shared.lock();
        if state.closed.is_some() {
            return;
        }
        let mut forwarded = Vec::new();
        for ticket in tickets {
            let id = ticket.get();
            match state.pending.get(&id).map(|p| (p.stage, p.is_act)) {
                // Not written yet: it can be withdrawn here, so it can never
                // arrive after the cancel and run anyway.
                Some((Stage::Queued, _)) => {
                    let pending = state.pending.remove(&id).expect("checked above");
                    state.normal.retain(|outgoing| outgoing.id != Some(id));
                    state.inbox.push_back(DeviceMessage::Response(Response {
                        ticket: pending.ticket,
                        sent_us: pending.sent_us,
                        body: settle(
                            pending.is_act,
                            Stage::Queued,
                            "cancelled",
                            "cancelled",
                        ),
                    }));
                }
                // Already on the wire: only the device knows whether it started.
                Some((_, true)) => forwarded.push(id),
                Some((_, false)) | None => {}
            }
        }
        forwarded.sort_unstable();
        forwarded.dedup();
        if !forwarded.is_empty() {
            let id = state.take_id();
            state.urgent.push_back(Outgoing {
                id: None,
                line: protocol::encode_cancel(id, &forwarded),
            });
        }
        drop(state);
        self.shared.changed.notify_all();
    }

    fn estop(&self, reason: &str) {
        let mut state = self.shared.lock();
        if state.closed.is_some() {
            return;
        }
        state.urgent.push_back(Outgoing {
            id: None,
            line: protocol::encode_estop(reason),
        });
        drop(state);
        self.shared.changed.notify_all();
    }

    fn caps(&self) -> Caps {
        self.caps.clone()
    }
}

impl Drop for StdioAdapter {
    fn drop(&mut self) {
        // Non-blocking: the reaper waits for the device and kills it if needed.
        self.shared.close("the adapter was dropped", true);
    }
}

impl fmt::Debug for StdioAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdioAdapter")
            .field("device", &self.caps.device)
            .field("closed", &self.is_closed())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node() -> String {
        std::env::var("HR_ADAPTER_TEST_NODE").unwrap_or_else(|_| "node".to_owned())
    }

    /// A start that fails must leave neither the device nor a thread behind,
    /// even when no reaper was created.
    #[test]
    fn teardown_kills_the_device_and_joins_the_threads() {
        let heartbeat = std::env::temp_dir().join(format!(
            "hr-adapter-teardown-{}-{}.txt",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_file(&heartbeat);
        let mut command = Command::new(node());
        command
            .arg(format!(
                "{}/tests/fixtures/adapter-echo.mjs",
                env!("CARGO_MANIFEST_DIR")
            ))
            .arg("--ignore-hello")
            .arg("--heartbeat")
            .arg(&heartbeat)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        let (mut child, tree) = windows::DeviceTree::spawn(&mut command).expect("the fake adapter starts");
        #[cfg(unix)]
        let (mut child, tree) =
            unix::DeviceTree::spawn(&mut command).expect("the fake adapter starts");
        #[cfg(not(any(windows, unix)))]
        let mut child = command.spawn().expect("the fake adapter starts");
        let _stdin = child.stdin.take();
        let _stdout = child.stdout.take();
        let _stderr = child.stderr.take();
        let child = Mutex::new(child);
        let shared = Arc::new(Shared {
            state: Mutex::new(State::new()),
            changed: Condvar::new(),
            clock: OnceLock::new(),
            options: StdioOptions::default(),
            #[cfg(windows)]
            tree,
            #[cfg(unix)]
            tree,
        });
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = {
            let shared = Arc::clone(&shared);
            let finished = Arc::clone(&finished);
            spawn_thread("adapter-test-worker", move || {
                while shared.lock().closed.is_none() {
                    thread::sleep(Duration::from_millis(1));
                }
                finished.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .expect("the worker thread starts")
        };
        // Let the device write its heartbeat at least once.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !heartbeat.exists() {
            assert!(Instant::now() < deadline, "the device did not start");
            thread::sleep(Duration::from_millis(10));
        }

        teardown(&shared, &child, vec![worker]);

        assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
        let first = std::fs::read_to_string(&heartbeat).expect("the device wrote its heartbeat");
        thread::sleep(Duration::from_millis(300));
        let second = std::fs::read_to_string(&heartbeat).expect("the heartbeat file stays");
        assert_eq!(first, second, "the device is still running");
        let _ = std::fs::remove_file(&heartbeat);
    }
}
