//! JSONL sink: one JSON object per line, written by a background thread.
//!
//! Producers hand events to a bounded queue and never touch the file. The
//! worker thread batches bursts through a `BufWriter`, flushes when the queue
//! drains, and flushes again on close. Files rotate by size.

use super::bus::{EventBus, Subscription};
use super::event::ObsEvent;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a stopping drain waits for space in the sink queue before it
/// gives up on the remaining events, and the poll interval while it waits.
/// One `stop()` call fixes one absolute deadline `now + STOP_DRAIN_TIMEOUT`;
/// the pump worker and the final drain share that same deadline.
const STOP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_DRAIN_POLL: Duration = Duration::from_millis(1);
/// How long the pump stream waits for a bus event before rechecking `stop`.
const PUMP_IDLE_POLL: Duration = Duration::from_millis(50);

/// Sizing of a JSONL sink.
#[derive(Clone, Debug)]
pub struct JsonlSinkConfig {
    /// Rotate the current file before a line would push it past this size.
    pub max_file_bytes: u64,
    /// Rotated files kept beside the current one (`<path>.1` .. `<path>.N`).
    pub max_backups: usize,
    /// Events buffered between producers and the writer thread.
    pub queue_capacity: usize,
    /// Upper bound on events written between two flushes.
    pub flush_every: usize,
}

impl Default for JsonlSinkConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: 8 * 1024 * 1024,
            max_backups: 4,
            queue_capacity: 8192,
            flush_every: 128,
        }
    }
}

/// Counters of a sink, sampled without locking the writer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SinkStats {
    /// Lines written to disk.
    pub written: u64,
    /// Events dropped: queue full, sink closed or no writable file.
    pub dropped: u64,
    /// Size rotations performed.
    pub rotations: u64,
    /// Rotations refused or aborted; no line was lost, the current file
    /// kept growing and the next event retries.
    pub rotation_failures: u64,
    /// Bytes written to the current file.
    pub bytes: u64,
    /// I/O or encoding errors observed by the writer thread.
    pub errors: u64,
}

#[derive(Debug, Default)]
struct Counters {
    written: AtomicU64,
    dropped: AtomicU64,
    rotations: AtomicU64,
    rotation_failures: AtomicU64,
    bytes: AtomicU64,
    errors: AtomicU64,
}

impl Counters {
    fn snapshot(&self) -> SinkStats {
        SinkStats {
            written: self.written.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            rotations: self.rotations.load(Ordering::Relaxed),
            rotation_failures: self.rotation_failures.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
        }
    }
}

enum Msg {
    Event(ObsEvent),
    Flush(SyncSender<()>),
    Close,
}

struct Writer {
    path: PathBuf,
    config: JsonlSinkConfig,
    /// `None` is a retryable reopen state unless `closed` is set by the
    /// explicit `Close` message; only close is terminal.
    out: Option<BufWriter<File>>,
    closed: bool,
    size: u64,
    pending: usize,
    counters: Arc<Counters>,
    buf: Vec<u8>,
}

impl Writer {
    fn open(path: PathBuf, config: JsonlSinkConfig, counters: Arc<Counters>) -> Self {
        let mut writer = Self {
            path,
            config,
            out: None,
            closed: false,
            size: 0,
            pending: 0,
            counters,
            buf: Vec::with_capacity(512),
        };
        match OpenOptions::new().create(true).append(true).open(&writer.path) {
            Ok(file) => {
                writer.size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
                writer.out = Some(BufWriter::new(file));
            }
            Err(_) => {
                writer.counters.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        writer
    }

    /// Handle one queued message; `false` asks the worker to stop.
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Event(event) => self.event(&event),
            Msg::Flush(reply) => {
                self.flush();
                let _ = reply.send(());
            }
            Msg::Close => {
                self.closed = true;
                return false;
            }
        }
        true
    }

    /// Reopen the append destination after a transient failure. An explicit
    /// close is terminal; every other `out == None` state is retried here on
    /// the next event, without truncating or losing existing lines.
    fn ensure_open(&mut self) -> bool {
        if self.out.is_some() {
            return true;
        }
        if self.closed {
            return false;
        }
        self.reopen_current();
        self.out.is_some()
    }

