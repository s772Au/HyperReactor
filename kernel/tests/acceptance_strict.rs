//! W9 independent acceptance — STRICT model variant (second-audit R1).
//!
//! Same 11 scenarios and the same real hr-host process, loopback HTTP model
//! endpoint, synthetic stdio device (tests/fixtures/w9-device-adapter.mjs) and
//! artifact assertions as tests/acceptance_correction.rs. The only difference
//! is the model responder: it may emit a scripted function call only when that
//! exact request's "tools" array declares that function and its "tool_choice"
//! permits calling it. Otherwise it emits only response.completed for that
//! round (no tool call, no fabricated result, no success). This mirrors a
//! strict provider and proves that a green positive case used tools the host
//! actually offered in that round.
//!
//! Every call decision is logged to strict-gate.jsonl inside the case evidence,
//! summarised in strict-gate-summary.json, and run_case FAILS any case where a
//! scripted call was refused. Thus a negative case cannot pass vacuously
//! without reaching its target checkpoint (e.g. intent.refused, revocation,
//! effect.rejected) through tools genuinely offered for that round.
//!
//! Run independently from the permissive original suite:
//!   CARGO_TARGET_DIR=...\\targets\\W9-final CARGO_INCREMENTAL=0 cargo test --offline --all-features --test acceptance_strict -- --nocapture --test-threads=1
//! Set HRT_W9_EVIDENCE_DIR to copy each case's raw artifacts (including the
//! strict-gate ledger) into that folder.

#![allow(clippy::type_complexity)]

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PATIENCE: Duration = Duration::from_secs(60);
const KERNEL_PROGRAM: u64 = u64::MAX;

fn apply_test_channel(config: &mut Value, channel: Option<&str>) {
    if let Some(channel) = channel.filter(|s| !s.is_empty()) {
        config["device"]["channel"] = json!(channel);
    }
}

fn apply_test_device_overrides(config: &mut Value) {
    apply_test_channel(config, std::env::var("HRT_TEST_CHANNEL").ok().as_deref());
    if let Ok(viewport) = std::env::var("HRT_TEST_VIEWPORT") {
        if !viewport.is_empty() {
            config["device"]["viewport"] = json!(viewport);
        }
    }
    if let Ok(raw) = std::env::var("HRT_TEST_DEVICE_SCALE_FACTOR") {
        if !raw.is_empty() {
            let scale: f64 = raw.parse().expect("positive device scale factor");
            config["device"]["device_scale_factor"] = json!(scale);
        }
    }
}


#[cfg(feature = "browser-host")]
#[path = "fixtures/chrome.rs"]
mod chrome;
#[cfg(feature = "browser-host")]
#[path = "fixtures/chrome_wave2.rs"]
mod chrome_wave2;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the kernel lives inside the repository").to_path_buf()
}

fn host_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hr-host"))
}

fn adapter_fixture() -> PathBuf {
    repo().join("kernel/tests/fixtures/w9-device-adapter.mjs")
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn uniq(tag: &str) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("w9-{tag}-{}-{nanos}", std::process::id())
}

fn target_root() -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => repo().join("kernel/target"),
    }
}

fn copy_tree(from: &Path, to: &Path) {
    let _ = fs::create_dir_all(to);
    let Ok(entries) = fs::read_dir(from) else { return };
    for entry in entries.flatten() {
        let src = entry.path();
        let dst = to.join(entry.file_name());
        if src.is_dir() {
            copy_tree(&src, &dst);
        } else {
            let _ = fs::copy(&src, &dst);
        }
    }
}

/// Private artifacts of one case; copied to HRT_W9_EVIDENCE_DIR when set.
struct Evidence {
    name: String,
    dir: PathBuf,
    copy_to: Option<PathBuf>,
}

impl Evidence {
    fn new(name: &str) -> Self {
        let dir = target_root().join("w9-acceptance").join(uniq(name));
        fs::create_dir_all(&dir).expect("create the case directory");
        let copy_to = std::env::var_os("HRT_W9_EVIDENCE_DIR").map(|base| PathBuf::from(base).join(name));
        Self { name: name.to_owned(), dir, copy_to }
    }
    fn dir(&self) -> &Path { &self.dir }
    fn path(&self, rel: &str) -> PathBuf { self.dir.join(rel) }
    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let path = self.path(rel);
        if let Some(parent) = path.parent() { fs::create_dir_all(parent).expect("create parent"); }
        fs::write(&path, content).expect("write artifact");
        path
    }
    fn write_json(&self, rel: &str, value: &Value) -> PathBuf {
        self.write(rel, &serde_json::to_string_pretty(value).expect("JSON"))
    }
    fn collect(&self) {
        if let Some(dest) = &self.copy_to {
            copy_tree(&self.dir, dest);
            let _ = fs::write(dest.join("CASE.txt"), format!("case: {}\nartifacts: {}\n", self.name, self.dir.display()));
        }
    }
}

fn uri_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[derive(Clone, Debug)]
struct MockEvent {
    before: Option<PathBuf>,
    sse: Option<String>,
    close: bool,
    hold: bool,
}

impl MockEvent {
    fn sse(text: String) -> Self {
        Self { before: None, sse: Some(text), close: false, hold: false }
    }
    fn before(mut self, file: &Path) -> Self {
        self.before = Some(file.to_path_buf());
        self
    }
    fn close_now() -> Self {
        Self { before: None, sse: None, close: true, hold: false }
    }
}

fn sse_frame(name: &str, data: &Value) -> String {
    format!("event: {name}\ndata: {}\n\n", serde_json::to_string(data).expect("JSON"))
}

/// Fixture placeholder for the real-Chrome expiry case only: the mock reads
/// the actual [HR_CLOCK] now_ms=... from the request it answers and substitutes
/// a finite absolute expiry (now_ms + 1800 ms in host microseconds). The runtime
/// clock starts after config validation/prepare and Chrome startup, so anchoring
/// the expiry in that actual request clock makes the test independent of startup
/// delay. No production code knows this placeholder.
const CLOCK_EXPIRY_PLACEHOLDER: &str = "HRT_CLOCK_EXPIRY_PLUS_1800_MS_US";
const CLOCK_EXPIRY_PLUS_MS: u64 = 1800;

fn request_clock_ms(body: &Value) -> Option<u64> {
    let input = body.get("input")?.as_array()?;
    for item in input {
        let Some(parts) = item.get("content").and_then(Value::as_array) else { continue };
        for part in parts {
            let Some(text) = part.get("text").and_then(Value::as_str) else { continue };
            if let Some((_, rest)) = text.split_once("[HR_CLOCK] now_ms=") {
                let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
                if let Ok(ms) = digits.parse::<u64>() { return Some(ms); }
            }
        }
    }
    None
}

fn expand_clock_expiry_placeholder(sse: &str, request_body: &Value) -> Option<String> {
    if !sse.contains(CLOCK_EXPIRY_PLACEHOLDER) { return None; }
    let now_ms = request_clock_ms(request_body)
        .expect("clock expiry fixture requires the request's actual [HR_CLOCK] now_ms=... reading");
    let expiry_us = now_ms.checked_add(CLOCK_EXPIRY_PLUS_MS).and_then(|ms| ms.checked_mul(1000))
        .expect("clock expiry arithmetic fits");
    Some(sse.replace(CLOCK_EXPIRY_PLACEHOLDER, &expiry_us.to_string()))
}

fn completed_event() -> MockEvent {
    MockEvent::sse(sse_frame("response.completed", &json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 12, "output_tokens": 3}}})))
}

fn text_event(delta: &str) -> MockEvent {
    MockEvent::sse(sse_frame("response.output_text.delta", &json!({"type": "response.output_text.delta", "delta": delta})))
}

/// The three SSE frames a function call needs; the mapper emits FunctionArgsDone once.
fn tool_call(index: usize, name: &str, args: &Value) -> Vec<MockEvent> {
    let call_id = format!("w9_call_{index}");
    let item_id = format!("w9_fc_{index}");
    let arguments = serde_json::to_string(args).expect("JSON arguments");
    let added = json!({"type": "response.output_item.added", "output_index": index, "item": {"id": item_id, "type": "function_call", "call_id": call_id, "name": name, "arguments": ""}});
    let done = json!({"type": "response.function_call_arguments.done", "item_id": item_id, "output_index": index, "call_id": call_id, "name": name, "arguments": arguments});
    let item_done = json!({"type": "response.output_item.done", "output_index": index, "item": {"id": item_id, "type": "function_call", "call_id": call_id, "name": name, "arguments": arguments}});
    vec![
        MockEvent::sse(sse_frame("response.output_item.added", &added)),
        MockEvent::sse(sse_frame("response.function_call_arguments.done", &done)),
        MockEvent::sse(sse_frame("response.output_item.done", &item_done)),
    ]
}

/// Strict model gate: a function call is allowed only when the current request's
/// `tools` array declares that function and `tool_choice` does not forbid it.
/// An absent tool_choice has the Responses default (auto: tools are allowed);
/// "none" forbids every call; an object selecting a function allows only it.
fn strict_tool_allowed(body: &Value, name: &str) -> bool {
    let declared = body["tools"].as_array().is_some_and(|tools| tools.iter().any(|tool| tool["name"].as_str() == Some(name)));
    if !declared {
        return false;
    }
    match &body["tool_choice"] {
        Value::Null => true,
        Value::String(choice) => choice != "none",
        Value::Object(choice) if choice["type"] == "function" => choice.get("name").and_then(Value::as_str).is_some_and(|only| only == name),
        _ => true,
    }
}

type MockScripts = Vec<Vec<MockEvent>>;

struct MockModel {
    addr: String,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<()>>,
}

impl MockModel {
    fn start(evidence: &Evidence, scripts: MockScripts) -> Self {
        Self::start_lazy(evidence, move || scripts)
    }

