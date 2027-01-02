//! Single-writer tg runner. Blocking HTTP runs on persistent I/O workers.
use crate::{
    Handle, Turn,
    harness::Harness,
    prompt::CachePoint,
    timing::Window,
    transport::{SseLimits, SseParser},
    triggers::{Event, Target},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Read,
    sync::{
        Arc, Mutex,
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};

enum Message {
    Wake(Handle),
    Stop,
    First(u64),
    Call(u64, Value),
    End(u64, Result<Vec<Value>, String>),
}
#[derive(Clone)]
pub struct Control(SyncSender<Message>, Arc<std::sync::atomic::AtomicBool>);
impl Control {
    pub fn trigger(&self, h: Handle) -> bool {
        self.0.try_send(Message::Wake(h)).is_ok()
    }
    pub fn stop(&self) -> bool {
        self.1.store(true, std::sync::atomic::Ordering::Release);
        !matches!(
            self.0.try_send(Message::Stop),
            Err(mpsc::TrySendError::Disconnected(_))
        )
    }
}
type Tx = SyncSender<Message>;
/// Bounded reads, one JSON payload per Responses SSE event.
fn stream(reader: impl Read, n: u64, tx: &Tx) -> Result<Vec<Value>, String> {
    const MAX_RESPONSE_BYTES: usize = 4_194_304;
    let mut first = false;
    let mut output = None;
    let mut input = reader.take((MAX_RESPONSE_BYTES + 1) as u64);
    let mut parser = SseParser::with_limits(SseLimits {
        max_line_bytes: 1 << 20,
        max_data_bytes: MAX_RESPONSE_BYTES,
    });
    let mut buf = [0u8; 8192];
    let mut bytes = 0usize;
    'read: loop {
        let size = input.read(&mut buf).map_err(|_| "read failed")?;
        if size == 0 {
            break;
        }
        bytes += size;
        if bytes > MAX_RESPONSE_BYTES {
            return Err("response too large".into());
        }
        parser.feed(&buf[..size]).map_err(|_| "invalid event")?;
        while let Some(frame) = parser.next_frame() {
            if frame.data == "[DONE]" {
                break 'read;
            }
            let mut ev: Value = serde_json::from_str(&frame.data).map_err(|_| "invalid event")?;
            let tag = ev["type"].as_str().ok_or("missing event type")?;
            if !first
                && (tag.ends_with(".delta")
                    || tag == "response.output_item.added" && ev["item"]["name"].is_string()
                    || tag == "response.output_item.done")
            {
                first = true;
                tx.send(Message::First(n)).map_err(|_| "shutdown")?;
            }
            match tag {
                "response.output_item.done" if ev["item"]["type"] == "function_call" => {
                    tx.send(Message::Call(n, ev["item"].take()))
                        .map_err(|_| "shutdown")?;
                }
                "response.completed" => {
                    if output.is_some() {
                        return Err("duplicate completion".into());
                    }
                    let Value::Array(items) = ev["response"]["output"].take() else {
                        return Err("missing output".into());
                    };
                    output = Some(items);
                }
                "response.incomplete" | "response.failed" | "error" => {
                    return Err("provider failure".into());
                }
                _ => {}
            }
        }
    }
    output.ok_or_else(|| "incomplete stream".into())
}

