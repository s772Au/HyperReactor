//! Reviewed text-in/text-out Programs. No program source, path, deployment
//! policy or ambient authority is accepted from the command stream.
use super::*;
use crate::{
    isolation::Stop,
    managed::{prepare_trusted, Runtime as Isolation, Submission},
    native::Language,
    signals::Reply,
};
use std::{
    io::Read,
    path::PathBuf,
    sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError},
    thread::{self, JoinHandle},
    time::{Duration, SystemTime},
};

const REVISION: u64 = 101;
pub(super) struct Service {
    endpoint: Handle,
    stop: Stop,
    tx: Option<SyncSender<String>>,
    rx: Option<Receiver<String>>,
    io_thread: Option<JoinHandle<()>>,
    work_dir: PathBuf,
    waiting: HashMap<u64, Reply>,
    running: Option<(Turn, Instant)>,
    failed: bool,
}
impl Drop for Service {
    fn drop(&mut self) {
        // Stop the child before touching its build directory. Closing the
        // sender lets the managed I/O thread leave a blocked recv, and joining
        // it releases the worker's pipe/file handles before cleanup.
        self.stop.request();
        self.tx.take();
        self.rx.take();
        if let Some(thread) = self.io_thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_dir_all(&self.work_dir);
    }
}

struct WorkDirCleanup {
    path: PathBuf,
    keep: bool,
}
impl Drop for WorkDirCleanup {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}
impl Service {
    pub(super) fn launch(k: &mut Kernel, source: PathBuf, lanes: &[Lane]) -> Option<Self> {
        let language = match source.extension()?.to_str()? {
            "rs" => Language::Rust,
            "cpp" => Language::Cpp,
            _ => return None,
        };
        if source.metadata().ok()?.len() > 1_048_576 {
            return None;
        }
        let rights = Rights::RUN | Rights::FIRE | Rights::RENEW;
        let limits = ProgramLimits {
            rights,
            default: Policy::Ordered,
            concurrency: 1.try_into().ok()?,
            pending_per_trigger: 32.try_into().ok()?,
        };
        let sub = Submission {
            language,
            source: std::fs::read_to_string(source).ok()?,
            requested: limits,
        };
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_nanos();
        let work = std::env::temp_dir().join(format!("hrt-{}-{nonce}", std::process::id()));
        let mut cleanup = WorkDirCleanup {
            path: work.clone(),
            keep: false,
        };
        // Readiness is a cold-start barrier, outside the event loop.
        let prepared = prepare_trusted(sub, limits, Isolation::AppContainer, &work)
            .ok()?
            .join()
            .ok()?
            .ok()?;
        let mut worker = prepared.activate(k, REVISION).ok()?;
        let stop = worker.stop_handle().ok()?;
        let entry = k.export(
            REVISION,
            "process",
            Entry {
                access: Access::Exclusive,
                default: Policy::Ordered,
                rights,
            },
        )?;
        let endpoint = k.register_trigger(
            35,
            rights,
            Trigger {
                source: Source::Signal,
                target: entry,
                expires_us: u64::MAX,
                max_fires: 5000.try_into().ok()?,
                policy: None,
            },
        )?;
        for lane in lanes.iter().filter(|l| l.spec.program) {
            if !k.set_call_grant(lane.source, entry, true) {
                return None;
            }
        }
        let (tx, requests) = sync_channel::<String>(1);
        let (answers, rx) = sync_channel(1);
        let io_thread = thread::Builder::new()
            .name("managed-io".into())
            .spawn(move || {
                let mut reader = io::BufReader::new(&mut worker.output);
                while let Ok(line) = requests.recv() {
                    if writeln!(&mut worker.input, "{line}").is_err()
                        || worker.input.flush().is_err()
                    {
                        break;
                    }
                    let mut data = String::new();
                    if reader.by_ref().take(8194).read_line(&mut data).is_err()
                        || data.len() > 8193
                        || !data.ends_with('\n')
                    {
                        break;
                    }
                    let Ok(value) = serde_json::from_str::<String>(&data) else {
                        break;
                    };
                    if value.len() > 2048 || answers.send(value).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        cleanup.keep = true;
        Some(Self {
            endpoint,
            stop,
            tx: Some(tx),
            rx: Some(rx),
            io_thread: Some(io_thread),
            work_dir: work,
            waiting: HashMap::new(),
            running: None,
            failed: false,
        })
    }
    pub(super) fn submit(
        &mut self,
        k: &mut Kernel,
        id: u64,
        caller: &Turn,
        data: String,
        now: u64,
    ) -> Option<Value> {
        if self.failed || self.waiting.contains_key(&id) || data.len() > 2048 {
            return None;
        }
        let (turn, reply) = k.call(
            caller,
            self.endpoint,
            json!(data),
            now,
            |_, to| to == self.endpoint,
            || false,
        )?;
        if let Err(item) = k.enqueue_program(Invocation { event: id, turn }) {
            k.fail(item.turn);
            return None;
        }
        self.waiting.insert(id, reply);
        self.pump(k, now);
        Some(json!(true))
    }
    pub(super) fn pump(&mut self, k: &mut Kernel, now: u64) {
        if self.failed {
            return;
        }
        if let Some((mut t, since)) = self.running.take() {
            match self
                .rx
                .as_ref()
                .map_or(Err(TryRecvError::Disconnected), Receiver::try_recv)
            {
                Ok(line) if k.can_execute(&t) => {
                    k.reply(&mut t, json!(line));
                    k.finish(t, Decision::Renew);
                }
                Err(TryRecvError::Empty)
                    if k.can_execute(&t) && since.elapsed() < Duration::from_secs(3) =>
                {
                    self.running = Some((t, since));
                    return;
                }
                _ => {
                    k.fail(t);
                    self.shutdown(k);
                    return;
                }
            }
        }
        if let Some(item) = k.next_program(REVISION, now, |_| {}) {
            let t = item.turn;
            if self
                .tx
                .as_ref()
                .is_none_or(|tx| tx.try_send(t.arguments().unwrap().to_string()).is_err())
            {
                k.fail(t);
                self.shutdown(k);
                return;
            }
            self.running = Some((t, Instant::now()));
        }
    }
    fn shutdown(&mut self, k: &mut Kernel) {
        self.failed = true;
        self.stop.request();
        k.revoke(None, self.endpoint, Rights::ALL, |_, _, _| true);
        while let Some(item) = k.next_program(REVISION, u64::MAX, |_| {}) {
            k.fail(item.turn)
        }
        self.waiting.clear();
    }
    pub(super) fn poll(&mut self, k: &Kernel, id: u64, caller: &Turn) -> Option<Value> {
        use crate::signals::Poll;
        let status = self.waiting.get(&id)?.poll(k, caller);
        if status == Poll::Pending {
            return Some(json!({"pending":true}));
        }
        self.waiting.remove(&id);
        match status {
            Poll::Returned(v) => Some(json!({"data":v})),
            _ => None,
        }
    }
}