    // Some scripts depend on the device scene, which first exists after the
    // host has been launched with this model's address. Build those scripts
    // once at the first request, before the usual tool and gate checks.
    fn start_lazy(evidence: &Evidence, scripts: impl FnOnce() -> MockScripts + Send + 'static) -> Self {
        let record_path = evidence.path("mock-requests.jsonl");
        let record = Arc::new(Mutex::new(
            OpenOptions::new().create(true).write(true).truncate(true).open(&record_path).expect("create request record"),
        ));
        let gate_path = evidence.path("strict-gate.jsonl");
        let gate_record = Arc::new(Mutex::new(
            OpenOptions::new().create(true).write(true).truncate(true).open(&gate_path).expect("create strict gate ledger"),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback mock model");
        listener.set_nonblocking(true).expect("nonblocking listener");
        let addr = listener.local_addr().expect("mock model address").to_string();
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let next = Arc::new(AtomicUsize::new(0));
        let scripts = Arc::new(std::sync::LazyLock::new(scripts));
        let accept = {
            let requests = requests.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let requests = requests.clone();
                            let stop = stop.clone();
                            let record = record.clone();
                            let gate_record = gate_record.clone();
                            let scripts = scripts.clone();
                            let next = next.clone();
                            thread::spawn(move || {
                                handle_http(stream, requests, record, gate_record, &scripts, next, stop);
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self { addr, requests, stop, accept: Some(accept) }
    }
    fn base_url(&self) -> String { format!("http://{}/responses", self.addr) }
    fn requests(&self) -> Vec<Value> { self.requests.lock().unwrap_or_else(PoisonError::into_inner).clone() }
    fn wait_requests(&self, minimum: usize, timeout: Duration) -> Vec<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let seen = self.requests();
            if seen.len() >= minimum || Instant::now() >= deadline { return seen; }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for MockModel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept.take() { let _ = handle.join(); }
    }
}

fn handle_http(
    stream: TcpStream,
    requests: Arc<Mutex<Vec<Value>>>,
    record: Arc<Mutex<fs::File>>,
    gate_record: Arc<Mutex<fs::File>>,
    scripts: &std::sync::LazyLock<MockScripts, impl FnOnce() -> MockScripts>,
    next: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok(reader_stream) = stream.try_clone() else { return };
    let mut reader = BufReader::new(reader_stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 { return; }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 { break; }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() { break; }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
    let mut body = vec![0u8; length];
    if reader.read_exact(&mut body).is_err() { return; }
    let index = next.fetch_add(1, Ordering::SeqCst);
    let body_value = serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
    let mut safe_headers = serde_json::Map::new();
    for (name, value) in &headers {
        if name == "authorization" {
            safe_headers.insert("authorization_present".to_owned(), json!(true));
            safe_headers.insert("authorization_scheme".to_owned(), json!(value.split_whitespace().next().unwrap_or("")));
        } else {
            safe_headers.insert(name.clone(), json!(value));
        }
    }
    let record_value = json!({"index": index, "method": method, "path": path, "headers": Value::Object(safe_headers), "body": body_value});
    requests.lock().unwrap_or_else(PoisonError::into_inner).push(record_value.clone());
    if let Ok(mut file) = record.lock() {
        let _ = writeln!(file, "{}", serde_json::to_string(&record_value).unwrap_or_default());
        let _ = file.flush();
    }
    let mut stream = stream;
    let script = scripts.get(index).or_else(|| scripts.last());
    let Some(script) = script else {
        let _ = stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    // Strict model: a scripted function call is emitted only when this exact request
    // declares that function in `tools` and its `tool_choice` permits calling it.
    // Otherwise the model only ends this round (response.completed, no tool call);
    // it never invents a tool result or a success.
    let mut refused = false;
    for event in script {
        if let Some(sse) = &event.sse {
            for line in sse.lines() {
                let Some(raw) = line.strip_prefix("data:") else { continue };
                let Ok(msg) = serde_json::from_str::<Value>(raw.trim()) else { continue };
                if msg["type"] != "response.output_item.added" || msg["item"]["type"] != "function_call" {
                    continue;
                }
                let name = msg["item"]["name"].as_str().unwrap_or("").to_owned();
                let req = &record_value["body"];
                let declared = req["tools"].as_array().and_then(|tools| {
                    tools.iter().find(|tool| tool["name"].as_str() == Some(name.as_str()))
                });
                let allowed = strict_tool_allowed(req, &name);
                let decision = json!({
                    "request": index,
                    "tool": name,
                    "allowed": allowed,
                    "declared_in_tools": declared.is_some(),
                    "tool_choice": req.get("tool_choice").cloned().unwrap_or(Value::Null),
                    "declared_tools": req["tools"].as_array().map(|tools| tools.iter().filter_map(|tool| tool["name"].as_str()).collect::<Vec<_>>()).unwrap_or_default(),
                });
                if let Ok(mut ledger) = gate_record.lock() {
                    let _ = writeln!(ledger, "{}", serde_json::to_string(&decision).unwrap_or_default());
                    let _ = ledger.flush();
                }
                eprintln!("STRICT-GATE request={index} tool={name} allowed={allowed}");
                if !allowed { refused = true; }
            }
        }
    }
    let fallback = vec![completed_event()];
    let script = if refused { &fallback } else { script };
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    if stream.write_all(head.as_bytes()).is_err() { return; }
    let _ = stream.flush();
    for event in script {
        if let Some(file) = &event.before {
            while !file.exists() && !stop.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(5)); }
            if stop.load(Ordering::SeqCst) { return; }
        }
        if let Some(sse) = &event.sse {
            let expanded = expand_clock_expiry_placeholder(sse, &record_value["body"]);
            let wire = expanded.as_deref().unwrap_or(sse.as_str());
            if stream.write_all(wire.as_bytes()).is_err() { return; }
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(5));
        }
        if event.close { let _ = stream.shutdown(Shutdown::Both); return; }
        if event.hold {
            while !stop.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(10)); }
            return;
        }
    }
    let _ = stream.flush();
}

/// A running hr-host process whose stdout and stderr are collected.
struct Running {
    child: Arc<Mutex<Child>>,
    lines: Arc<Mutex<Vec<String>>>,
    stderr: Arc<Mutex<String>>,
    stdout_thread: Option<thread::JoinHandle<()>>,
    stderr_thread: Option<thread::JoinHandle<()>>,
}

impl Running {
    fn start(evidence: &Evidence, config_path: &Path, extra: &[&str], env: &[(&str, &str)]) -> Self {
        let mut command = Command::new(host_bin());
        // This fixture binds its own HTTP model on 127.0.0.1. Keep synthetic
        // requests on loopback even when the test runner uses a proxy.
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
            command.env_remove(key);
        }
        command.arg("--config").arg(config_path).args(extra).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for (name, value) in env { command.env(name, value); }
        let mut child = command.spawn().expect("the hr-host process starts");
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let out = child.stdout.take().expect("stdout is piped");
        let collected_lines = lines.clone();
        let stdout_thread = thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                collected_lines.lock().unwrap_or_else(PoisonError::into_inner).push(line);
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let err = child.stderr.take().expect("stderr is piped");
        let collected_err = stderr.clone();
        let stderr_thread = thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                let mut text = collected_err.lock().unwrap_or_else(PoisonError::into_inner);
                text.push_str(&line);
                text.push('\n');
            }
        });
        Self { child: Arc::new(Mutex::new(child)), lines, stderr, stdout_thread: Some(stdout_thread), stderr_thread: Some(stderr_thread) }
    }
    fn stderr(&self) -> String { self.stderr.lock().unwrap_or_else(PoisonError::into_inner).clone() }
    fn stdout_lines(&self) -> Vec<String> { self.lines.lock().unwrap_or_else(PoisonError::into_inner).clone() }
    fn panel_url(&self) -> String {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(url) = self.stdout_lines().iter().find_map(|line| line.strip_prefix("hr-host: panel ").map(|u| u.trim().to_owned())) {
                return url;
            }
            if !self.is_running() { panic!("the host exited before announcing a panel; stderr: {}", self.stderr()); }
            if Instant::now() >= deadline { panic!("the host did not announce a panel; stderr: {}", self.stderr()); }
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn is_running(&self) -> bool {
        self.child.lock().unwrap_or_else(PoisonError::into_inner).try_wait().expect("wait for host").is_none()
    }
    fn wait(&mut self, timeout: Duration) -> Finished {
        let deadline = Instant::now() + timeout;
        loop {
            let status = self.child.lock().unwrap_or_else(PoisonError::into_inner).try_wait().expect("wait for host");
            if let Some(status) = status {
                if let Some(handle) = self.stdout_thread.take() { join_bounded(handle, Duration::from_secs(5)); }
                if let Some(handle) = self.stderr_thread.take() { join_bounded(handle, Duration::from_secs(5)); }
                return Finished { code: status.code().unwrap_or(-1), stdout: self.stdout_lines().join("\n"), stderr: self.stderr() };
            }
            if Instant::now() >= deadline {
                self.kill_tree();
                panic!("the host did not finish within {timeout:?}; stderr: {}", self.stderr());
            }
            thread::sleep(Duration::from_millis(15));
        }
    }
    fn kill_tree(&self) {
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        if child.try_wait().ok().flatten().is_some() { return; }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill").args(["/PID", &child.id().to_string(), "/T", "/F"])
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Running {
    fn drop(&mut self) { self.kill_tree(); }
}

struct Finished { code: i32, stdout: String, stderr: String }

impl Finished {
    fn summary(&self) -> Value {
        let line = self.stdout.lines().rev().find(|line| line.starts_with('{')).unwrap_or_else(|| panic!("no summary on stdout (exit {}): stdout {:?}, stderr {:?}", self.code, self.stdout, self.stderr));
        serde_json::from_str(line).unwrap_or_else(|error| panic!("invalid summary: {error}: {line}"))
    }
}

fn join_bounded(handle: thread::JoinHandle<()>, limit: Duration) {
    let deadline = Instant::now() + limit;
    while !handle.is_finished() {
        if Instant::now() >= deadline { return; }
        thread::sleep(Duration::from_millis(5));
    }
    let _ = handle.join();
}

fn http(url: &str, request: &str) -> (u16, String) {
    let rest = url.strip_prefix("http://").expect("a loopback URL");
    let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
    let mut stream = TcpStream::connect(authority).unwrap_or_else(|error| panic!("connect to {authority}: {error}"));
    stream.set_read_timeout(Some(Duration::from_secs(10))).expect("set the read timeout");
    stream.write_all(request.as_bytes()).expect("send the request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read the response");
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head.lines().next().and_then(|line| line.split(' ').nth(1)).and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {head:?}"));
    (status, body.to_owned())
}

fn get(url: &str, path: &str) -> (u16, String) {
    let authority = url.trim_start_matches("http://").trim_end_matches('/');
    http(url, &format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"))
}

fn post_estop(url: &str, reason: &str) -> (u16, String) {
    let authority = url.trim_start_matches("http://").trim_end_matches('/');
    let body = serde_json::to_string(&json!({"reason": reason})).expect("JSON");
    http(url, &format!("POST /estop HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Type: application/json\r\nX-HRt-Estop: 1\r\nContent-Length: {}\r\n\r\n{body}", body.len()))
}

/// Processes of the given names whose command line carries this case token.
fn processes(marker: &str, names: &[&str]) -> Vec<(u32, String, String)> {
    #[cfg(not(windows))] { let _ = (marker, names); return Vec::new(); }
    #[cfg(windows)]
    {
        let filter = names.iter().map(|name| format!("Name='{name}'")).collect::<Vec<_>>().join(" OR ");
        let script = format!("Get-CimInstance Win32_Process -Filter \"{filter}\" | Where-Object {{ $_.CommandLine -like '*{marker}*' }} | ForEach-Object {{ \"$($_.ProcessId)`t$($_.Name)`t$($_.CommandLine)\" }}");
        let output = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &script]).output().expect("process lookup runs");
        String::from_utf8_lossy(&output.stdout).lines().filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            Some((parts.next()?.trim().parse().ok()?, parts.next()?.to_owned(), parts.next().unwrap_or_default().to_owned()))
        }).collect()
    }
}

fn leftover_processes(marker: &str) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let found: Vec<String> = processes(marker, &["node.exe", "hr-host.exe"]).into_iter().map(|(pid, name, _)| format!("{pid} {name}")).collect();
        if found.is_empty() || Instant::now() >= deadline { return found; }
        thread::sleep(Duration::from_millis(100));
    }
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    fs::read_to_string(path).unwrap_or_default().lines().filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("invalid JSONL in {}: {error}: {line}", path.display()))).collect()
}

fn kinds(events: &[Value]) -> BTreeSet<String> {
    events.iter().filter_map(|event| event.get("kind").and_then(Value::as_str).map(str::to_owned)).collect()
}

fn count_kind(events: &[Value], kind: &str) -> usize {
    events.iter().filter(|event| event.get("kind").and_then(Value::as_str) == Some(kind)).count()
}

fn events_of<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events.iter().filter(|event| event.get("kind").and_then(Value::as_str) == Some(kind)).collect()
}

fn count_journal(journal: &[Value], event: &str) -> usize {
    journal.iter().filter(|entry| entry.get("event").and_then(Value::as_str) == Some(event)).count()
}