pub struct DeepSeek {
    agent: ureq::Agent,
    token: String,
}
impl DeepSeek {
    pub fn new(key: &str) -> Self {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        let agent = ureq::config::Config::builder()
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(30)))
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::NativeTls)
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .build()
            .new_agent();
        Self {
            agent,
            token: format!("Bearer {}", key.trim()),
        }
    }
    fn send(&self, body: Value, n: u64, tx: &Tx) -> Result<Vec<Value>, String> {
        let mut resp = self
            .agent
            .post("https://api.deepseek.com/responses")
            .header("Authorization", &self.token)
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream")
            .send(body.to_string())
            .map_err(|e| match e {
                ureq::Error::StatusCode(code) => format!("HTTP {code}"),
                _ => "transport failure".into(),
            })?;
        if resp.status() != 200 {
            return Err("unexpected status".into());
        }
        stream(resp.body_mut().as_reader(), n, tx)
    }
}
struct Flight {
    t: Turn,
    suffix: Vec<Value>,
    sent: u64,
    first: Option<u64>,
    action: Option<u64>,
    calls: HashMap<String, (String, Value)>,
    invalid: bool,
}
impl Flight {
    fn call(&mut self, r: &mut Harness, item: &Value, now: u64) -> Result<(), String> {
        if item["name"] != "tg" {
            return Err("unsupported tool".into());
        }
        let id = item["call_id"]
            .as_str()
            .filter(|v| !v.is_empty())
            .ok_or("missing id")?;
        let args = item["arguments"].as_str().ok_or("missing args")?;
        if let Some((seen, _)) = self.calls.get(id) {
            if seen != args {
                return Err("conflicting replay".into());
            }
            return Ok(());
        }
        if self.calls.len() >= 64 {
            return Err("call limit".into());
        }
        let result = match r.tg_call(&mut self.t, args, now) {
            Ok(v) => {
                self.action.get_or_insert(now);
                v
            }
            Err(e) => json!({"error":format!("{e:?}")}),
        };
        self.calls.insert(id.into(), (args.into(), result));
        Ok(())
    }
    fn commit(
        &mut self,
        r: &mut Harness,
        items: Vec<Value>,
        now: u64,
    ) -> Result<Arc<CachePoint>, String> {
        if self.invalid {
            return Err("invalid tool event".into());
        }
        let call_count = items.iter().filter(|v| v["type"] == "function_call").count();
        let mut results = Vec::with_capacity(call_count);
        let mut seen =
            (call_count > 4).then(|| std::collections::HashSet::with_capacity(call_count));
        for item in items.iter().filter(|v| v["type"] == "function_call") {
            self.call(r, item, now)?;
            let id = item["call_id"].as_str().unwrap();
            let duplicate = match seen.as_mut() {
                Some(set) => !set.insert(id),
                None => results.iter().any(|v: &Value| v["call_id"] == id),
            };
            if duplicate {
                return Err("duplicate output".into());
            }
            results.push(json!({"type":"function_call_output","call_id":id,"output":self.calls[id].1.to_string()}))
        }
        if results.len() != self.calls.len() {
            return Err("missing final call".into());
        }
        self.suffix.extend(items);
        self.suffix.extend(results);
        self.t.collected = true;
        r.kernel_mut()
            .commit_branch(&mut self.t, std::mem::take(&mut self.suffix))
            .ok_or_else(|| "commit rejected".into())
    }
}
pub struct Report {
    pub source: Handle,
    pub first_us: Option<u64>,
    pub tg_us: Option<u64>,
    pub elapsed_us: u64,
    pub result: Result<Arc<CachePoint>, String>,
}
pub struct Resident {
    #[cfg(feature = "sqlite")]
    feeds: Vec<(crate::history::SqlProgram, Option<Turn>)>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
    harness: Harness,
    inbox: mpsc::Receiver<Message>,
    work: SyncSender<(u64, Value)>,
    capacity: usize,
}
impl Resident {
    /// Trusted host approves a source, a reader and optionally one
    /// long-lived program turn allowed to signal that exact reader.
    #[cfg(feature = "sqlite")]
    pub fn bind_sql(&mut self, program: crate::history::SqlProgram, sender: Option<Turn>) -> bool {
        let k = self.harness.kernel();
        let target = program.reader();
        let valid = k.target(program.source()) == Some(Target::Llm)
            && k.target(target) == Some(Target::Llm)
            && k.feeds(target).is_some_and(|mut feeds| {
                feeds.any(|f| f.id == program.feed_id() && f.kind == crate::prompt::Kind::Text)
            })
            && !self
                .feeds
                .iter()
                .any(|(p, _)| p.reader() == target && p.feed_id() == program.feed_id())
            && sender.as_ref().is_none_or(|s| {
                matches!(s.target(), Target::Program(_) | Target::Function(_))
                    && k.can_execute(s)
                    && k.permits(s.source(), crate::Rights::RUN | crate::Rights::SIGNAL)
                    && k.lookup(target)
                        .and_then(|s| s.schedule)
                        .is_some_and(|p| p.config.source == crate::triggers::Source::Signal)
            });
        if !valid {
            if let Some(t) = sender {
                self.harness.kernel_mut().fail(t)
            }
            return false;
        }
        self.feeds.push((program, sender));
        true
    }
    pub fn new(harness: Harness, provider: DeepSeek, workers: usize) -> (Self, Control) {
        Self::start(harness, workers, move |body, n, tx| {
            provider.send(body, n, tx)
        })
    }
    fn start(
        harness: Harness,
        workers: usize,
        send: impl Fn(Value, u64, &Tx) -> Result<Vec<Value>, String> + Sync + Send + 'static,
    ) -> (Self, Control) {
        assert!(workers > 0);
        let (tx, inbox) = mpsc::sync_channel(256);
        let (work, rx) = mpsc::sync_channel(workers);
        let rx = Arc::new(Mutex::new(rx));
        let send = Arc::new(send);
        for _ in 0..workers {
            let (rx, send, tx) = (rx.clone(), send.clone(), tx.clone());
            std::thread::spawn(move || {
                loop {
                    let request = rx.lock().unwrap().recv();
                    let Ok((n, body)) = request else { break };
                    let result = send(body, n, &tx);
                    if tx.send(Message::End(n, result)).is_err() {
                        break;
                    }
                }
            });
        }
        let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let control = Control(tx, stopping.clone());
        (
            Self {
                #[cfg(feature = "sqlite")]
                feeds: vec![],
                stopping,
                harness,
                inbox,
                work,
                capacity: workers,
            },
            control,
        )
    }