    fn event(&mut self, event: &ObsEvent) {
        if !self.ensure_open() {
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.buf.clear();
        if serde_json::to_writer(&mut self.buf, event).is_err() {
            self.counters.errors.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.buf.push(b'\n');
        let len = self.buf.len() as u64;
        if self.size > 0 && self.size + len > self.config.max_file_bytes {
            self.rotate();
        }
        let Some(out) = self.out.as_mut() else {
            // The rotation could not reopen the current file; this event is
            // lost, but `out == None` stays retryable on the next event.
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        match out.write_all(&self.buf) {
            Ok(()) => {
                self.size += len;
                self.pending += 1;
                self.counters.written.fetch_add(1, Ordering::Relaxed);
                self.counters.bytes.store(self.size, Ordering::Relaxed);
            }
            Err(_) => {
                self.counters.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn flush(&mut self) {
        if let Some(out) = self.out.as_mut()
            && out.flush().is_err()
        {
            self.counters.errors.fetch_add(1, Ordering::Relaxed);
        }
        self.pending = 0;
    }

    fn rotate(&mut self) {
        // Refuse before touching anything when a backup slot cannot take a
        // file; the current file then keeps growing and no line is lost.
        if !self.rotation_target_free() {
            self.note_rotation_failure();
            return;
        }
        self.flush();
        // Windows refuses to rename a file that is still open.
        self.out = None;
        let backups = self.config.max_backups;
        let moved = if backups == 0 {
            std::fs::remove_file(&self.path).is_ok()
        } else {
            let oldest = backup_path(&self.path, backups);
            let removed = !oldest.is_file() || std::fs::remove_file(&oldest).is_ok();
            let mut shifted = removed;
            if shifted {
                for index in (1..backups).rev() {
                    let from = backup_path(&self.path, index);
                    if from.is_file()
                        && std::fs::rename(&from, backup_path(&self.path, index + 1)).is_err()
                    {
                        shifted = false;
                        break;
                    }
                }
            }
            shifted && std::fs::rename(&self.path, backup_path(&self.path, 1)).is_ok()
        };
        if !moved {
            // Never truncate after a failed rename: reopen the same file and
            // keep appending. The next event retries the rotation.
            self.note_rotation_failure();
            self.reopen_current();
            return;
        }
        self.counters.rotations.fetch_add(1, Ordering::Relaxed);
        self.size = 0;
        self.counters.bytes.store(0, Ordering::Relaxed);
        self.out = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)
            .map(BufWriter::new)
            .map_err(|_| {
                self.counters.errors.fetch_add(1, Ordering::Relaxed);
            })
            .ok();
    }

    /// Every backup slot is either free or a regular file that a rename can
    /// replace. A directory in the chain makes the rotation impossible.
    fn rotation_target_free(&self) -> bool {
        let backups = self.config.max_backups;
        if backups == 0 {
            return true;
        }
        (1..=backups).all(|index| {
            let target = backup_path(&self.path, index);
            !target.exists() || target.is_file()
        })
    }

    fn note_rotation_failure(&mut self) {
        self.counters
            .rotation_failures
            .fetch_add(1, Ordering::Relaxed);
        self.counters.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Reopen the current file for appending after a failed rotation.
    fn reopen_current(&mut self) {
        match OpenOptions::new().create(true).append(true).open(&self.path) {
            Ok(file) => {
                self.size = file.metadata().map(|meta| meta.len()).unwrap_or(self.size);
                self.counters.bytes.store(self.size, Ordering::Relaxed);
                self.out = Some(BufWriter::new(file));
            }
            Err(_) => {
                self.counters.errors.fetch_add(1, Ordering::Relaxed);
                self.out = None;
            }
        }
    }
}

fn push_backup_suffix(buf: &mut std::ffi::OsString, mut index: usize) {
    let mut tmp = [0u8; 24];
    let mut pos = tmp.len();
    if index == 0 {
        pos -= 1;
        tmp[pos] = b'0';
    } else {
        while index > 0 {
            pos -= 1;
            tmp[pos] = b'0' + (index % 10) as u8;
            index /= 10;
        }
    }
    pos -= 1;
    tmp[pos] = b'.';
    let suffix = std::str::from_utf8(&tmp[pos..]).expect("ASCII backup suffix");
    buf.push(suffix);
}

fn backup_path(path: &Path, index: usize) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    push_backup_suffix(&mut name, index);
    PathBuf::from(name)
}

fn worker(path: PathBuf, config: JsonlSinkConfig, rx: Receiver<Msg>, counters: Arc<Counters>) {
    let mut writer = Writer::open(path, config, counters);
    while let Ok(msg) = rx.recv() {
        if !writer.handle(msg) {
            break;
        }
        // Drain the burst without blocking, then flush once for the batch.
        while let Ok(msg) = rx.try_recv() {
            if !writer.handle(msg) {
                writer.flush();
                return;
            }
        }
        if writer.pending >= writer.config.flush_every {
            writer.flush();
        }
    }
    writer.flush();
    if let Some(out) = writer.out.take() {
        let _ = out.into_inner().map(|file| file.sync_all());
    }
}

/// Deliver one pumped event. Ordinary running stays non-blocking; once stop
/// has been requested, events already retained by the bus wait for queue space
/// so the stopping drain cannot silently drop them. The deadline was fixed at
/// `stop()` entry and is shared with the final drain, so stop has one budget.
fn deliver_pumped(
    writer: &JsonlSink,
    event: ObsEvent,
    stopping: &AtomicBool,
    deadline: &Mutex<Option<Instant>>,
) {
    if stopping.load(Ordering::Acquire) {
        // `stop()` publishes the deadline before releasing the stop flag. If
        // it is ever absent, use an already-expired deadline (never a fresh
        // window) so a race cannot extend the stop budget.
        let deadline = deadline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_else(Instant::now);
        writer.write_owned_wait(event, deadline);
    } else {
        writer.write_owned(event);
    }
}

/// Append-only JSONL writer with a background thread.
pub struct JsonlSink {
    path: PathBuf,
    tx: SyncSender<Msg>,
    worker: Mutex<Option<JoinHandle<()>>>,
    counters: Arc<Counters>,
    /// Set by `close`; queued writes and stopping drains fail fast afterwards.
    closed: AtomicBool,
}

impl JsonlSink {
    /// Open (or create) `path` and start the writer thread.
    pub fn open(path: impl AsRef<Path>, config: JsonlSinkConfig) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        // Fail fast when the file cannot be created; the thread only reports.
        OpenOptions::new().create(true).append(true).open(&path)?;
        let (tx, rx) = mpsc::sync_channel::<Msg>(config.queue_capacity.max(1));
        let counters = Arc::new(Counters::default());
        let worker_counters = counters.clone();
        let worker_path = path.clone();
        let worker = std::thread::Builder::new()
            .name("obs-jsonl".to_string())
            .spawn(move || worker(worker_path, config, rx, worker_counters))?;
        Ok(Self {
            path,
            tx,
            worker: Mutex::new(Some(worker)),
            counters,
            closed: AtomicBool::new(false),
        })
    }

    /// Queue one event. Returns `false` when the event was dropped (queue
    /// full or sink closed); never blocks the caller.
    pub fn write(&self, event: &ObsEvent) -> bool {
        self.send_event(event.clone())
    }

    /// Queue one owned event without cloning it. Returns `false` when the
    /// event was dropped (queue full or sink closed); never blocks the caller.
    pub(crate) fn write_owned(&self, event: ObsEvent) -> bool {
        self.send_event(event)
    }

    fn send_event(&self, event: ObsEvent) -> bool {
        if self.closed.load(Ordering::Acquire) {
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        match self.tx.try_send(Msg::Event(event)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Queue one owned event for a stopping drain, waiting in bounded steps for
    /// queue space. A closed sink or a dead worker fails fast instead of
    /// stalling the caller.
    pub(crate) fn write_owned_wait(&self, event: ObsEvent, deadline: Instant) -> bool {
        let mut message = Msg::Event(event);
        loop {
            if self.closed.load(Ordering::Acquire) {
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            match self.tx.try_send(message) {
                Ok(()) => return true,
                Err(TrySendError::Disconnected(_)) => {
                    self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
                Err(TrySendError::Full(returned)) => {
                    message = returned;
                    if Instant::now() >= deadline {
                        self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                        return false;
                    }
                    std::thread::sleep(STOP_DRAIN_POLL);
                }
            }
        }
    }

    /// Block until everything queued so far has been flushed to disk.
    pub fn flush(&self) {
        let (reply, wait) = mpsc::sync_channel(1);
        if self.tx.send(Msg::Flush(reply)).is_ok() {
            let _ = wait.recv();
        }
    }

    /// Flush, stop the writer thread and wait for it.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.tx.send(Msg::Close);
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    pub fn stats(&self) -> SinkStats {
        self.counters.snapshot()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for JsonlSink {
    fn drop(&mut self) {
        self.close();
    }
}

impl std::fmt::Debug for JsonlSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonlSink")
            .field("path", &self.path)
            .field("stats", &self.stats())
            .finish()
    }
}

/// Thread that copies a bus into a sink until stopped.
pub struct SinkPump {
    stop: Arc<AtomicBool>,
    /// Absolute deadline of the current stop drain. `stop()` sets it once at
    /// entry before releasing the stop flag; the pump worker and the final
    /// drain both use it, so a single stop has a single bounded budget.
    stop_deadline: Arc<Mutex<Option<Instant>>>,
    subscription: Arc<Mutex<Subscription>>,
    sink: Arc<JsonlSink>,
    worker: Option<JoinHandle<()>>,
}

impl SinkPump {
    /// Start pumping every event retained by `bus` (from the oldest one).
    pub fn start(bus: &EventBus, sink: Arc<JsonlSink>) -> Self {
        Self::start_with_poll(bus, sink, PUMP_IDLE_POLL)
    }

    fn start_with_poll(bus: &EventBus, sink: Arc<JsonlSink>, idle_poll: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let stop_deadline = Arc::new(Mutex::new(None));
        let shared_deadline = stop_deadline.clone();
        let subscription = Arc::new(Mutex::new(bus.subscribe()));
        let cursor = subscription.clone();
        let writer = sink.clone();
        let worker = std::thread::Builder::new()
            .name("obs-jsonl-pump".to_string())
            .spawn(move || {
                let mut subscription = cursor.lock().unwrap_or_else(PoisonError::into_inner);
                while !flag.load(Ordering::Acquire) {
                    let batch = subscription.poll();
                    if batch.is_empty() {
                        // `next_timeout` advances the cursor, so the event it
                        // returns must be written, never dropped.
                        if let Some(event) = subscription.next_timeout(idle_poll) {
                            deliver_pumped(&writer, event, &flag, &shared_deadline);
                        }
                        continue;
                    }
                    for event in batch {
                        deliver_pumped(&writer, event, &flag, &shared_deadline);
                    }
                }
            })
            .expect("spawn observability pump");
        Self {
            stop,
            stop_deadline,
            subscription,
            sink,
            worker: Some(worker),
        }
    }

    /// Stop pumping and wait for the thread.
    ///
    /// The caller drains once more after the thread is gone, so every event
    /// emitted before this call is written, as long as the bus ring still
    /// retains it. The sink's own `close` flushes what was queued.
    pub fn stop(&mut self) {
        self.stop_with_budget(STOP_DRAIN_TIMEOUT);
    }

    /// Stop with one absolute deadline shared by the pump worker and the final
    /// drain. Joining the worker does not start a second budget.
    fn stop_with_budget(&mut self, budget: Duration) {
        let deadline = Instant::now() + budget;
        *self
            .stop_deadline
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(deadline);
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let events = {
            let mut subscription = self
                .subscription
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            subscription.poll()
        };
        for event in events {
            self.sink.write_owned_wait(event, deadline);
        }
    }
}

impl Drop for SinkPump {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod stop_budget_tests {
    use super::*;
    use crate::obs::{EventBus, EventKind, ObsEvent};
    use serde_json::json;

    fn event(seq: u64) -> ObsEvent {
        ObsEvent {
            seq,
            at_us: seq,
            kind: EventKind::FrameCaptured,
            trigger: None,
            round: None,
            data: json!({"feed": "screen"}),
        }
    }

    #[test]
    fn sink_pump_stop_shares_one_deadline_with_the_pump_worker() {
        let dir = std::env::temp_dir().join(format!("hr-obs-stop-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("events.jsonl");
        let queue_capacity = 16usize;
        let sink = Arc::new(
            JsonlSink::open(
                &path,
                JsonlSinkConfig {
                    max_file_bytes: 6000,
                    max_backups: 120_000,
                    queue_capacity,
                    flush_every: 1,
                },
            )
            .expect("open sink"),
        );
        let big = ObsEvent {
            data: json!({"feed": "screen", "pad": "x".repeat(10_000)}),
            ..event(900_001)
        };
        sink.write(&big);
        sink.flush();
        // The next event starts a long rotation and keeps the writer busy while
        // the queue fills, so both drains have to wait for queue space.
        assert!(sink.write(&event(900_002)));
        for index in 0..queue_capacity - 1 {
            assert!(sink.write(&event(900_100 + index as u64)));
        }
        let bus = EventBus::new(512);
        // A long idle poll guarantees the pump is parked in `next_timeout` and
        // therefore consumes the events below only after stop sets the flag and
        // its shared deadline.
        let mut pump = SinkPump::start_with_poll(&bus, sink.clone(), Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(15));
        let stop_flag = pump.stop.clone();
        let stop_deadline = pump.stop_deadline.clone();
        let budget = Duration::from_millis(200);
        let before = Instant::now();
        let stopper = std::thread::spawn(move || {
            pump.stop_with_budget(budget);
        });
        while !stop_flag.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        let shared_deadline = stop_deadline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .expect("stop entry publishes the shared deadline");
        assert!(shared_deadline >= before + budget);
        let total = 24u64;
        for at_us in 1..=total {
            bus.emit(
                at_us,
                EventKind::FrameCaptured,
                None,
                None,
                json!({"feed": "screen"}),
            );
        }
        stopper.join().expect("join stop");
        let overshoot = Instant::now().saturating_duration_since(shared_deadline);
        assert!(
            overshoot < Duration::from_millis(80),
            "final drain started a new stop budget; overshot the shared deadline by {overshoot:?}"
        );
        assert!(
            sink.stats().dropped > 0,
            "the full queue should have outlasted the shared deadline"
        );
        sink.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