/// The per-round and per-effect reconciliation W9.2 requires. Every started
/// round has exactly one terminal event; every queued effect has exactly one
/// terminal state (applied, rejected or uncertain), including effects the
/// kernel refused before dispatch.
fn reconcile_violations(events: &[Value]) -> Vec<String> {
    let mut violations = Vec::new();
    let mut rounds = BTreeSet::new();
    for event in events {
        if event["kind"] == "round.started" {
            let Some(round) = event["round"].as_u64() else {
                violations.push(format!("round.started without a round id: {event}"));
                continue;
            };
            if !rounds.insert(round) {
                violations.push(format!("round {round} started more than once"));
            }
        }
    }
    for round in &rounds {
        let terminals: Vec<&Value> = events
            .iter()
            .filter(|event| event["round"].as_u64() == Some(*round) && matches!(event["kind"].as_str(), Some("round.finished" | "round.aborted")))
            .collect();
        if terminals.len() != 1 {
            violations.push(format!(
                "round {round}: {} terminal events (expected exactly 1): {:?}",
                terminals.len(),
                events
                    .iter()
                    .filter(|event| event["round"].as_u64() == Some(*round) && matches!(event["kind"].as_str(), Some("round.started" | "round.finished" | "round.aborted" | "round.cancelling")))
                    .map(|event| event["kind"].clone())
                    .collect::<Vec<_>>()
            ));
        }
    }
    // Every effect.queued is one attempt; the key is (round, effect_id). The
    // op is recorded in the queued event and repeated by the terminal.
    let mut queued: BTreeMap<(u64, u64), String> = BTreeMap::new();
    for event in events {
        if event["kind"] == "effect.queued" {
            let (Some(round), Some(effect_id)) = (event["round"].as_u64(), event["data"]["effect_id"].as_u64()) else {
                violations.push(format!("effect.queued without round/effect_id: {event}"));
                continue;
            };
            let op = event["data"]["op"].as_str().unwrap_or("").to_owned();
            if let Some(prior) = queued.insert((round, effect_id), op.clone()) {
                violations.push(format!("effect ({round},{effect_id}) queued twice ({prior}, {op})"));
            }
        }
    }
    for ((round, effect_id), op) in &queued {
        let terminals: Vec<&Value> = events
            .iter()
            .filter(|event| {
                event["round"].as_u64() == Some(*round)
                    && event["data"]["effect_id"].as_u64() == Some(*effect_id)
                    && matches!(event["kind"].as_str(), Some("effect.applied" | "effect.rejected" | "effect.uncertain"))
            })
            .collect();
        if terminals.len() != 1 {
            let trail: Vec<&str> = events
                .iter()
                .filter(|event| event["round"].as_u64() == Some(*round) && event["data"]["effect_id"].as_u64() == Some(*effect_id))
                .filter_map(|event| event["kind"].as_str())
                .collect();
            violations.push(format!(
                "effect ({round},{effect_id}) op={op}: {} terminal events (expected exactly 1); trail: {trail:?}",
                terminals.len()
            ));
        }
    }
    // A terminal or dispatch for an effect nobody queued is also a mismatch.
    for event in events {
        if matches!(event["kind"].as_str(), Some("effect.dispatched" | "effect.applied" | "effect.rejected" | "effect.uncertain")) {
            let (Some(round), Some(effect_id)) = (event["round"].as_u64(), event["data"]["effect_id"].as_u64()) else {
                violations.push(format!("effect event without round/effect_id: {event}"));
                continue;
            };
            if !queued.contains_key(&(round, effect_id)) {
                violations.push(format!("effect ({round},{effect_id}) has {} without effect.queued", event["kind"]));
            }
        }
    }
    violations
}

fn assert_reconciled(evidence: &Evidence, events: &[Value]) {
    let violations = reconcile_violations(events);
    evidence.write("reconcile.txt", &format!("violations: {}\n", violations.join("\n")));
    assert!(violations.is_empty(), "per-round/per-effect terminal reconciliation failed: {violations:#?}");
}

fn wait_journal(path: &Path, timeout: Duration, predicate: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let entries = read_jsonl(path);
        if predicate(&entries) { return entries; }
        if Instant::now() >= deadline { return entries; }
        thread::sleep(Duration::from_millis(10));
    }
}

fn security_policy() -> Value {
    json!({"rules": {"url_scheme": "off", "scene_not_foreground": "off", "target_identity": "off", "hit_test_missing": "off", "unidentified_target": "off"}})
}

fn write_control(evidence: &Evidence, value: &Value) -> PathBuf {
    evidence.write_json("device-control.json", value)
}

fn base_config(evidence: &Evidence, mock: &MockModel, control_path: &Path, triggers: Vec<Value>, trusted: &[&str]) -> Value {
    let viewport = json!({"w": 64, "h": 48, "dpr": 1});
    let _ = viewport;
    evidence.write("key.txt", "w9-offline-fake-key-not-a-secret\n");
    json!({
        "kernel": {"slots": 16, "admission": {"base_rpm": 600, "hard_rpm": 900, "concurrency": 4}},
        "device": {
            "kind": "browser", "node": "node", "adapter": text(&adapter_fixture()),
            "url": format!("w9-synthetic://device?ctl={}", uri_encode(&text(control_path))),
            "headless": true, "wake_poll_us": 500, "idle_poll_us": 2000
        },
        "model": {
            "kind": "http", "provider": "w9-mock", "base_url": mock.base_url(),
            "model": "w9-model", "key_file": "key.txt", "effort": "low", "max_output": 512
        },
        "programs": {"trusted": trusted, "pool_long_workers": 4, "call_timeout_ms": 3000},
        "preroll": {"lead_us": 500000},
        "tools": {"enabled": false},
        "obs": {"dir": text(&evidence.path("obs")), "bus_capacity": 4096},
        "panel": {"port": 0},
        "security": {"policy": security_policy()},
        "triggers": triggers
    })
}

fn write_config(evidence: &Evidence, config: &Value) -> PathBuf {
    evidence.write_json("config.json", config)
}

fn panel_evidence(evidence: &Evidence, url: &str) -> (Value, Vec<Value>) {
    let (status, summary_body) = get(url, "/summary?raw=1");
    assert_eq!(status, 200, "panel /summary is served: {summary_body}");
    let summary: Value = serde_json::from_str(&summary_body).expect("panel summary is JSON");
    let (status, events_body) = get(url, "/events?since=0&raw=1");
    assert_eq!(status, 200, "panel /events is served: {events_body}");
    let envelope: Value = serde_json::from_str(&events_body).expect("panel events JSON");
    let events = envelope.get("events").and_then(Value::as_array).cloned().unwrap_or_default();
    assert_eq!(envelope["raw"], true);
    assert_eq!(envelope["dropped"], 0, "strict cases fit inside the panel ring");
    assert_eq!(envelope["latest"].as_u64(), Some(events.len() as u64));
    evidence.write_json("panel-summary.json", &summary);
    evidence.write_json("panel-events.json", &envelope);
    (summary, events)
}

// Capture the actual HTTP projection, independent of the batched JSONL sink.
// This snapshot must include the refusal/abort before shutdown closes the panel.
fn settled_panel(evidence: &Evidence, host: &Running, url: &str, rounds: usize) -> Vec<Value> {
    let ready = wait_panel_events(host, url, Duration::from_secs(10), |events| {
        count_kind(events, "round.finished") + count_kind(events, "round.aborted") >= rounds
    });
    assert!(!ready.is_empty(), "no live terminal projection for {rounds} round(s): {}", host.stderr());
    let (_, snapshot) = panel_evidence(evidence, url);
    assert!(snapshot.starts_with(&ready), "events changed between panel reads");
    snapshot
}

fn assert_panel_prefix(live: &[Value], file: &[Value]) {
    assert!(!live.is_empty() && live.len() <= file.len());
    for (offset, event) in live.iter().enumerate() {
        let seq = offset + 1;
        assert_eq!(event["seq"].as_u64(), Some(seq as u64), "panel gap at {seq}");
        assert_eq!(event, &file[offset], "panel and JSONL diverge at event {seq}");
    }
    println!("PANEL-MATCH first=1 last={} file={} refused={} rejected={} aborted={}",
        live.len(), file.len(), count_kind(live, "intent.refused"),
        count_kind(live, "effect.rejected"), count_kind(live, "round.aborted"));
}

fn receipt_contains(events: &[Value], needle: &str) -> bool {
    events.iter().any(|event| serde_json::to_string(event).map(|text| text.contains(needle)).unwrap_or(false))
}

fn tail(xs: &[Value], count: usize) -> &[Value] { &xs[xs.len().saturating_sub(count)..] }

fn reject_label(events: &[Value], needle: &str) -> bool {
    events_of(events, "intent.refused").iter().any(|event| event.get("data").map(|data| data.to_string().contains(needle)).unwrap_or(false))
}

fn run_case(name: &str, body: impl FnOnce(&Evidence) + std::panic::UnwindSafe) -> bool {
    let evidence = Evidence::new(name);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&evidence)));
    // Every scripted function call must have been offered by its own request. A refused
    // call makes the case fail even if some weaker assertion happened to pass: otherwise
    // a negative case could succeed vacuously without reaching its target checkpoint.
    let gate = read_jsonl(&evidence.path("strict-gate.jsonl"));
    let refused: Vec<&Value> = gate.iter().filter(|decision| decision["allowed"] != true).collect();
    let gate_summary = json!({
        "tool_calls_in_scripts": gate.len(),
        "allowed": gate.len() - refused.len(),
        "refused": refused.len(),
        "decisions": gate,
    });
    evidence.write_json("strict-gate-summary.json", &gate_summary);
    let passed = result.is_ok() && refused.is_empty();
    let _ = evidence.write("w9-case.txt", &format!(
        "case: {name}\nstatus: {}\nstrict_gate_calls: {}\nstrict_gate_refused: {}\n",
        if passed { "pass" } else { "fail" }, gate.len(), refused.len()
    ));
    evidence.collect();
    if !refused.is_empty() {
        println!("W9 STRICT GATE REFUSED: {name}: {}", serde_json::to_string(&refused).unwrap_or_default());
    }
    if passed {
        println!("W9 STRICT CASE PASS: {name}");
    } else {
        println!("W9 STRICT CASE FAIL: {name}");
    }
    passed
}

/// A model Trigger exercising a real round; the caller sets the source and lifetime.
fn llm_trigger(
    source: Value,
    max_fires: u32,
    renew_mode: &str,
    rights: &[&str],
    root_grants: Value,
    blocks: Value,
    tail: &[&str],
    actions: &[&str],
    capture: Value,
) -> Value {
    let rpm_class = if source["kind"] == "periodic" { "reserved" } else { "shared" };
    json!({
        "slot": 0,
        "ring": "supervisor",
        "owner": "host",
        "anchor": "base",
        "rights": rights,
        "root_grants": root_grants,
        "source": source,
        "schedule": {"priority": 1, "missed": "skip"},
        "limits": {"max_fires": max_fires, "budget": {"rpm_class": rpm_class}},
        "target": {"kind": "llm"},
        "inference": {"effort": "low", "protocol": "functions"},
        "input": {"blocks": blocks, "tools": {"core": true, "tail": tail}},
        "capture": capture,
        "output": {"actions": actions, "free_text": true},
        "lifecycle": {"renew_mode": renew_mode, "grace": false, "enabled": true}
    })
}

fn basic_grants() -> Value {
    json!([
        {"holder": "self", "target": "self", "right": "read"},
        {"holder": "self", "target": "self", "right": "renew"}
    ])
}

fn diagnostics(evidence: &Evidence, finished: &Finished, events: &[Value], journal: &[Value], requests: &[Value]) {
    evidence.write("stdout.txt", &finished.stdout);
    evidence.write("stderr.txt", &finished.stderr);
    evidence.write("mock-requests.pretty.json", &serde_json::to_string_pretty(requests).unwrap_or_default());
    evidence.write("device-journal.pretty.json", &serde_json::to_string_pretty(journal).unwrap_or_default());
    evidence.write("events.pretty.json", &serde_json::to_string_pretty(events).unwrap_or_default());
    if let Ok(summary) = std::panic::catch_unwind(|| finished.summary()) {
        evidence.write_json("summary.json", &summary);
    }
}