    /// Clock origin is entry into run, continuing the Harness clock floor.
    /// Handler must not block the kernel.
    pub fn run(self, report: impl FnMut(Report)) {
        let _ = self.run_inner(report);
    }

    /// Same loop as `run`, returning the harness after stop so in-module
    /// regressions can inspect scheduler state that Resident does not report.
    fn run_inner(mut self, mut report: impl FnMut(Report)) -> Harness {
        let start = Instant::now();
        let base = self.harness.clock_us();
        let clock = || base.saturating_add(start.elapsed().as_micros() as u64);
        let mut stats = Window::new(64);
        let mut pending = HashMap::<u64, Flight>::new();
        let mut wake = None;
        let r = &mut self.harness;
        loop {
            if self.stopping.load(std::sync::atomic::Ordering::Acquire) {
                for (_, f) in pending {
                    r.kernel_mut().fail(f.t)
                }
                break;
            }
            let now = clock();
            let mut free = self.capacity - pending.len();
            let mut admit = |_: Handle| {
                if free > 0 {
                    free -= 1;
                    true
                } else {
                    false
                }
            };
            let mut turns = vec![];
            if let Some(h) = wake.take() {
                if let Some(t) = r.kernel_mut().trigger(h, Event::External, now, || admit(h)) {
                    turns.push(t)
                } else {
                    report(Report {
                        source: h,
                        first_us: None,
                        tg_us: None,
                        elapsed_us: 0,
                        result: Err("event not admitted".into()),
                    })
                }
            }
            turns.extend(r.ready(now, admit).expect("monotonic clock"));
            #[cfg(feature = "sqlite")]
            for (p, sender) in &mut self.feeds {
                if pending.len() + turns.len() >= self.capacity {
                    break;
                }
                if let Some(s) = sender
                    && let Some(t) = p.signal(r.kernel_mut(), s, now, |_, _| true, || true)
                {
                    turns.push(t);
                }
            }
            // Resident has no Host consumer for admission refusal notices.
            // Drain them after each scheduling pass so a long-running process
            // cannot grow this observer queue without bound.
            drop(r.kernel_mut().take_admission_notices());
            // Resident has no event bus for periodic ledger observations.
            // Drain them after each scheduling pass for the same boundedness
            // guarantee as admission refusal notices.
            drop(r.kernel_mut().take_tick_events());
            for t in turns {
                let source = t.source();
                let req = r
                    .kernel()
                    .responses_request(&t, now, stats.snapshot(), |_f| {
                        #[cfg(feature = "sqlite")]
                        {
                            self.feeds
                                .iter()
                                .find_map(|(p, _)| p.sample(source, _f, p.revision()))
                        }
                        #[cfg(not(feature = "sqlite"))]
                        {
                            None
                        }
                    });
                let Ok(mut body) = req else {
                    r.kernel_mut().fail(t);
                    report(Report {
                        source,
                        first_us: None,
                        tg_us: None,
                        elapsed_us: 0,
                        result: Err("cannot assemble tg request".into()),
                    });
                    continue;
                };
                if t.target() != Target::Llm || t.recipe.as_ref().is_none_or(|p| !p.offers_tg()) {
                    r.kernel_mut().fail(t);
                    report(Report {
                        source,
                        first_us: None,
                        tg_us: None,
                        elapsed_us: 0,
                        result: Err("requires Functions tg".into()),
                    });
                    continue;
                }
                let prefix = t.recipe.as_ref().unwrap().point.items().count();
                if t.is_grace() {
                    let phase = json!({"role":"user","content":"Grace: inspect only. Do not repeat prior actions."});
                    body["input"].as_array_mut().unwrap().push(phase);
                }
                let suffix = body["input"].as_array().unwrap()[prefix..].to_vec();
                let n = t.sequence;
                let sent = clock();
                pending.insert(
                    n,
                    Flight {
                        t,
                        suffix,
                        sent,
                        first: None,
                        action: None,
                        calls: HashMap::new(),
                        invalid: false,
                    },
                );
                self.work.send((n, body)).expect("workers alive");
            }
            // A due but denied Once/Grace waits for a worker event, RPM
            // refund, or the next future timer. It must not mask other timers.
            let mut deadline = r.deadline();
            if deadline.is_some_and(|d| d <= now) {
                let k = r.kernel();
                deadline = k
                    .slots
                    .iter()
                    .filter(|s| {
                        matches!(
                            s.state,
                            crate::State::Running
                                | crate::State::InGrace
                                | crate::State::PendingGrace
                        )
                    })
                    .filter_map(|s| {
                        let p = s.schedule?;
                        let timer = matches!(
                            p.config.source,
                            crate::triggers::Source::Once { .. }
                                | crate::triggers::Source::Periodic { .. }
                        );
                        Some(
                            if timer
                                && !s.paused
                                && s.awaiting.is_none()
                                && p.due > now
                                && p.remaining > 0
                            {
                                p.due.min(p.config.expires_us)
                            } else {
                                p.config.expires_us
                            },
                        )
                    })
                    .chain(k.admission.as_ref().and_then(|a| a.next_refund()))
                    .min();
            }
            #[cfg(feature = "sqlite")]
            if self.feeds.iter().any(|(p, s)| s.is_some() && p.changed())
                && let Some(refund) = r.kernel().admission.as_ref().and_then(|a| a.next_refund())
            {
                deadline = Some(deadline.map_or(refund, |d| d.min(refund)));
            }
            let msg = match deadline {
                None => self.inbox.recv().ok(),
                Some(d) => {
                    let wait = Duration::from_micros(d.saturating_sub(clock()));
                    match self.inbox.recv_timeout(wait) {
                        Ok(m) => Some(m),
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(_) => None,
                    }
                }
            };
            let at = clock();
            match msg {
                Some(Message::Wake(h)) => wake = Some(h),
                Some(Message::First(n)) => pending.get_mut(&n).unwrap().first = Some(at),
                Some(Message::Call(n, item)) => {
                    let f = pending.get_mut(&n).unwrap();
                    if !f.invalid && f.call(r, &item, at).is_err() {
                        f.invalid = true
                    }
                }
                Some(Message::End(n, result)) => {
                    r.kernel_mut().expire(at);
                    let mut f = pending.remove(&n).unwrap();
                    let result = result.and_then(|items| f.commit(r, items, at));
                    let source = f.t.source();
                    #[cfg(feature = "sqlite")]
                    if let Ok(cp) = &result {
                        for (p, _) in &mut self.feeds {
                            if p.source() == source && p.publish(cp).is_err() {
                                eprintln!("SQL feed {} invalidated", p.feed_id());
                            }
                        }
                    }
                    if result.is_ok() {
                        stats.record_action(f.sent, f.first, f.action, at);
                        r.finish(f.t);
                    } else {
                        r.kernel_mut().fail(f.t)
                    }
                    report(Report {
                        source,
                        first_us: f.first.map(|v| v - f.sent),
                        tg_us: f.action.map(|v| v - f.sent),
                        elapsed_us: at - f.sent,
                        result,
                    });
                }
                _ => {
                    for (_, f) in pending {
                        r.kernel_mut().fail(f.t)
                    }
                    break;
                }
            }
        }
        #[cfg(feature = "sqlite")]
        for (_, s) in self.feeds {
            if let Some(t) = s {
                r.kernel_mut().fail(t)
            }
        }
        self.harness
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Kernel, Rights, Ring,
        harness::schema,
        inference::Protocol,
        prompt::Block,
        triggers::{Source, Trigger},
    };
    fn fixture() -> (Harness, Handle) {
        let mut k = Kernel::new(4);
        let h = k
            .register_in_ring(
                Ring::System,
                0,
                Rights::ALL,
                Trigger {
                    target: Target::Llm,
                    source: Source::External,
                    policy: None,
                    max_fires: 3.try_into().unwrap(),
                    expires_us: 30_000_000,
                },
            )
            .unwrap();
        let root = CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap();
        assert!(k.bind_prompt(h, root, vec![Block::Text("ask".into())]));
        let mut r = Harness::new(k);
        r.allow(h, h, "new").unwrap();
        (r, h)
    }
    fn event(cmd: &str) -> Value {
        json!({"type":"function_call","call_id":"one","name":"tg","arguments":json!({"cmd":cmd}).to_string()})
    }
    #[test]
    fn stream_uses_sse_framing_for_bom_crlf_and_multiline_data() {
        let wire = concat!(
            "\u{feff}data: {\"type\":\"response.completed\",\r\n",
            "data: \"response\":{\r\n",
            "data: \"output\":[\r\n",
            "data: ]}}\r\n",
            "\r\n",
            "data: [DONE]\r\n",
            "\r\n",
        );
        let (tx, _rx) = mpsc::sync_channel(2);
        let output = stream(wire.as_bytes(), 1, &tx).expect("valid SSE response");
        assert!(output.is_empty());
    }
    #[cfg(feature = "sqlite")]
    #[test]
    fn sql_change_drives_second_request_without_disk() {
        use crate::{
            history::SqlProgram,
            prompt::{Feed, Kind},
        };
        let (mut r, h) = fixture();
        let k = r.kernel_mut();
        let config = |source, target| Trigger {
            source,
            target,
            policy: None,
            max_fires: 2.try_into().unwrap(),
            expires_us: 10_000_000,
        };
        let reader = k
            .register_trigger(1, Rights::ALL, config(Source::Signal, Target::Llm))
            .unwrap();
        let sender = k
            .register_trigger(
                2,
                Rights::RUN | Rights::SIGNAL | Rights::FIRE,
                config(Source::External, Target::Program(72)),
            )
            .unwrap();
        let owner = k.trigger(sender, Event::External, 0, || panic!()).unwrap();
        let point = CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap();
        assert!(k.bind_prompt(
            reader,
            point,
            vec![Block::Feed(Feed {
                id: 9,
                kind: Kind::Text,
                pre_roll_us: 0
            })]
        ));
        let sql=SqlProgram::new(h,reader,9,1,"SELECT json_extract(body,'$.output') FROM items WHERE json_extract(body,'$.type')='function_call_output'",vec![]).unwrap();
        let (tx, rx) = mpsc::channel();
        let (mut runner, c) = Resident::start(r, 1, move |body, _, _| {
            tx.send(body["input"][0]["content"][0]["text"].clone())
                .unwrap();
            Ok(vec![event("+")])
        });
        assert!(runner.bind_sql(sql, Some(owner)));
        assert!(c.trigger(h));
        let stop = c.clone();
        let worker = std::thread::spawn(move || {
            runner.run(|e| {
                assert!(e.result.is_ok());
                if e.source == reader {
                    stop.stop();
                }
            })
        });
        let first = rx.recv_timeout(Duration::from_secs(2));
        let second = rx.recv_timeout(Duration::from_secs(2));
        c.stop();
        worker.join().unwrap();
        assert_eq!(first.unwrap(), "ask");
        assert_eq!(second.unwrap(), r#"[["true"]]"#);
    }
    #[test]
    fn wake_replay_and_commit() {
        let (r, h) = fixture();
        let (runner, c) = Resident::start(r, 2, |body, n, tx| {
            assert_eq!(body["input"][0]["content"][0]["text"], "ask");
            let call = event(r#"new self {"ms":1000,"text":"next"}"#);
            let done = json!({"type":"response.output_item.done","item":call});
            let end = json!({"type":"response.completed","response":{"output":[call]}});
            let wire = format!("data: {done}\n\ndata: {done}\n\ndata: {end}\n\ndata: [DONE]\n\n");
            stream(wire.as_bytes(), n, tx)
        });
        assert!(c.trigger(h));
        let mut reports = 0;
        runner.run(|e| {
            reports += 1;
            let p = e.result.unwrap();
            assert_eq!(p.items().count(), 3);
            assert_eq!(p.items().last().unwrap()["output"], "\"T2\"");
            assert!(e.tg_us.is_some());
            c.stop();
        });
        assert_eq!(reports, 1);
    }
    #[test]
    fn resident_continues_an_already_advanced_harness_clock() {
        let (mut r, h) = fixture();
        assert!(
            r.ready(1_000_000, |_| true)
                .expect("advance the harness")
                .is_empty()
        );
        let (tx, rx) = mpsc::channel();
        let (runner, c) = Resident::start(r, 1, move |_, _, _| {
            let _ = tx.send(());
            Ok(Vec::new())
        });
        assert!(c.trigger(h));
        let returned = runner.run_inner(|_| {
            c.stop();
        });
        assert!(
            rx.try_recv().is_ok(),
            "the resident loop must reach its worker after continuing the Harness clock"
        );
        assert!(
            returned.clock_us() >= 1_000_000,
            "the Resident must continue the Harness floor, not reset the clock to zero"
        );
    }
    #[test]
    fn failed_stream_aborts_staged_child() {
        let (mut r, h) = fixture();
        let t = r
            .kernel_mut()
            .trigger(h, Event::External, 0, || true)
            .unwrap();
        let mut f = Flight {
            t,
            sent: 0,
            first: None,
            action: None,
            calls: HashMap::new(),
            suffix: vec![],
            invalid: false,
        };
        let call = event(r#"new self {"ms":1}"#);
        f.call(&mut r, &call, 0).unwrap();
        assert!(r.ready(1000, |_| true).unwrap().is_empty());
        assert!(f.call(&mut r, &event("+"), 1000).is_err());
        r.kernel_mut().fail(f.t);
        assert_eq!(r.deadline(), Some(30_000_000));
        assert!(r.ready(2000, |_| true).unwrap().is_empty());
        let (tx, _rx) = mpsc::sync_channel(2);
        assert!(stream(b"data: [DONE]\n".as_slice(), 1, &tx).is_err());
    }
    #[test]
    fn commit_handles_many_calls_and_rejects_duplicate_call_id() {
        let (r, h) = fixture();
        let calls: Vec<Value> = (0..6)
            .map(|i| {
                json!({
                    "type": "function_call",
                    "call_id": format!("c{i}"),
                    "name": "tg",
                    "arguments": json!({"cmd": "+"}).to_string()
                })
            })
            .collect();
        let (runner, c) = Resident::start(r, 1, move |_, _, _| Ok(calls.clone()));
        assert!(c.trigger(h));
        let mut results = Vec::new();
        runner.run(|e| {
            results.push(e.result.map(|p| p.items().count()));
            c.stop();
        });
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].as_ref().unwrap(), &13);

        let (r2, h2) = fixture();
        let dup_calls: Vec<Value> = ["a", "b", "c", "d", "e", "a"]
            .into_iter()
            .map(|id| {
                json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": "tg",
                    "arguments": json!({"cmd": "+"}).to_string()
                })
            })
            .collect();
        let (runner2, c2) = Resident::start(r2, 1, move |_, _, _| Ok(dup_calls.clone()));
        assert!(c2.trigger(h2));
        let mut errs = Vec::new();
        runner2.run(|e| {
            errs.push(e.result.err().unwrap_or_default());
            c2.stop();
        });
        assert_eq!(errs, vec!["duplicate output"]);
    }

    #[test]
    fn run_drains_admission_refusals_each_pass() {
        use crate::admission::Limits;
        use std::time::Duration;

        let mut k = Kernel::with_limits(
            2,
            Limits {
                base_rpm: 1,
                hard_rpm: 1,
                voice_rpm: 0,
                concurrency: 1,
                voice_slots: 0,
            },
        )
        .expect("valid admission limits");
        let h = k
            .register_in_ring(
                Ring::Reactor,
                0,
                Rights::ALL,
                Trigger {
                    target: Target::Llm,
                    source: Source::External,
                    policy: None,
                    max_fires: 10_000.try_into().unwrap(),
                    expires_us: 30_000_000,
                },
            )
            .unwrap();
        let root = CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap();
        assert!(k.bind_prompt(h, root, vec![Block::Text("ask".into())]));
        let mut r = Harness::new(k);
        r.allow(h, h, "new").unwrap();
        let (runner, c) = Resident::start(r, 1, |_, _, _| Err("offline test provider".to_owned()));
        let sender = c.clone();
        let driver = std::thread::spawn(move || {
            for _ in 0..100 {
                sender.trigger(h);
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(100));
            sender.stop();
        });
        let mut harness = runner.run_inner(|_| {});
        driver.join().unwrap();
        let (_, refused) = harness.kernel().admission_charges();
        assert!(refused >= 10, "the wake burst must exercise admission refusals: {refused}");
        assert!(
            harness.kernel_mut().take_admission_refusals().is_empty(),
            "Resident must drain notices it has no consumer for instead of retaining them forever"
        );
    }

    #[test]
    fn run_drains_tick_events_without_host_consumer() {
        use crate::contract::config::{
            BlockKind, BlockSpec, Protocol, RpmClass, SourceKind, TriggerConfig,
        };
        use std::sync::Arc;

        let mut k = Kernel::new(2);
        for slot in 0..2 {
            let mut config = TriggerConfig::default();
            config.source.kind = SourceKind::Periodic;
            config.source.first_ms = Some(0);
            config.source.period_ms = Some(1);
            config.limits.max_fires = Some(100);
            config.limits.expires_at_us = Some(1_000_000);
            config.limits.budget.rpm_class = RpmClass::Reserved;
            config.inference.protocol = Protocol::Functions;
            config.input.blocks = vec![BlockSpec {
                kind: BlockKind::Text,
                text: "ask".into(),
                ..Default::default()
            }];
            k.register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
                .expect("periodic trigger registers");
        }

        let (runner, stop) = Resident::start(Harness::new(k), 1, |_, _, _| {
            std::thread::sleep(Duration::from_millis(100));
            Err("offline test provider".to_owned())
        });
        let stopper = stop.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            stopper.stop();
        });
        let mut harness = runner.run_inner(|_| {});
        thread.join().unwrap();
        assert!(
            harness.kernel_mut().take_tick_events().is_empty(),
            "Resident must drain observations it has no consumer for"
        );
    }
}