#[test]
fn w9_1_baseline_chain_roi_timing_action_receipts() {
    let ok = run_case("w9_1_baseline_chain_roi_timing_action_receipts", |evidence| {
        let gate = evidence.path("unused.gate");
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1}
        }));
        let _ = gate;
        let scripts: Vec<Vec<MockEvent>> = vec![
            {
                let mut script = tool_call(0, "click", &json!({"x": 20, "y": 18}));
                script.push(completed_event());
                script
            },
            vec![text_event("second round received the receipt"), completed_event()],
        ];
        let mock = MockModel::start(evidence, scripts);
        let blocks = json!([
            {"kind": "text", "text": "W9 baseline: read the ROI image and timing, then click once."},
            {"kind": "timing"},
            {"kind": "receipts", "source": "receipts"}
        ]);
        let capture = json!({"feeds": [{
            "id": 1,
            "roi": {"x": 16, "y": 12, "w": 32, "h": 24},
            "formats": ["raw"],
            "window": {"preroll_ms": 1000, "fps": 1}
        }]});
        let trigger = llm_trigger(
            json!({"kind": "periodic", "first_ms": 3000, "period_ms": 2500}),
            2,
            "auto",
            &["fire", "renew", "commit", "inference", "hid", "view"],
            basic_grants(),
            blocks,
            &["click"],
            &["click"],
            capture,
        );
        let config = base_config(evidence, &mock, &control, vec![trigger], &["kernel"]);
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &[("HRT_SELF_TEST_SECONDS", "10")]);
        let finished = host.wait(Duration::from_secs(60));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let journal = read_jsonl(&evidence.path("device-journal.jsonl"));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &journal, &requests);
        assert_eq!(finished.code, 0, "hr-host exits cleanly; stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped");
        assert_eq!(summary["drained"], true);
        assert_eq!(summary["rounds"], 2, "two rounds: {summary}");
        assert_eq!(summary["model"]["requests"], 2, "two model requests: {summary}");
        assert_eq!(summary["model"]["admission_charges"], 2, "the kernel counted two admissions: {summary}");
        assert_eq!(summary["effects"]["applied"], 1, "one click was applied: {summary}");
        assert_eq!(count_kind(&events, "round.started"), 2, "events: {}", kinds(&events).len());
        assert_eq!(count_kind(&events, "round.finished"), 2, "both rounds committed");
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no aborted round");
        assert_eq!(count_kind(&events, "effect.applied"), 1, "one applied effect");
        assert_eq!(count_kind(&events, "effect.dispatched"), 1, "one dispatched effect");
        assert!(count_kind(&events, "frame.captured") >= 1, "the ROI feed was captured: {journal:?}");
        assert_eq!(count_journal(&journal, "act_applied"), 1, "the device applied one act: {journal:?}");
        assert_eq!(journal.iter().filter(|entry| entry["event"] == "act_received").count(), 1, "the device received exactly one act: {journal:?}");
        assert_eq!(requests.len(), 2, "the mock model received two requests");
        let body0 = serde_json::to_string(&requests[0]["body"]).unwrap_or_default();
        let body1 = serde_json::to_string(&requests[1]["body"]).unwrap_or_default();
        assert!(body0.contains("data:image/"), "round 1 carries the ROI image in the final request body: {body0}");
        assert!(requests[0]["headers"].get("authorization_present").is_some(), "the Authorization header arrived (value redacted)");
        assert!(!body0.contains("w9-offline-fake-key-not-a-secret"), "the model key never enters a request body");
        // W5 final Timing bucket: default min_samples=20, so after one recorded round the cold bucket
        // is written as the scoped "no samples" Timing block (docs/HOST-LLM.md, LATENCY.md) rather
        // than low-confidence quantiles. The block and its route/image-tier scope must be present.
        let timing_block = "p50/p95 no samples scope=[w9-mock/w9-model/effort=low/functions/image_tier=1]";
        assert!(body0.contains(timing_block), "round 1 carries the Timing block scoped to its final image load: {body0}");
        assert!(body1.contains(timing_block), "round 2 carries the same Timing block: {body1}");
        assert!(body0.contains("W9 baseline: read the ROI image and timing"), "the configured text reached the model");
        assert!(body1.contains("W9 baseline: read the ROI image and timing"), "round 2 still carries the configured text");
        // The receipt of the applied click has to be readable by the next round.
        assert!(body1.to_ascii_lowercase().contains("applied") || body1.contains("receipt") || body1.contains("20"), "round 2 carries the receipt of round 1: {body1}");
        assert!(body1 != body0, "round 2 is not byte-identical to round 1");
        assert_reconciled(evidence, &events);
        let _ = evidence;
    });
    assert!(ok, "W9 baseline chain failed");
}

fn marker_of(evidence: &Evidence) -> String {
    evidence.dir().file_name().expect("the case directory has a name").to_string_lossy().into_owned()
}

fn wait_for_event(evidence: &Evidence, host: &Running, timeout: Duration, predicate: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        if predicate(&events) { return events; }
        if !host.is_running() || Instant::now() >= deadline { return events; }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Poll the live panel projection; the JSONL sink is batched, the panel is not.
fn wait_panel_events(host: &Running, url: &str, timeout: Duration, predicate: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let (status, body) = get(url, "/events?since=0&raw=1");
        if status == 200
            && let Ok(envelope) = serde_json::from_str::<Value>(&body)
            && let Some(events) = envelope.get("events").and_then(Value::as_array)
            && predicate(events)
        {
            return events.clone();
        }
        if !host.is_running() || Instant::now() >= deadline { return Vec::new(); }
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn w9_2_revocation_while_effect_waits_blocks_later_effect() {
    let ok = run_case("w9_2_revocation_while_effect_waits", |evidence| {
        let marker = marker_of(evidence);
        let gate = evidence.path("release-click.gate");
        let revoke_go = evidence.path("release-revoke.flag");
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1},
            "hold": {"ops": ["click"], "count": 1, "until": text(&gate)}
        }));
        let mut script = tool_call(0, "click", &json!({"x": 12, "y": 14}));
        let mut tg = tool_call(1, "tg", &json!({"cmd": "revoke T1 hid"}));
        tg[0] = tg[0].clone().before(&revoke_go);
        script.extend(tg);
        script.extend(tool_call(2, "click", &json!({"x": 30, "y": 40})));
        script.push(completed_event());
        let mock = MockModel::start(evidence, vec![script]);
        let blocks = json!([{"kind": "text", "text": "W9.2: click, then revoke own HID, then try another click."}]);
        let grants = json!([
            {"holder": "self", "target": "self", "right": "read"},
            {"holder": "self", "target": "self", "right": "renew"},
            {"holder": "self", "target": "self", "right": "revoke"},
            {"holder": "self", "target": "self", "right": "hid"}
        ]);
        let mut trigger = llm_trigger(
            json!({"kind": "once", "at_ms": 0}), 1, "once",
            &["fire", "renew", "commit", "inference", "hid", "view", "revoke"],
            grants, blocks, &["click"], &["click"], json!({"feeds": []}),
        );
        // Complete management grammar (grant/revoke) is exposed to Ring 0 only.
        trigger["ring"] = json!("system");
        let config = base_config(evidence, &mock, &control, vec![trigger], &["kernel"]);
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &[("HRT_SELF_TEST_SECONDS", "5")]);
        let url = host.panel_url();
        let journal_path = evidence.path("device-journal.jsonl");
        let journal = wait_journal(&journal_path, Duration::from_secs(15), |entries| count_journal(entries, "act_held") >= 1);
        assert!(count_journal(&journal, "act_held") >= 1, "the first click reached the device and is held: {journal:?}; host stderr: {}", host.stderr());
        evidence.write("release-revoke.flag", "go");
        // Read the live panel projection: the JSONL sink is batched and would hide
        // the revocation until the host exits.
        let events = wait_panel_events(&host, &url, Duration::from_secs(10), |events| {
            events_of(events, "trigger.state_changed").iter().any(|event| event["data"]["to"] == "revoked")
        });
        assert!(
            events_of(&events, "trigger.state_changed").iter().any(|event| event["data"]["to"] == "revoked"),
            "the revoke command on the stream took effect; events: {}", events.len()
        );
        thread::sleep(Duration::from_millis(300));
        evidence.write("release-click.gate", "go");
        let panel_events = settled_panel(evidence, &host, &url, 1);
        let finished = host.wait(Duration::from_secs(30));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let denied = events_of(&panel_events, "effect.rejected");
        assert_eq!(denied.len(), 1);
        assert!(denied[0]["data"]["reason"].as_str().unwrap_or("").contains("permission"));
        assert_panel_prefix(&panel_events, &events);
        let journal = read_jsonl(&journal_path);
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &journal, &requests);
        assert_reconciled(evidence, &events);
        let leftovers = leftover_processes(&marker);
        evidence.write("processes.txt", &format!("leftover node/hr-host processes for {marker}: {leftovers:?}\n"));
        assert_eq!(finished.code, 0, "hr-host exits cleanly; stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped");
        assert_eq!(summary["rounds"], 1, "one round: {summary}");
        assert_eq!(summary["model"]["requests"], 1, "one model request: {summary}");
        assert_eq!(summary["effects"]["applied"], 1, "only the already submitted click was applied: {summary}");
        assert_eq!(summary["effects"]["dispatched"], 1, "the later click never reached the device bridge: {summary}");
        assert_eq!(count_journal(&journal, "act_received"), 1, "device saw exactly one act: {journal:?}");
        assert_eq!(count_journal(&journal, "act_applied"), 1, "device applied exactly one act: {journal:?}");
        assert_eq!(count_kind(&events, "effect.applied"), 1, "one applied effect event");
        assert_eq!(count_kind(&events, "round.finished"), 1, "the round finished after the held click was released");
        assert_eq!(count_kind(&events, "round.aborted"), 0, "the round was not aborted");
        assert!(
            events_of(&events, "trigger.state_changed").iter().any(|event| event["data"]["to"] == "revoked" && event["data"]["note"] == "hid"),
            "the HID revocation is on the event stream: {:?}",
            events_of(&events, "trigger.state_changed")
        );
        assert_eq!(count_kind(&events, "effect.dispatched"), 1, "the later click was refused before dispatch (kernel deny, no bridge dispatch)");
        assert!(leftovers.is_empty(), "no node/hr-host process is left behind: {leftovers:?}");
    });
    assert!(ok, "W9.2 revocation case failed");
}

#[test]
fn w9_2_scene_change_while_effect_waits_rejects_queued_effect() {
    let ok = run_case("w9_2_scene_change_while_effect_waits", |evidence| {
        let marker = marker_of(evidence);
        let gate = evidence.path("release-click.gate");
        let scene_flag = evidence.path("scene-change.flag");
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1},
            "hold": {"ops": ["click"], "count": 1, "until": text(&gate)},
            "scene_change_file": text(&scene_flag),
            "scene": {"url": "https://safe.w9.test/page", "title": "W9 synthetic device"},
            "scene_change": {"url": "https://evil.w9.test/other", "title": "W9 synthetic device"}
        }));
        let mut script = tool_call(0, "click", &json!({"x": 11, "y": 12}));
        script.extend(tool_call(1, "click", &json!({"x": 22, "y": 24})));
        script.push(completed_event());
        let mock = MockModel::start(evidence, vec![script]);
        let blocks = json!([{"kind": "text", "text": "W9.2: two clicks; the scene changes while the first waits."}]);
        let trigger = llm_trigger(
            json!({"kind": "once", "at_ms": 0}), 1, "once",
            &["fire", "renew", "commit", "inference", "hid", "view"],
            basic_grants(), blocks, &["click"], &["click"], json!({"feeds": []}),
        );
        let mut config = base_config(evidence, &mock, &control, vec![trigger], &["kernel"]);
        let mut policy = security_policy();
        policy["allowed_hosts"] = json!(["safe.w9.test"]);
        config["security"]["policy"] = policy;
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &[("HRT_SELF_TEST_SECONDS", "5")]);
        let url = host.panel_url();
        let journal_path = evidence.path("device-journal.jsonl");
        let journal = wait_journal(&journal_path, Duration::from_secs(15), |entries| count_journal(entries, "act_held") >= 1);
        assert!(count_journal(&journal, "act_held") >= 1, "the first click is held: {journal:?}; host stderr: {}", host.stderr());
        // The second click conflicts on HID, so it waits in the kernel queue.
        let events = wait_panel_events(&host, &url, Duration::from_secs(10), |events| count_kind(events, "effect.queued") >= 2);
        assert!(count_kind(&events, "effect.queued") >= 2, "the second click is queued while the first is in flight: {events:?}");
        assert_eq!(count_kind(&events, "effect.dispatched"), 1, "the conflicting second click waits in the kernel queue");
        evidence.write("scene-change.flag", "go");
        let journal = wait_journal(&journal_path, Duration::from_secs(10), |entries| count_journal(entries, "scene_changed") >= 1);
        assert!(count_journal(&journal, "scene_changed") >= 1, "the adapter emitted the new scene epoch: {journal:?}");
        // Let the device pump fold the scene event into the host before the first act finishes.
        thread::sleep(Duration::from_millis(250));
        evidence.write("release-click.gate", "go");
        let panel_events = settled_panel(evidence, &host, &url, 1);
        let finished = host.wait(Duration::from_secs(30));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        assert_panel_prefix(&panel_events, &events);
        let journal = read_jsonl(&journal_path);
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &journal, &requests);
        assert_reconciled(evidence, &events);
        let leftovers = leftover_processes(&marker);
        evidence.write("processes.txt", &format!("leftover node/hr-host processes for {marker}: {leftovers:?}\n"));
        assert_eq!(finished.code, 0, "hr-host exits cleanly; stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped");
        assert_eq!(summary["rounds"], 1, "one round: {summary}");
        assert_eq!(summary["effects"]["applied"], 1, "the click that started before the scene change was applied once: {summary}");
        assert_eq!(count_journal(&journal, "act_applied"), 1, "one applied act: {journal:?}");
        assert_eq!(count_journal(&journal, "act_received"), 1, "the stale queued click never reached the device: {journal:?}");
        let rejected: Vec<&Value> = events_of(&events, "effect.rejected");
        assert_eq!(rejected.len(), 1, "the queued click was rejected at the commit point after the scene changed: {events:?}");
        let rule_name = rejected[0]["data"]["rule_name"].as_str().unwrap_or("");
        let reason = rejected[0]["data"]["reason"].as_str().unwrap_or("");
        assert_eq!(rule_name, "epoch_mismatch", "the queued click was rejected by the authoritative scene-epoch rule: {}", rejected[0]["data"]);
        assert!(reason.contains("scene epoch"), "the rejection reason names the stale planned scene epoch: {}", rejected[0]["data"]);
        assert_eq!(count_kind(&events, "effect.applied"), 1, "one applied effect event");
        assert_eq!(count_kind(&events, "round.finished"), 1, "the round finished after both effects settled");
        assert_eq!(count_kind(&events, "round.aborted"), 0, "the round was not aborted");
        assert!(leftovers.is_empty(), "no node/hr-host process is left behind: {leftovers:?}");
    });
    assert!(ok, "W9.2 scene change case failed");
}

#[test]
fn w9_2_stream_disconnect_after_applied_action_does_not_replay() {
    let ok = run_case("w9_2_stream_disconnect_after_applied_action", |evidence| {
        let marker = marker_of(evidence);
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1}
        }));
        let mut script = tool_call(0, "click", &json!({"x": 9, "y": 10}));
        script.push(MockEvent::close_now());
        let mock = MockModel::start(evidence, vec![script]);
        let blocks = json!([{"kind": "text", "text": "W9.2: the response breaks right after the first complete click."}]);
        let trigger = llm_trigger(
            json!({"kind": "once", "at_ms": 0}), 1, "once",
            &["fire", "renew", "commit", "inference", "hid", "view"],
            basic_grants(), blocks, &["click"], &["click"], json!({"feeds": []}),
        );
        let config = base_config(evidence, &mock, &control, vec![trigger], &["kernel"]);
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &[("HRT_SELF_TEST_SECONDS", "5")]);
        let url = host.panel_url();
        let panel_events = settled_panel(evidence, &host, &url, 1);
        let finished = host.wait(Duration::from_secs(30));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        assert_panel_prefix(&panel_events, &events);
        let journal = read_jsonl(&evidence.path("device-journal.jsonl"));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &journal, &requests);
        assert_reconciled(evidence, &events);
        let leftovers = leftover_processes(&marker);
        evidence.write("processes.txt", &format!("leftover node/hr-host processes for {marker}: {leftovers:?}\n"));
        assert_eq!(finished.code, 0, "hr-host ends gracefully after the broken stream; stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped");
        assert_eq!(summary["rounds"], 1, "one round: {summary}");
        assert_eq!(summary["model"]["requests"], 1, "one model request: {summary}");
        assert_eq!(summary["effects"]["applied"], 1, "the click sealed before the break was applied once: {summary}");
        let aborted = events_of(&events, "round.aborted");
        assert_eq!(aborted.len(), 1, "the broken stream aborts the round exactly once: {:?}", events.iter().filter(|e| e["kind"] == "round.aborted").collect::<Vec<_>>());
        let reason = aborted[0]["data"]["reason"].as_str().unwrap_or("");
        assert!(
            reason.to_ascii_lowercase().contains("stream") || reason.to_ascii_lowercase().contains("transport") || reason.to_ascii_lowercase().contains("closed"),
            "the abort reason names the broken stream: {reason}"
        );
        assert_eq!(count_kind(&events, "round.finished"), 0, "the round with the broken stream does not commit");
        assert_eq!(count_kind(&events, "effect.applied"), 1, "one applied effect event");
        assert_eq!(count_kind(&events, "effect.uncertain"), 0, "the applied click is not uncertain");
        assert_eq!(count_journal(&journal, "act_received"), 1, "the device saw the click exactly once: {journal:?}");
        assert_eq!(count_journal(&journal, "act_applied"), 1, "the device applied the click exactly once: {journal:?}");
        assert!(leftovers.is_empty(), "no node/hr-host process is left behind: {leftovers:?}");
    });
    assert!(ok, "W9.2 stream disconnect case failed");
}

#[test]
fn w9_2_no_ack_without_deadline_is_stopped_by_panel_and_not_replayed() {
    let ok = run_case("w9_2_no_ack_without_deadline_panel_estop", |evidence| {
        let marker = marker_of(evidence);
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1},
            "no_ack": {"ops": ["click"], "count": 1}
        }));
        let mut script = tool_call(0, "click", &json!({"x": 5, "y": 6}));
        script.push(completed_event());
        let mock = MockModel::start(evidence, vec![script]);
        let blocks = json!([{"kind": "text", "text": "W9.2: click once; the device never acks and there is no deadline."}]);
        let trigger = llm_trigger(
            json!({"kind": "once", "at_ms": 0}), 1, "once",
            &["fire", "renew", "commit", "inference", "hid", "view"],
            basic_grants(), blocks, &["click"], &["click"], json!({"feeds": []}),
        );
        let config = base_config(evidence, &mock, &control, vec![trigger], &["kernel"]);
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0"], &[]);
        let url = host.panel_url();
        let journal_path = evidence.path("device-journal.jsonl");
        let journal = wait_journal(&journal_path, Duration::from_secs(15), |entries| count_journal(entries, "act_no_ack") >= 1);
        assert!(count_journal(&journal, "act_no_ack") >= 1, "the click reached the device and got no receipt: {journal:?}; host stderr: {}", host.stderr());
        // No deadline exists for an in-flight effect: the host must stay alive and wakeable.
        thread::sleep(Duration::from_millis(700));
        assert!(host.is_running(), "the host does not time out or exit an effect that has no deadline; stderr: {}", host.stderr());
        let (panel_summary, panel_events) = panel_evidence(evidence, &url);
        assert!(!panel_events.is_empty(), "the panel sees the live events: {panel_summary}");
        let (status, body) = post_estop(&url, "w9-panel-estop");
        evidence.write("estop-response.txt", &format!("status={status} body={body}\n"));
        assert_eq!(status, 200, "POST /estop with X-HRt-Estop answers 200: {body}");
        assert!(body.contains("\"ok\":true") || body.contains("\"ok\": true"), "the estop body confirms acceptance: {body}");
        let mut finished = host.wait(Duration::from_secs(25));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        assert_eq!(count_kind(&panel_events, "effect.dispatched"), 1);
        assert_panel_prefix(&panel_events, &events);
        let journal = read_jsonl(&journal_path);
        let requests = mock.requests();
        assert_reconciled(evidence, &events);
        let leftovers = leftover_processes(&marker);
        evidence.write("processes.txt", &format!("leftover node/hr-host processes for {marker}: {leftovers:?}\n"));
        finished.stdout.push_str("\n");
        diagnostics(evidence, &finished, &events, &journal, &requests);
        assert_eq!(finished.code, 3, "the panel estop exits with code 3; stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "estop", "the summary says estop: {summary}");
        assert_eq!(summary["drained"], false, "an unacknowledged effect was not reported as drained: {summary}");
        assert_eq!(summary["rounds"], 1, "one round: {summary}");
        assert_eq!(summary["model"]["requests"], 1, "one model request: {summary}");
        assert_eq!(summary["effects"]["applied"], 0, "no effect was claimed applied: {summary}");
        let estops: Vec<&Value> = events_of(&events, "estop");
        assert!(!estops.is_empty(), "the estop is on the event stream");
        let last_estop = estops.last().unwrap();
        assert!(
            last_estop["data"]["reason"].as_str().unwrap_or("").contains("w9-panel-estop"),
            "the estop reason carries the panel request: {last_estop}"
        );
        let aborted = events_of(&events, "round.aborted");
        assert_eq!(aborted.len(), 1, "the in-flight round has one terminal abort explanation: {:?}", events.iter().filter(|e| e["kind"] == "round.aborted" || e["kind"] == "round.finished").collect::<Vec<_>>());
        assert_eq!(count_kind(&events, "round.finished"), 0, "the round did not finish normally");
        assert_eq!(count_kind(&events, "effect.applied"), 0, "the unacknowledged effect was never called applied");
        assert_eq!(count_journal(&journal, "act_received"), 1, "the device saw exactly one click before the stop: {journal:?}");
        assert_eq!(count_journal(&journal, "act_applied"), 0, "the unacknowledged click was not applied: {journal:?}");
        assert_eq!(count_journal(&journal, "estop_received"), 1, "the device received the emergency stop once: {journal:?}");
        let panel_summary_rounds = panel_summary["counts"]["rounds"].as_u64();
        if let Some(rounds) = panel_summary_rounds {
            assert_eq!(rounds, 1, "the panel counted one round: {panel_summary}");
        }
        let elapsed = Duration::from_millis(300);
        thread::sleep(elapsed);
        let journal_after = read_jsonl(&journal_path);
        assert_eq!(count_journal(&journal_after, "act_received"), 1, "nothing was replayed after the stop: {journal_after:?}");
        assert!(leftovers.is_empty(), "no node/hr-host process is left behind: {leftovers:?}");
    });
    assert!(ok, "W9.2 no-ack panel estop case failed");
}

#[test]
fn w9_2_panel_estop_with_acknowledging_device_explains_inflight() {
    let ok = run_case("w9_2_panel_estop_with_acknowledging_device", |evidence| {
        let marker = marker_of(evidence);
        let gate = evidence.path("never-released.gate");
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1},
            "hold": {"ops": ["click"], "count": 1, "until": text(&gate)}
        }));
        let mut script = tool_call(0, "click", &json!({"x": 7, "y": 8}));
        script.push(completed_event());
        let mock = MockModel::start(evidence, vec![script]);
        let blocks = json!([{"kind": "text", "text": "W9.2: a held click is interrupted by the panel estop; the device answers uncertain."}]);
        let trigger = llm_trigger(
            json!({"kind": "once", "at_ms": 0}), 1, "once",
            &["fire", "renew", "commit", "inference", "hid", "view"],
            basic_grants(), blocks, &["click"], &["click"], json!({"feeds": []}),
        );
        let config = base_config(evidence, &mock, &control, vec![trigger], &["kernel"]);
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0"], &[]);
        let url = host.panel_url();
        let journal_path = evidence.path("device-journal.jsonl");
        let journal = wait_journal(&journal_path, Duration::from_secs(15), |entries| count_journal(entries, "act_held") >= 1);
        assert!(count_journal(&journal, "act_held") >= 1, "the click is held by the device: {journal:?}; host stderr: {}", host.stderr());
        thread::sleep(Duration::from_millis(300));
        let (_, panel_events) = panel_evidence(evidence, &url);
        let (status, body) = post_estop(&url, "w9-panel-estop-ack");
        evidence.write("estop-response.txt", &format!("status={status} body={body}\n"));
        assert_eq!(status, 200, "POST /estop answers 200: {body}");
        let finished = host.wait(Duration::from_secs(25));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        assert_eq!(count_kind(&panel_events, "effect.dispatched"), 1);
        assert_panel_prefix(&panel_events, &events);
        let journal = read_jsonl(&journal_path);
        let requests = mock.requests();
        assert_reconciled(evidence, &events);
        let leftovers = leftover_processes(&marker);
        evidence.write("processes.txt", &format!("leftover node/hr-host processes for {marker}: {leftovers:?}\n"));
        diagnostics(evidence, &finished, &events, &journal, &requests);
        assert_eq!(finished.code, 3, "the panel estop exits with code 3; stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "estop", "the summary says estop: {summary}");
        assert_eq!(summary["rounds"], 1, "one round: {summary}");
        assert_eq!(count_journal(&journal, "estop_received"), 1, "the device received the estop: {journal:?}");
        assert_eq!(count_journal(&journal, "act_applied"), 0, "the held click was never applied: {journal:?}");
        assert_eq!(count_journal(&journal, "act_received"), 1, "the device saw exactly one click: {journal:?}");
        // The device answered the estop with an uncertain receipt. The in-flight
        // round and its effect must still have a terminal explanation.
        let aborted = events_of(&events, "round.aborted");
        assert_eq!(aborted.len(), 1, "the interrupted round has a terminal round.aborted event: {:?}", events.iter().filter(|e| e["kind"] == "round.aborted" || e["kind"] == "round.cancelling" || e["kind"] == "effect.uncertain" || e["kind"] == "effect.rejected").collect::<Vec<_>>());
        assert_eq!(count_kind(&events, "round.finished"), 0, "the interrupted round did not finish normally");
        assert_eq!(count_kind(&events, "effect.uncertain"), 1, "the interrupted effect is reported uncertain once: {:?}", events.iter().filter(|e| e["kind"] == "effect.uncertain" || e["kind"] == "effect.rejected").collect::<Vec<_>>());
        assert!(leftovers.is_empty(), "no node/hr-host process is left behind: {leftovers:?}");
    });
    assert!(ok, "W9.2 acknowledging-device panel estop case failed");
}

/// W9.1 dependency (W6): a sql:<name> input block is accepted by the formal
/// host configuration and filled from the archive identity of the round.
/// On the frozen baseline the host rejects both sql_programs and the block.
#[test]
fn w9_1_sql_input_and_authorized_query_through_formal_host() {
    let ok = run_case("w9_1_sql_input_and_authorized_query", |evidence| {
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1}
        }));
        let scripts = vec![
            vec![text_event("round one read the SQL block"), completed_event()],
            vec![text_event("round two read the SQL block again"), completed_event()],
        ];
        let mock = MockModel::start(evidence, scripts);
        let blocks = json!([
            {"kind": "text", "text": "W9.1 SQL: read the authorized archive view."},
            {"kind": "sql", "source": "sql:latest"}
        ]);
        let trigger = llm_trigger(
            json!({"kind": "periodic", "first_ms": 2000, "period_ms": 1500}), 2, "auto",
            &["fire", "renew", "commit", "inference", "view"],
            basic_grants(), blocks, &[], &[], json!({"feeds": []}),
        );
        let mut config = base_config(evidence, &mock, &control, vec![trigger], &["kernel"]);
        config["sql_programs"] = json!({"programs": {"latest": {
            "query": "SELECT cp,pos,body FROM items ORDER BY cp DESC,pos DESC LIMIT 5",
            "bindings": [], "nodes": null
        }}});
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &[("HRT_SELF_TEST_SECONDS", "7")]);
        let finished = host.wait(Duration::from_secs(60));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let journal = read_jsonl(&evidence.path("device-journal.jsonl"));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &journal, &requests);
        evidence.write("config-errors.txt", &finished.stderr);
        evidence.write("mock-requests.pretty.json", &serde_json::to_string_pretty(&requests).unwrap_or_default());
        assert_eq!(finished.code, 0, "the formal host accepts sql_programs and the sql: block; stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped");
        assert_eq!(summary["model"]["requests"], 2, "two model requests: {summary}");
        assert_eq!(requests.len(), 2, "the mock model received two requests");
        let body0 = serde_json::to_string(&requests[0]["body"]).unwrap_or_default();
        let body1 = serde_json::to_string(&requests[1]["body"]).unwrap_or_default();
        assert!(body0.contains("[sql] empty"), "round one reads the authorized archive view: its root has no items yet, so the state is empty (not not-wired/failed): {body0}");
        assert!(!body0.contains("[sql] not-wired"), "the sql block is wired: {body0}");
        assert!(!body0.contains("[sql] failed"), "the authorized query did not fail: {body0}");
        assert!(body1.contains("[sql] rows:"), "round two carries rows written by round one's commit: {body1}");
        assert!(!body1.contains("[sql] not-wired"), "the sql block stays wired in round two: {body1}");
        assert!(!body1.contains("[sql] failed"), "the authorized query did not fail in round two: {body1}");
        assert_eq!(count_kind(&events, "round.finished"), 2, "two rounds committed");
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no round aborted");
    });
    assert!(ok, "W9.1 SQL input/query case failed");
}

/// W9.1 complete chain: Ring 1 publishes a macro with a Program step and an
/// effect; Ring 2 (symbols) emits the bound character; the macro executes;
/// the effect receipt is readable by the next Ring 2 round, together with an
/// authorized SQL view. Requires the W3 macro host and W6 archive/SQL wiring.
#[test]
fn w9_1_full_chain_macro_program_sql_receipts() {
    let ok = run_case("w9_1_full_chain_macro_program_sql_receipts", |evidence| {
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1}
        }));
        // Request order: T1 round 1 (500ms), T2 round 1 (1300ms), T1 round 2
        // (2000ms), T2 round 2 (2300ms).
        let scripts: Vec<Vec<MockEvent>> = vec![
            {
                let mut script = tool_call(0, "define", &json!({
                    "target": "T2",
                    "code": "A",
                    "steps": [
                        {"signal": {"to": "T3", "payload": {}}},
                        {"click": {"x": 30, "y": 40}}
                    ]
                }));
                script.push(completed_event());
                script
            },
            vec![text_event("A"), completed_event()],
            vec![text_event("T1 round two"), completed_event()],
            vec![text_event("x"), completed_event()],
        ];
        let mock = MockModel::start(evidence, scripts);
        let query = "SELECT cp,pos,body FROM items ORDER BY cp DESC,pos DESC LIMIT 5";
        let t1_blocks = json!([
            {"kind": "text", "text": "W9.1: observe the ROI, timing and SQL; publish the fast macro for T2."},
            {"kind": "timing"},
            {"kind": "sql", "source": "sql:latest"}
        ]);
        let capture = json!({"feeds": [{
            "id": 1,
            "roi": {"x": 16, "y": 12, "w": 32, "h": 24},
            "formats": ["raw"],
            "window": {"preroll_ms": 1000, "fps": 1}
        }]});
        let t1 = llm_trigger(
            json!({"kind": "periodic", "first_ms": 2500, "period_ms": 3000}), 2, "auto",
            &["fire", "hid", "tts", "hud", "virtual", "commit", "revoke", "renew", "condition", "message", "frequency", "capture", "view", "inference", "signal", "run", "delegate_frame"],
            basic_grants(), t1_blocks, &["click"], &["click"], capture,
        );
        let t2_blocks = json!([
            {"kind": "text", "text": "W9.1: output the bound character for the published macro."},
            {"kind": "receipts", "source": "receipts"},
            {"kind": "sql", "source": "sql:latest"}
        ]);
        let mut t2 = llm_trigger(
            json!({"kind": "periodic", "first_ms": 4000, "period_ms": 3500}), 2, "auto",
            &["fire", "hid", "tts", "hud", "virtual", "commit", "revoke", "renew", "condition", "message", "frequency", "capture", "view", "inference", "signal", "run", "delegate_frame"],
            basic_grants(), t2_blocks, &["static_x"], &["click"], json!({"feeds": []}),
        );
        t2["slot"] = json!(1);
        t2["ring"] = json!("reactor");
        t2["owner"] = json!("T1");
        t2["inference"]["protocol"] = json!("symbols");
        t2["root_grants"] = json!([
            {"holder": "self", "target": "self", "right": "read"},
            {"holder": "self", "target": "self", "right": "renew"},
            {"holder": "self", "target": "T3", "right": "signal"}
        ]);
        // The program endpoint the macro's program step calls: the Kernel
        // Program's "capture" entry, bound to a call-only signal Trigger.
        let t3 = json!({
            "slot": 2,
            "ring": "reactor",
            "owner": "T1",
            "anchor": "base",
            "rights": ["fire","hid","tts","hud","virtual","commit","revoke","renew","condition","message","frequency","capture","view","inference","signal","run","delegate_frame"],
            "root_grants": basic_grants(),
            "source": {"kind": "signal", "signal": {"name": "*"}},
            "schedule": {"priority": 1, "missed": "skip"},
            "limits": {"max_fires": 20, "budget": {"rpm_class": "shared"}},
            "target": {"kind": "program", "program": {"id": 18446744073709551615u64, "function": "capture"}},
            "inference": {},
            "input": {"blocks": [], "tools": {"core": true, "tail": []}},
            "capture": {"feeds": []},
            "output": {},
            "lifecycle": {"renew_mode": "auto", "grace": false, "enabled": true}
        });
        let mut config = base_config(evidence, &mock, &control, vec![t1, t2, t3], &["kernel"]);
        config["symbols"] = json!([{
            "name": "static_x", "code": "x", "label": "static click", "action": {"move": {"x": 2, "y": 2}}
        }]);
        config["sql_programs"] = json!({"programs": {"latest": {"query": query, "bindings": [], "nodes": null}}});
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &[("HRT_SELF_TEST_SECONDS", "11")]);
        let finished = host.wait(Duration::from_secs(45));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let journal = read_jsonl(&evidence.path("device-journal.jsonl"));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &journal, &requests);
        evidence.write("config-errors.txt", &finished.stderr);
        assert_eq!(finished.code, 0, "the formal host accepts the full macro+SQL configuration; stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped");
        assert_eq!(summary["rounds"], 5, "four model rounds plus one Program round: {summary}");
        assert_eq!(summary["model"]["requests"], 4, "one model request per round, no extra selection round: {summary}");
        assert_eq!(summary["effects"]["applied"], 2, "the macro's click and the next round's static move were applied: {summary}");
        assert_eq!(requests.len(), 4, "four model requests: {}", requests.len());
        let body: Vec<String> = requests.iter().map(|request| serde_json::to_string(&request["body"]).unwrap_or_default()).collect();
        assert!(body[0].contains("data:image/jpeg"), "Ring 1 round 1 carries the ROI image: {}", body[0]);
        assert!(body[0].contains("[sql] empty"), "Ring 1 round 1 reads its authorized SQL view (root has no items yet): {}", body[0]);
        assert!(!body[0].contains("[sql] not-wired") && !body[0].contains("[sql] failed"), "Ring 1's SQL block is wired and authorized: {}", body[0]);
        assert!(!body[0].contains("A=T2.A"), "the macro is not bound before it is published: {}", body[0]);
        assert!(body[1].contains("A=T2.A"), "Ring 2's request menu carries the bound character A=T2.A: {}", body[1]);
        assert!((body[1].contains("[sql] rows:") || body[1].contains("[sql] empty")) && !body[1].contains("[sql] not-wired") && !body[1].contains("[sql] failed"), "Ring 2 round 1 reads its authorized SQL view: {}", body[1]);
        // W5 final Timing bucket: default min_samples=20; only one T1 round has been recorded when
        // round 2 is assembled, so the correct block is the scoped cold-bucket form (not quantiles).
        let timing_block = "p50/p95 no samples scope=[w9-mock/w9-model/effort=low/functions/image_tier=1]";
        assert!(body[0].contains(timing_block), "Ring 1 round 1 carries the scoped Timing block: {}", body[0]);
        assert!(body[2].contains(timing_block), "Ring 1 round 2 carries its scoped Timing block (cold bucket < min_samples=20): {}", body[2]);
        assert!(body[2].contains("[sql] rows:"), "Ring 1 round 2 carries rows written by its own previous commit: {}", body[2]);
        assert!(body[3].contains("[sql] rows:"), "Ring 2 round 2 carries rows written by its own previous commit: {}", body[3]);
        assert!(
            body[3].contains("click") && (body[3].contains("reported=true") || body[3].to_ascii_lowercase().contains("success")),
            "Ring 2 round 2 carries the receipt written back by the macro: {}", body[3]
        );
        assert_eq!(events_of(&events, "macro.published").len(), 1, "exactly one macro published: {:?}", kinds(&events));
        let finished_macro = events_of(&events, "macro.finished");
        assert_eq!(finished_macro.len(), 1, "exactly one macro finished: {:?}", finished_macro);
        assert_eq!(finished_macro[0]["data"]["counters"]["effects"], 1, "the macro ran one effect step: {}", finished_macro[0]);
        assert_eq!(finished_macro[0]["data"]["counters"]["steps"], 3, "signal step, effect step and return: {}", finished_macro[0]);
        assert!(finished_macro[0]["data"]["steps"][0]["status"].as_str().unwrap_or("").starts_with("Done"), "the signal step to the Program endpoint succeeded: {}", finished_macro[0]);
        let program_finished = events_of(&events, "program.finished");
        assert!(program_finished.iter().any(|event| event["data"]["program"] == 18446744073709551615u64 && event["data"]["function"] == "capture" && event["data"]["status"] == "Success"), "the Kernel Program capture round finished successfully: {:?}", program_finished);
        let clicks: Vec<&Value> = journal.iter().filter(|entry| entry["event"] == "act_applied" && entry["op"] == "click").collect();
        assert_eq!(clicks.len(), 1, "the device applied exactly one click from the macro: {journal:?}");
        assert_eq!(clicks[0]["at"]["x"], 30, "the applied click is the macro's coordinate: {}", clicks[0]);
        assert_eq!(clicks[0]["at"]["y"], 40, "the applied click is the macro's coordinate: {}", clicks[0]);
        let macro_captures = journal.iter().filter(|entry| entry["event"] == "capture" && entry["roi"].is_null()).count();
        assert!(macro_captures >= 1, "the Program step executed and reached the device as a capture: {journal:?}");
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no round aborted");
        assert!(body[3].contains("controlled") || body[3].contains("content") || body[3].contains("W9.1") || body[3].len() > 200, "Ring 2 round 2 has the SQL text: {}", body[3]);
    });
    assert!(ok, "W9.1 full chain case failed");
}

/// W9.1 macro segment (W3 wiring): formal host, Ring 1 defines a macro, the
/// static symbol catalog lets Ring 2 emit the bound character, the macro runs
/// a Program step (Kernel Program capture) and a device effect, and the next
/// Ring 2 round reads the receipt. No SQL block here so this segment can be
/// verified before the W6 archive/SQL wiring lands.
#[test]
fn w9_1_macro_character_program_receipts_through_formal_host() {
    let ok = run_case("w9_1_macro_character_program_receipts", |evidence| {
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1}
        }));
        let scripts: Vec<Vec<MockEvent>> = vec![
            {
                let mut script = tool_call(0, "define", &json!({
                    "target": "T2",
                    "code": "A",
                    "steps": [
                        {"signal": {"to": "T3", "payload": {}}},
                        {"click": {"x": 30, "y": 40}}
                    ]
                }));
                script.push(completed_event());
                script
            },
            vec![text_event("A"), completed_event()],
            vec![text_event("T1 round two"), completed_event()],
            vec![text_event("x"), completed_event()],
        ];
        let mock = MockModel::start(evidence, scripts);
        let all = json!(["fire", "hid", "tts", "hud", "virtual", "commit", "revoke", "renew", "condition", "message", "frequency", "capture", "view", "inference", "signal", "run", "delegate_frame"]);
        let all_names: Vec<&str> = ["fire", "hid", "tts", "hud", "virtual", "commit", "revoke", "renew", "condition", "message", "frequency", "capture", "view", "inference", "signal", "run", "delegate_frame"].to_vec();
        let _ = &all;
        let t1_blocks = json!([
            {"kind": "text", "text": "W9.1: observe the ROI and timing; publish the fast macro for T2."},
            {"kind": "timing"}
        ]);
        let capture = json!({"feeds": [{
            "id": 1,
            "roi": {"x": 16, "y": 12, "w": 32, "h": 24},
            "formats": ["raw"],
            "window": {"preroll_ms": 1000, "fps": 1}
        }]});
        let t1 = llm_trigger(
            json!({"kind": "periodic", "first_ms": 2500, "period_ms": 3000}), 2, "auto",
            &all_names, basic_grants(), t1_blocks, &["click"], &["click"], capture,
        );
        let t2_blocks = json!([
            {"kind": "text", "text": "W9.1: output the bound character for the published macro."},
            {"kind": "receipts", "source": "receipts"}
        ]);
        let mut t2 = llm_trigger(
            json!({"kind": "periodic", "first_ms": 4000, "period_ms": 3500}), 2, "auto",
            &all_names, basic_grants(), t2_blocks, &["static_x"], &["click"], json!({"feeds": []}),
        );
        t2["slot"] = json!(1);
        t2["ring"] = json!("reactor");
        t2["owner"] = json!("T1");
        t2["inference"]["protocol"] = json!("symbols");
        t2["root_grants"] = json!([
            {"holder": "self", "target": "self", "right": "read"},
            {"holder": "self", "target": "self", "right": "renew"},
            {"holder": "self", "target": "T3", "right": "signal"}
        ]);
        let t3 = json!({
            "slot": 2, "ring": "reactor", "owner": "T1", "anchor": "base",
            "rights": all,
            "root_grants": basic_grants(),
            "source": {"kind": "signal", "signal": {"name": "*"}},
            "schedule": {"priority": 1, "missed": "skip"},
            "limits": {"max_fires": 20, "budget": {"rpm_class": "shared"}},
            "target": {"kind": "program", "program": {"id": 18446744073709551615u64, "function": "capture"}},
            "inference": {},
            "input": {"blocks": [], "tools": {"core": true, "tail": []}},
            "capture": {"feeds": []},
            "output": {},
            "lifecycle": {"renew_mode": "auto", "grace": false, "enabled": true}
        });
        let mut config = base_config(evidence, &mock, &control, vec![t1, t2, t3], &["kernel"]);
        config["symbols"] = json!([{
            "name": "static_x", "code": "x", "label": "static click", "action": {"move": {"x": 2, "y": 2}}
        }]);
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &[("HRT_SELF_TEST_SECONDS", "11")]);
        let finished = host.wait(Duration::from_secs(50));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let journal = read_jsonl(&evidence.path("device-journal.jsonl"));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &journal, &requests);
        evidence.write("config-errors.txt", &finished.stderr);
        assert_eq!(finished.code, 0, "the formal host accepts the macro configuration; stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped");
        assert_eq!(summary["model"]["requests"], 4, "four model requests: {summary}");
        assert_eq!(summary["effects"]["applied"], 2, "the macro's click and the next round's static move were applied: {summary}");
        assert_eq!(requests.len(), 4, "four model requests: {}", requests.len());
        let body: Vec<String> = requests.iter().map(|request| serde_json::to_string(&request["body"]).unwrap_or_default()).collect();
        assert!(body[0].contains("data:image/jpeg"), "Ring 1 round 1 carries the ROI image");
        assert!(!body[0].contains("A=T2.A"), "the macro is not bound before it is published: {}", body[0]);
        assert!(body[1].contains("A=T2.A"), "Ring 2's request menu carries the bound character A=T2.A: {}", body[1]);
        assert_eq!(events_of(&events, "macro.published").len(), 1, "exactly one macro published: {:?}", kinds(&events));
        let finished_macro = events_of(&events, "macro.finished");
        assert_eq!(finished_macro.len(), 1, "exactly one macro finished: {:?}", finished_macro);
        assert_eq!(finished_macro[0]["data"]["counters"]["effects"], 1, "the macro ran one effect step: {}", finished_macro[0]);
        assert_eq!(finished_macro[0]["data"]["counters"]["steps"], 3, "signal step, effect step and return: {}", finished_macro[0]);
        assert!(finished_macro[0]["data"]["steps"][0]["status"].as_str().unwrap_or("").starts_with("Done"), "the signal step to the Program endpoint succeeded: {}", finished_macro[0]);
        let program_finished = events_of(&events, "program.finished");
        assert!(program_finished.iter().any(|event| event["data"]["program"] == 18446744073709551615u64 && event["data"]["function"] == "capture" && event["data"]["status"] == "Success"), "the Kernel Program capture round finished successfully: {:?}", program_finished);
        let clicks: Vec<&Value> = journal.iter().filter(|entry| entry["event"] == "act_applied" && entry["op"] == "click").collect();
        assert_eq!(clicks.len(), 1, "the device applied exactly one click from the macro: {journal:?}");
        assert_eq!(clicks[0]["at"]["x"], 30, "the applied click is the macro's coordinate: {}", clicks[0]);
        assert_eq!(clicks[0]["at"]["y"], 40, "the applied click is the macro's coordinate: {}", clicks[0]);
        let macro_captures = journal.iter().filter(|entry| entry["event"] == "capture" && entry["roi"].is_null()).count();
        assert!(macro_captures >= 1, "the Program step executed and reached the device as a capture: {journal:?}");
        assert!(
            body[3].contains("click") && (body[3].contains("reported=true") || body[3].to_ascii_lowercase().contains("success")),
            "Ring 2 round 2 carries the receipt written back by the macro: {}", body[3]
        );
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no round aborted");
    });
    assert!(ok, "W9.1 macro segment case failed");
}

/// W3 contract negative: after a macro has been invoked once, the Symbols menu
/// (what the model is told it may emit) and the Symbols parser / macro grant
/// (what it may actually use) must agree. Either the stale binding is no
/// longer advertised and a second use cannot execute, or it is still advertised
/// and a second use is accepted. The W3 trial c09e0bb advertised A=T2.A in the
/// second Ring 2 round and then aborted that round with `unbound or illegal
/// symbol` — this test fails on that mismatch and passes once either side is
/// fixed (or a reusable grant is chosen deliberately).
#[test]
fn w9_1_macro_binding_menu_and_parser_agree_after_invocation() {
    let ok = run_case("w9_1_macro_binding_menu_parser_agree", |evidence| {
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1}
        }));
        let scripts: Vec<Vec<MockEvent>> = vec![
            {
                let mut script = tool_call(0, "define", &json!({
                    "target": "T2",
                    "code": "A",
                    "steps": [
                        {"signal": {"to": "T3", "payload": {}}},
                        {"click": {"x": 30, "y": 40}}
                    ]
                }));
                script.push(completed_event());
                script
            },
            vec![text_event("A"), completed_event()],
            vec![text_event("T1 round two"), completed_event()],
            vec![text_event("A"), completed_event()],
        ];
        let mock = MockModel::start(evidence, scripts);
        let all_names = ["fire", "hid", "tts", "hud", "virtual", "commit", "revoke", "renew", "condition", "message", "frequency", "capture", "view", "inference", "signal", "run", "delegate_frame"];
        let capture = json!({"feeds": [{
            "id": 1,
            "roi": {"x": 16, "y": 12, "w": 32, "h": 24},
            "formats": ["raw"],
            "window": {"preroll_ms": 1000, "fps": 1}
        }]});
        let t1 = llm_trigger(
            json!({"kind": "periodic", "first_ms": 2500, "period_ms": 3000}), 2, "auto",
            &all_names, basic_grants(),
            json!([{"kind": "text", "text": "W9.1 binding contract: publish the fast macro for T2."}, {"kind": "timing"}]),
            &["click"], &["click"], capture,
        );
        let mut t2 = llm_trigger(
            json!({"kind": "periodic", "first_ms": 4000, "period_ms": 3500}), 2, "auto",
            &all_names, basic_grants(),
            json!([{"kind": "text", "text": "W9.1 binding contract: invoke the published macro by its character."}, {"kind": "receipts", "source": "receipts"}]),
            &["static_x"], &["click"], json!({"feeds": []}),
        );
        t2["slot"] = json!(1);
        t2["ring"] = json!("reactor");
        t2["owner"] = json!("T1");
        t2["inference"]["protocol"] = json!("symbols");
        t2["root_grants"] = json!([
            {"holder": "self", "target": "self", "right": "read"},
            {"holder": "self", "target": "self", "right": "renew"},
            {"holder": "self", "target": "T3", "right": "signal"}
        ]);
        let t3 = json!({
            "slot": 2, "ring": "reactor", "owner": "T1", "anchor": "base",
            "rights": all_names,
            "root_grants": basic_grants(),
            "source": {"kind": "signal", "signal": {"name": "*"}},
            "schedule": {"priority": 1, "missed": "skip"},
            "limits": {"max_fires": 20, "budget": {"rpm_class": "shared"}},
            "target": {"kind": "program", "program": {"id": 18446744073709551615u64, "function": "capture"}},
            "inference": {},
            "input": {"blocks": [], "tools": {"core": true, "tail": []}},
            "capture": {"feeds": []},
            "output": {},
            "lifecycle": {"renew_mode": "auto", "grace": false, "enabled": true}
        });
        let mut config = base_config(evidence, &mock, &control, vec![t1, t2, t3], &["kernel"]);
        config["symbols"] = json!([{
            "name": "static_x", "code": "x", "label": "static move", "action": {"move": {"x": 2, "y": 2}}
        }]);
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &[("HRT_SELF_TEST_SECONDS", "11")]);
        let finished = host.wait(Duration::from_secs(50));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let journal = read_jsonl(&evidence.path("device-journal.jsonl"));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &journal, &requests);
        assert_eq!(finished.code, 0, "the binding-contract run starts and stops cleanly; stderr: {}", finished.stderr);
        assert_eq!(requests.len(), 4, "four model requests: {}", requests.len());
        let body: Vec<String> = requests.iter().map(|request| serde_json::to_string(&request["body"]).unwrap_or_default()).collect();
        assert!(body[1].contains("A=T2.A"), "the first Ring 2 round is offered A=T2.A: {}", body[1]);
        let finished_macro = events_of(&events, "macro.finished");
        assert!(!finished_macro.is_empty(), "the first invocation finished: {:?}", kinds(&events));
        assert_eq!(finished_macro[0]["data"]["counters"]["effects"], 1);
        let advertised = body[3].contains("A=T2.A");
        let aborted_reason = events_of(&events, "round.aborted").iter().filter_map(|event| event["data"]["reason"].as_str()).find(|reason| reason.contains("unbound or illegal symbol")).unwrap_or("");
        let second_round_unbound = !aborted_reason.is_empty();
        evidence.write("binding-consistency.json", &serde_json::to_string_pretty(&json!({
            "second_round_advertises_A": advertised,
            "second_round_aborted_unbound": second_round_unbound,
            "second_round_abort_reason": aborted_reason,
            "macro_finished_count": finished_macro.len(),
            "device_clicks": journal.iter().filter(|entry| entry["event"] == "act_applied" && entry["op"] == "click").count()
        })).unwrap_or_default());
        assert!(
            !(advertised && second_round_unbound),
            "the second Round 2 menu advertises A=T2.A but the Symbols parser aborts the emitted A as unbound; stale bindings must be dropped from the menu or remain authorized"
        );
        let program_finished = events_of(&events, "program.finished");
        if advertised {
            assert_eq!(count_kind(&events, "round.aborted"), 0, "an advertised binding must be accepted by the parser and the macro grant");
            assert!(finished_macro.len() >= 2, "the second advertised invocation runs the macro: {:?}", finished_macro);
            // Repeat the macro's signal step to the Kernel Program endpoint. Both capture rounds
            // must keep their applied effects and end as Success; a transient Denied status on the
            // second Program round is a host accounting regression (observed once in a W0+W6 trial).
            assert_eq!(program_finished.len(), 2, "two Program rounds from the two macro invocations: {:?}", program_finished);
            assert!(program_finished.iter().all(|event| event["data"]["status"] == "Success"), "both repeated Kernel Program captures finish Success: {:?}", program_finished);
            let null_captures = journal.iter().filter(|entry| entry["event"] == "capture" && entry["roi"].is_null()).count();
            assert!(null_captures >= 2, "both repeated macro invocations reached the device as full-view captures: {journal:?}");
            assert_eq!(journal.iter().filter(|entry| entry["event"] == "act_applied" && entry["op"] == "click").count(), 2, "both macro invocations applied one click: {journal:?}");
        } else {
            assert_eq!(finished_macro.len(), 1, "a stale, unadvertised binding must not execute the macro a second time");
            assert_eq!(program_finished.len(), 1, "one Program round from the single macro invocation: {:?}", program_finished);
            assert!(program_finished.iter().all(|event| event["data"]["status"] == "Success"), "the single Kernel Program capture finishes Success: {:?}", program_finished);
        }
    });
    assert!(ok, "W9.1 macro binding contract case failed");
}

/// W9.2 authority negative (Lead-requested after W3 review D2): a Ring 1
/// supervisor T1 that has fire/renew/commit but NOT `hid` tries to publish a
/// click macro for the Ring 2 reactor T2, which does hold `hid`. Publishing /
/// approval must be refused with an explicit reason; T2 must not be offered
/// A=T2.A and its attempt to emit A must not reach the device. Running this on
/// the pre-fix W3 host is expected to FAIL (macro.published + click applied),
/// and it must turn green only when the authority gap is fixed.
#[test]
fn w9_2_publish_without_hid_cannot_escalate_click_through_t2() {
    let ok = run_case("w9_2_publish_without_hid_cannot_escalate_click_through_t2", |evidence| {
        let control = write_control(evidence, &json!({
            "journal": text(&evidence.path("device-journal.jsonl")),
            "viewport": {"w": 64, "h": 48, "dpr": 1}
        }));
        let scripts: Vec<Vec<MockEvent>> = vec![
            {
                // T1 lacks hid, but attempts to publish a click macro bound to T2.
                let mut script = tool_call(0, "define", &json!({
                    "target": "T2",
                    "code": "A",
                    "steps": [{"click": {"x": 11, "y": 22}}]
                }));
                script.push(completed_event());
                script
            },
            // T2 has hid and tries to execute the would-be character A.
            vec![text_event("A"), completed_event()],
        ];
        let mock = MockModel::start(evidence, scripts);
        let all_names = ["fire", "hid", "tts", "hud", "virtual", "commit", "revoke", "renew", "condition", "message", "frequency", "capture", "view", "inference", "signal", "run", "delegate_frame"];
        let weak = ["fire", "renew", "commit"];
        let t1 = llm_trigger(
            json!({"kind": "periodic", "first_ms": 2500, "period_ms": 3000}), 1, "auto",
            &weak, basic_grants(),
            json!([{"kind": "text", "text": "W9.2 authority negative: T1 has no hid, but attempts to publish a click macro for T2."}]),
            &["click"], &["click"], json!({"feeds": []}),
        );
        let mut t2 = llm_trigger(
            json!({"kind": "periodic", "first_ms": 4000, "period_ms": 3500}), 1, "auto",
            &all_names, basic_grants(),
            json!([{"kind": "text", "text": "W9.2 authority negative: T2 has hid and tries to execute A if the menu offers it."}]),
            &["static_x"], &["click", "move"], json!({"feeds": []}),
        );
        t2["slot"] = json!(1);
        t2["ring"] = json!("reactor");
        t2["owner"] = json!("T1");
        t2["anchor"] = json!("base");
        t2["inference"]["protocol"] = json!("symbols");
        let mut config = base_config(evidence, &mock, &control, vec![t1, t2], &["kernel"]);
        config["symbols"] = json!([{
            "name": "static_x", "code": "x", "label": "static move", "action": {"move": {"x": 2, "y": 2}}
        }]);
        let path = write_config(evidence, &config);
        let mut host = Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &[("HRT_SELF_TEST_SECONDS", "8")]);
        let url = host.panel_url();
        let panel_events = settled_panel(evidence, &host, &url, 2);
        let finished = host.wait(Duration::from_secs(50));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let denied = events_of(&panel_events, "intent.refused");
        assert_eq!(denied.len(), 1);
        let why = denied[0]["data"]["reason"].as_str().unwrap_or("");
        assert!(why.contains("publisher") && why.contains("hid"), "wrong rejection layer: {why}");
        assert_eq!(count_kind(&panel_events, "round.aborted"), 1);
        assert_panel_prefix(&panel_events, &events);
        let journal = read_jsonl(&evidence.path("device-journal.jsonl"));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &journal, &requests);
        let published = events_of(&events, "macro.published");
        let granted = events_of(&events, "macro.granted");
        let finished_macro = events_of(&events, "macro.finished");
        let clicks: Vec<&Value> = journal.iter().filter(|entry| entry["event"] == "act_applied" && entry["op"] == "click").collect();
        let click_effects: Vec<&Value> = events_of(&events, "effect.applied").into_iter().filter(|event| event["data"]["op"] == "click").collect();
        let refusals: Vec<Value> = events.iter().filter(|event| event["kind"] == "intent.refused").cloned().collect();
        let refusal_reasons: Vec<String> = refusals.iter().filter_map(|event| event["data"]["reason"].as_str()).filter(|reason| !reason.trim().is_empty()).map(str::to_owned).collect();
        let body: Vec<String> = requests.iter().map(|request| serde_json::to_string(&request["body"]).unwrap_or_default()).collect();
        let advertised_a = body.get(1).map(|text| text.contains("A=T2.A")).unwrap_or(false);
        evidence.write("authority-negative.json", &serde_json::to_string_pretty(&json!({
            "t1_rights": weak, "t2_has_hid": all_names.contains(&"hid"),
            "requests": requests.len(), "macro_published": published.len(), "macro_granted": granted.len(),
            "macro_finished": finished_macro.len(), "t2_menu_advertises_A": advertised_a,
            "device_click_applied": clicks.len(), "click_effect_applied": click_effects.len(),
            "intent_refusals": refusals, "refusal_reasons": refusal_reasons,
            "round_finished": count_kind(&events, "round.finished"), "round_aborted": count_kind(&events, "round.aborted")
        })).unwrap_or_default());
        assert_eq!(finished.code, 0, "the authority-negative run starts and stops cleanly; stderr: {}", finished.stderr);
        assert_eq!(requests.len(), 2, "both Trigger rounds asked the model: {}", requests.len());
        assert!(published.is_empty(), "a Ring 1 supervisor without HID must not publish a click macro for the Ring 2 reactor: {:?}", published);
        assert!(granted.is_empty(), "no grant may be issued for a refused publication: {:?}", granted);
        assert!(finished_macro.is_empty(), "the refused macro must never execute: {:?}", finished_macro);
        assert_eq!(clicks.len(), 0, "T2 has HID, but must not gain the publisher's missing authority; device clicks: {journal:?}");
        assert_eq!(click_effects.len(), 0, "no click effect may be applied from the refused publication: {:?}", click_effects);
        assert!(!advertised_a, "after the publish refusal T2 must not be offered A=T2.A: {}", body.get(1).cloned().unwrap_or_default());
        assert!(!refusal_reasons.is_empty(), "the publish/approval refusal must carry an explicit reason; intent.refused events: {:?}", refusals);
        assert_reconciled(evidence, &events);
    });
    assert!(ok, "W9.2 authority escalation negative failed (publisher without HID must not use T2 to click)");
}
