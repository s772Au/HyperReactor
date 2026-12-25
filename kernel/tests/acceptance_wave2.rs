//! P10 E1: wave2 process-level acceptance through the real hr-host binary.
//!
//! Each case launches env!("CARGO_BIN_EXE_hr-host") as a child process with a
//! formal JSON configuration, a loopback HTTP mock model server that records
//! the exact outbound request body bytes, the synthetic stdio adapter from
//! tests/fixtures, a durable archive under the evidence directory and
//! --self-test. Assertions inspect the real requests, bus JSONL, device
//! adapter journal, process exit status and stdout/stderr, never an in-process
//! Host wrapper. The mock server keeps the existing strict function-call gate
//! (a scripted function is emitted only when that request declares it and
//! tool_choice allows it); no product code or tool-schema rule is relaxed.
//!
//! Evidence: HRT_WAVE2_EVIDENCE_DIR selects the destination case root.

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

const FAR: u64 = 9_000_000_000_000_000;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("kernel lives inside the repository").to_path_buf()
}
fn host_bin() -> PathBuf { PathBuf::from(env!("CARGO_BIN_EXE_hr-host")) }
fn adapter_fixture_wave2() -> PathBuf { repo().join("kernel/tests/fixtures/wave2-device-adapter.mjs") }
fn text(path: &Path) -> String { path.to_string_lossy().into_owned() }
fn uniq(tag: &str) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("wave2-{tag}-{}-{nanos}", std::process::id())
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
        if src.is_dir() { copy_tree(&src, &dst); } else { let _ = fs::copy(&src, &dst); }
    }
}

struct Evidence {
    name: String,
    dir: PathBuf,
    copy_to: Option<PathBuf>,
}
impl Evidence {
    fn new(name: &str) -> Self {
        let dir = target_root().join("wave2-acceptance").join(uniq(name));
        fs::create_dir_all(&dir).expect("create case directory");
        let copy_to = std::env::var_os("HRT_WAVE2_EVIDENCE_DIR").map(|base| PathBuf::from(base).join(name));
        Self { name: name.to_owned(), dir, copy_to }
    }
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

fn uri_encode(input: &str) -> String {
    let mut out = String::new();
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') { out.push(byte as char); }
        else { out.push_str(&format!("%{byte:02X}")); }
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
    fn sse(text: String) -> Self { Self { before: None, sse: Some(text), close: false, hold: false } }
}
fn sse_frame(name: &str, data: &Value) -> String {
    format!("event: {name}\ndata: {}\n\n", serde_json::to_string(data).expect("JSON"))
}
fn completed_event() -> MockEvent {
    MockEvent::sse(sse_frame("response.completed", &json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":12,"output_tokens":3}}})))
}
fn text_event(delta: &str) -> MockEvent {
    MockEvent::sse(sse_frame("response.output_text.delta", &json!({"type":"response.output_text.delta","delta":delta})))
}
fn tool_call(index: usize, name: &str, args: &Value) -> Vec<MockEvent> {
    let call_id = format!("wave2_call_{index}");
    let item_id = format!("wave2_fc_{index}");
    let arguments = serde_json::to_string(args).expect("JSON arguments");
    let added = json!({"type":"response.output_item.added","output_index":index,"item":{"id":item_id,"type":"function_call","call_id":call_id,"name":name,"arguments":""}});
    let done = json!({"type":"response.function_call_arguments.done","item_id":item_id,"output_index":index,"call_id":call_id,"name":name,"arguments":arguments});
    let item_done = json!({"type":"response.output_item.done","output_index":index,"item":{"id":item_id,"type":"function_call","call_id":call_id,"name":name,"arguments":arguments}});
    vec![
        MockEvent::sse(sse_frame("response.output_item.added", &added)),
        MockEvent::sse(sse_frame("response.function_call_arguments.done", &done)),
        MockEvent::sse(sse_frame("response.output_item.done", &item_done)),
    ]
}

/// Existing acceptance_strict strict gate: function name declared and
/// tool_choice allows it. Never relaxed by this suite.
fn strict_tool_allowed(body: &Value, name: &str) -> bool {
    let declared = body["tools"].as_array().is_some_and(|tools| tools.iter().any(|tool| tool["name"].as_str() == Some(name)));
    if !declared { return false; }
    match &body["tool_choice"] {
        Value::Null => true,
        Value::String(choice) => choice != "none",
        Value::Object(choice) if choice["type"] == "function" => choice.get("name").and_then(Value::as_str).is_some_and(|only| only == name),
        _ => true,
    }
}

struct MockModel {
    addr: String,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<()>>,
}
impl MockModel {
    fn start(evidence: &Evidence, scripts: Vec<Vec<MockEvent>>) -> Self {
        let record_path = evidence.path("mock-requests.jsonl");
        let record = Arc::new(Mutex::new(OpenOptions::new().create(true).write(true).truncate(true).open(&record_path).expect("create request record")));
        let gate_path = evidence.path("strict-gate.jsonl");
        let gate_record = Arc::new(Mutex::new(OpenOptions::new().create(true).write(true).truncate(true).open(&gate_path).expect("create strict gate ledger")));
        let raw_dir = evidence.path("requests");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock model");
        listener.set_nonblocking(true).expect("nonblocking listener");
        let addr = listener.local_addr().expect("mock model address").to_string();
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let next = Arc::new(AtomicUsize::new(0));
        let scripts = Arc::new(scripts);
        let accept = {
            let requests = requests.clone(); let stop = stop.clone(); let record = record.clone();
            let gate_record = gate_record.clone(); let scripts = scripts.clone(); let next = next.clone(); let raw_dir = raw_dir.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let requests = requests.clone(); let stop = stop.clone(); let record = record.clone();
                            let gate_record = gate_record.clone(); let scripts = scripts.clone(); let next = next.clone(); let raw_dir = raw_dir.clone();
                            thread::spawn(move || { handle_http(stream, requests, record, gate_record, scripts, next, stop, raw_dir); });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(2)),
                        Err(_) => break,
                    }
                }
            })
        };
        Self { addr, requests, stop, accept: Some(accept) }
    }
    fn base_url(&self) -> String { format!("http://{}/responses", self.addr) }
    fn requests(&self) -> Vec<Value> { self.requests.lock().unwrap_or_else(PoisonError::into_inner).clone() }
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
    scripts: Arc<Vec<Vec<MockEvent>>>,
    next: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    raw_dir: PathBuf,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok(reader_stream) = stream.try_clone() else { return; };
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
        if let Some((name, value)) = trimmed.split_once(':') { headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned()); }
    }
    let length = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
    let mut body = vec![0u8; length];
    if reader.read_exact(&mut body).is_err() { return; }
    let index = next.fetch_add(1, Ordering::SeqCst);
    let body_text = String::from_utf8_lossy(&body).into_owned();
    let body_value = serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| Value::String(body_text.clone()));
    let _ = fs::create_dir_all(&raw_dir);
    let _ = fs::write(raw_dir.join(format!("{index}.body.raw")), &body);
    let mut safe_headers = serde_json::Map::new();
    for (name, value) in &headers {
        if name == "authorization" {
            safe_headers.insert("authorization_present".to_owned(), json!(true));
            safe_headers.insert("authorization_scheme".to_owned(), json!(value.split_whitespace().next().unwrap_or("")));
        } else { safe_headers.insert(name.clone(), json!(value)); }
    }
    let record_value = json!({
        "index": index, "method": method, "path": path, "headers": Value::Object(safe_headers),
        "body": body_value, "raw_body": body_text, "raw_body_len": body.len(),
        "raw_body_path": format!("requests/{index}.body.raw")
    });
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
    let mut refused = false;
    for event in script {
        if let Some(sse) = &event.sse {
            for line in sse.lines() {
                let Some(raw) = line.strip_prefix("data:") else { continue; };
                let Ok(msg) = serde_json::from_str::<Value>(raw.trim()) else { continue; };
                if msg["type"] != "response.output_item.added" || msg["item"]["type"] != "function_call" { continue; }
                let name = msg["item"]["name"].as_str().unwrap_or("").to_owned();
                let req = &record_value["body"];
                let declared = req["tools"].as_array().and_then(|tools| tools.iter().find(|tool| tool["name"].as_str() == Some(name.as_str())));
                let allowed = strict_tool_allowed(req, &name);
                let decision = json!({
                    "request": index, "tool": name, "allowed": allowed, "declared_in_tools": declared.is_some(),
                    "tool_choice": req.get("tool_choice").cloned().unwrap_or(Value::Null),
                    "declared_tools": req["tools"].as_array().map(|tools| tools.iter().filter_map(|tool| tool["name"].as_str()).collect::<Vec<_>>()).unwrap_or_default(),
                });
                if let Ok(mut ledger) = gate_record.lock() {
                    let _ = writeln!(ledger, "{}", serde_json::to_string(&decision).unwrap_or_default());
                    let _ = ledger.flush();
                }
                eprintln!("WAVE2 STRICT-GATE request={index} tool={name} allowed={allowed}");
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
            if stream.write_all(sse.as_bytes()).is_err() { return; }
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(5));
        }
        if event.close { let _ = stream.shutdown(Shutdown::Both); return; }
        if event.hold { while !stop.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(10)); } return; }
    }
    let _ = stream.flush();
}

struct Running {
    child: Arc<Mutex<Child>>,
    lines: Arc<Mutex<Vec<String>>>,
    stderr: Arc<Mutex<String>>,
    stdout_thread: Option<thread::JoinHandle<()>>,
    stderr_thread: Option<thread::JoinHandle<()>>,
}
impl Running {
    fn start(_evidence: &Evidence, config_path: &Path, extra: &[&str], env: &[(&str, &str)]) -> Self {
        let mut command = Command::new(host_bin());
        // This fixture binds its own HTTP model on 127.0.0.1. Keep synthetic
        // requests on loopback even when the test runner uses a proxy.
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
            command.env_remove(key);
        }
        command.arg("--config").arg(config_path).args(extra).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for (name, value) in env { command.env(name, value); }
        let mut child = command.spawn().expect("hr-host process starts");
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let out = child.stdout.take().expect("stdout piped");
        let collected_lines = lines.clone();
        let stdout_thread = thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) { collected_lines.lock().unwrap_or_else(PoisonError::into_inner).push(line); }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let err = child.stderr.take().expect("stderr piped");
        let collected_err = stderr.clone();
        let stderr_thread = thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                let mut text = collected_err.lock().unwrap_or_else(PoisonError::into_inner);
                text.push_str(&line); text.push('\n');
            }
        });
        Self { child: Arc::new(Mutex::new(child)), lines, stderr, stdout_thread: Some(stdout_thread), stderr_thread: Some(stderr_thread) }
    }
    fn stderr(&self) -> String { self.stderr.lock().unwrap_or_else(PoisonError::into_inner).clone() }
    fn stdout_lines(&self) -> Vec<String> { self.lines.lock().unwrap_or_else(PoisonError::into_inner).clone() }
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
                panic!("host did not finish within {timeout:?}; stderr: {}", self.stderr());
            }
            thread::sleep(Duration::from_millis(15));
        }
    }
    fn kill_tree(&self) {
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        if child.try_wait().ok().flatten().is_some() { return; }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill").args(["/PID", &child.id().to_string(), "/T", "/F"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}
impl Drop for Running { fn drop(&mut self) { self.kill_tree(); } }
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
fn request_text(request: &Value) -> String {
    let mut out = Vec::new();
    if let Some(items) = request["body"]["input"].as_array() {
        for item in items {
            if let Some(content) = item["content"].as_array() {
                for part in content {
                    if let Some(text) = part["text"].as_str() { out.push(text.to_owned()); }
                }
            }
        }
    }
    out.join("\n")
}
fn request_raw(request: &Value) -> &str {
    request["raw_body"].as_str().expect("the exact outbound request bytes were captured")
}
fn parse_after(raw: &str, marker: &str) -> Option<u64> {
    let start = raw.find(marker)? + marker.len();
    let digits = raw[start..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>();
    if digits.is_empty() { None } else { digits.parse().ok() }
}
fn all_rights() -> Value {
    json!(["fire","hid","tts","hud","virtual","commit","revoke","renew","condition","message","frequency","capture","view","inference","signal","run","delegate_frame"])
}
fn basic_grants() -> Value {
    json!([
        {"holder":"self","target":"self","right":"read"},
        {"holder":"self","target":"self","right":"renew"}
    ])
}
fn security_policy() -> Value {
    json!({"rules": {"url_scheme":"off","scene_not_foreground":"off","target_identity":"off","hit_test_missing":"off","unidentified_target":"off"}})
}

fn base_config(
    evidence: &Evidence,
    mock: &MockModel,
    control_path: &Path,
    triggers: Vec<Value>,
    tools_enabled: bool,
    tracking: Option<Value>,
) -> Value {
    evidence.write("key.txt", "wave2-offline-fake-key-not-a-secret\n");
    let mut config = json!({
        "clock": {"start_us": 0},
        "kernel": {"slots": 16, "admission": {"base_rpm": 600, "hard_rpm": 900, "concurrency": 4}},
        "archive": {"path": text(&evidence.path("archive.sqlite"))},
        "device": {
            "kind": "browser", "node": "node", "adapter": text(&adapter_fixture_wave2()),
            "url": format!("synthetic://device?ctl={}", uri_encode(&text(control_path))),
            "headless": true, "wake_poll_us": 500, "idle_poll_us": 2000
        },
        "model": {
            "kind": "http", "provider": "wave2-mock", "base_url": mock.base_url(),
            "model": "wave2-model", "key_file": "key.txt", "effort": "low", "max_output": 512
        },
        "programs": {"trusted": ["kernel"], "pool_long_workers": 4, "call_timeout_ms": 3000},
        "preroll": {"lead_us": 500000},
        "tools": {"enabled": tools_enabled},
        "obs": {"dir": text(&evidence.path("obs")), "bus_capacity": 4096},
        "panel": {"port": 0},
        "security": {"policy": security_policy()},
        "triggers": triggers
    });
    if let Some(tracking) = tracking { config["tracking"] = tracking; }
    config
}
fn write_config(evidence: &Evidence, config: &Value) -> PathBuf { evidence.write_json("config.json", config) }
fn write_control(evidence: &Evidence, value: &Value) -> PathBuf { evidence.write_json("device-control.json", value) }

fn model_trigger(
    ring: &str,
    source: Value,
    max_fires: u32,
    renew_mode: &str,
    _grace: bool,
    blocks: Value,
    core: bool,
    tail: &[&str],
    actions: &[&str],
    expires_at_us: u64,
) -> Value {
    json!({
        "ring": ring,
        "owner": "host",
        "anchor": "base",
        "rights": all_rights(),
        "root_grants": basic_grants(),
        "source": source,
        "schedule": {"priority": 1, "missed": "skip"},
        "limits": {"max_fires": max_fires, "expires_at_us": expires_at_us, "budget": {"rpm_class": if source["kind"] == "periodic" { "reserved" } else { "shared" }}},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions", "effort": "low"},
        "input": {"blocks": blocks, "tools": {"core": core, "tail": tail}},
        "capture": {"feeds": []},
        "output": {"actions": actions, "free_text": true},
        "lifecycle": {"renew_mode": renew_mode, "grace": false, "enabled": true}
    })
}

fn diagnostics(evidence: &Evidence, finished: &Finished, requests: &[Value]) {
    evidence.write("stdout.txt", &finished.stdout);
    evidence.write("stderr.txt", &finished.stderr);
    evidence.write("exit.json", &serde_json::to_string_pretty(&json!({"code": finished.code})).unwrap_or_default());
    evidence.write("mock-requests.pretty.json", &serde_json::to_string_pretty(requests).unwrap_or_default());
    let events_path = evidence.path("obs/events.jsonl");
    if events_path.exists() {
        let events = read_jsonl(&events_path);
        evidence.write("events.pretty.json", &serde_json::to_string_pretty(&events).unwrap_or_default());
    }
    let journal_path = evidence.path("device-journal.jsonl");
    if journal_path.exists() {
        let journal = read_jsonl(&journal_path);
        evidence.write("device-journal.pretty.json", &serde_json::to_string_pretty(&journal).unwrap_or_default());
    }
    if let Ok(summary) = std::panic::catch_unwind(|| finished.summary()) {
        evidence.write_json("summary.json", &summary);
    }
}

fn run_case(name: &str, body: impl FnOnce(&Evidence) + std::panic::UnwindSafe) -> bool {
    let evidence = Evidence::new(name);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&evidence)));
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
    if let Err(payload) = &result {
        let detail = payload.downcast_ref::<&str>().map(|s| (*s).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".to_owned());
        evidence.write("failure.txt", &detail);
    }
    let _ = evidence.write("case-status.txt", &format!(
        "case: {name}\nstatus: {}\nstrict_gate_calls: {}\nstrict_gate_refused: {}\n",
        if passed { "pass" } else { "fail" }, gate.len(), refused.len()
    ));
    evidence.collect();
    if !refused.is_empty() { println!("WAVE2 STRICT GATE REFUSED: {name}: {}", serde_json::to_string(&refused).unwrap_or_default()); }
    println!("WAVE2 CASE {}: {name}", if passed { "PASS" } else { "FAIL" });
    passed
}

fn archive_files_contain(evidence: &Evidence, needle: &str) -> bool {
    let archive = evidence.path("archive.sqlite");
    assert!(archive.exists(), "the durable archive was written: {}", archive.display());
    let mut found = false;
    for suffix in ["", "-wal", "-shm"] {
        let candidate = PathBuf::from(format!("{}{suffix}", archive.display()));
        if let Ok(bytes) = fs::read(&candidate) {
            if bytes.windows(needle.len()).any(|window| window == needle.as_bytes()) { found = true; }
        }
    }
    found
}
fn periodic_source(first_ms: u64, period_ms: u64) -> Value {
    json!({"kind":"periodic","first_ms":first_ms,"period_ms":period_ms})
}
fn adapter_control(evidence: &Evidence) -> Value {
    json!({
        "journal": text(&evidence.path("device-journal.jsonl")),
        "viewport": {"w":64,"h":48,"dpr":1}
    })
}
fn process(evidence: &Evidence, config: &Value, self_test_seconds: u64) -> Running {
    let path = write_config(evidence, config);
    let seconds = self_test_seconds.to_string();
    Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &[("HRT_SELF_TEST_SECONDS", seconds.as_str())])
}
#[test]
fn p01_real_requests_clock_updates_without_volatile_history_or_duplicate() {
    let ok = run_case("p01_clock_process", |evidence| {
        let control = write_control(evidence, &adapter_control(evidence));
        let mock = MockModel::start(evidence, vec![
            vec![text_event("FIRST_OUTPUT"), completed_event()],
            vec![completed_event()],
        ]);
        let blocks = json!([{"kind":"text","text":"P01 real process: record a short observation."}]);
        let mut trigger = model_trigger("system", periodic_source(100, 500), 2, "auto", true, blocks, true, &[], &[], FAR);
        trigger["anchor"] = json!("self");
        let config = base_config(evidence, &mock, &control, vec![trigger], false, None);
        let mut host = process(evidence, &config, 3);
        let finished = host.wait(Duration::from_secs(30));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &requests);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let journal = read_jsonl(&evidence.path("device-journal.jsonl"));
        assert_eq!(finished.code, 0, "hr-host exits cleanly; stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped", "{summary}");
        assert_eq!(summary["model"]["requests"], 2, "two finite periodic rounds: {summary}");
        assert_eq!(summary["rounds"], 2, "{summary}");
        assert_eq!(requests.len(), 2, "real loopback model received exactly two requests: {}", requests.len());
        let raw0 = request_raw(&requests[0]);
        let raw1 = request_raw(&requests[1]);
        assert_eq!(raw0.matches("[HR_CLOCK]").count(), 1, "first request carries exactly one volatile clock: {raw0}");
        assert_eq!(raw1.matches("[HR_CLOCK]").count(), 1, "second request carries exactly one volatile clock: {raw1}");
        let c0 = parse_after(raw0, "[HR_CLOCK] now_ms=").expect("round1 clock ms");
        let c1 = parse_after(raw1, "[HR_CLOCK] now_ms=").expect("round2 clock ms");
        assert!(c1 > c0, "the real process clock advanced: c0={c0} c1={c1}");
        assert!(!raw0.contains("[SYS_GRACE]"));
        assert!(!raw1.contains("[SYS_GRACE]"));
        assert!(!raw1.contains(&format!("[HR_CLOCK] now_ms={c0}")), "previous request clock was not committed into history");
        assert!(request_text(&requests[1]).contains("FIRST_OUTPUT"), "the second request reads committed model output: {}", request_text(&requests[1]));
        assert_eq!(raw1.matches("FIRST_OUTPUT").count(), 1, "committed output appears once, with no fabricated duplicate history");
        assert_eq!(count_kind(&events, "round.started"), 2, "events: {:?}", kinds(&events));
        assert_eq!(count_kind(&events, "round.finished"), 2, "events: {:?}", kinds(&events));
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no malformed or failed round");
        assert!(count_journal(&journal, "adapter_start") >= 1, "the real stdio adapter started: {journal:?}");
        assert!(!archive_files_contain(evidence, "[HR_CLOCK]"), "clock leaked into archive bytes");
        assert!(!archive_files_contain(evidence, "[SYS_GRACE]"), "grace reminder leaked into archive bytes");
        assert!(!archive_files_contain(evidence, "[TG_AGING]"), "aging warning leaked into archive bytes");
    });
    assert!(ok, "P01 process-level clock case failed");
}

#[test]
fn p02_real_grace_confirmation_request_has_only_grace_not_aging() {
    let ok = run_case("p02_grace_process", |evidence| {
        let control = write_control(evidence, &adapter_control(evidence));
        let mock = MockModel::start(evidence, vec![vec![completed_event()], vec![completed_event()]]);
        let blocks = json!([{"kind":"text","text":"P02 real process: Grace confirmation semantics."}]);
        let trigger = model_trigger("reactor", periodic_source(200, 100000), 2, "explicit", true, blocks, true, &[], &[], FAR);
        let config = base_config(evidence, &mock, &control, vec![trigger], false, None);
        let mut host = process(evidence, &config, 2);
        let finished = host.wait(Duration::from_secs(30));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &requests);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        assert_eq!(finished.code, 0, "hr-host exits cleanly; stderr: {}", finished.stderr);
        assert_eq!(requests.len(), 2, "exactly one normal round plus one real Grace round: {}", requests.len());
        let raw0 = request_raw(&requests[0]);
        let raw1 = request_raw(&requests[1]);
        assert!(!raw0.contains("[SYS_GRACE]"), "normal round has no Grace anti-mis-stop text: {raw0}");
        assert_eq!(raw0.matches("[HR_CLOCK]").count(), 1, "normal round has the volatile clock");
        assert_eq!(raw1.matches("[SYS_GRACE]").count(), 1, "Grace request has exactly one Grace reminder: {raw1}");
        assert!(!raw1.contains("[TG_AGING]"), "Grace suppresses the periodic aging warning: {raw1}");
        assert_eq!(raw1.matches("[HR_CLOCK]").count(), 1, "Grace carries exactly one volatile clock: {raw1}");
        for needle in [
            "only confirmation round",
            "automatically stops",
            "tg stop",
            "otherwise continue with an action or renew",
            "Renew does not add fires or lifetime",
        ] {
            assert!(raw1.contains(needle), "real Grace request missing {needle:?}: {raw1}");
        }
        assert!(parse_after(raw1, "[HR_CLOCK] now_ms=").is_some(), "Grace real clock present in actual bytes");
        assert_eq!(count_kind(&events, "round.started"), 2, "events: {:?}", kinds(&events));
        assert_eq!(count_kind(&events, "round.finished"), 2, "events: {:?}", kinds(&events));
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no malformed/aborted Grace round");
        assert!(!archive_files_contain(evidence, "[SYS_GRACE]"), "Grace reminder leaked into archive bytes");
        assert!(!archive_files_contain(evidence, "[HR_CLOCK]"), "Grace clock leaked into archive bytes");
    });
    assert!(ok, "P02 process-level Grace case failed");
}

#[test]
fn p02_real_periodic_max_fires_aging_warns_then_stays_silent_after_exhaustion() {
    let ok = run_case("p02_aging_max_process", |evidence| {
        let control = write_control(evidence, &adapter_control(evidence));
        let mock = MockModel::start(evidence, vec![vec![completed_event()]]);
        let blocks = json!([{"kind":"text","text":"P02 real process: periodic finite max_fires aging."}]);
        let mut trigger = model_trigger("reactor", periodic_source(100, 250), 5, "auto", true, blocks, true, &[], &[], FAR);
        // This case asserts a serial sequence of five aged max_fires rounds.
        // The default periodic ceiling is four concurrent LLM rounds; under a
        // slow or loaded start, round two may legitimately overlap round one.
        // Follow=true then correctly aborts the stale-base loser, but that makes
        // the number of committed/finished rounds timing-dependent. Require one
        // in-flight round here so the five expected rounds are serialized by the
        // Trigger contract itself. Keep all five committed/finished, zero aborted,
        // five fired/requests and exact aging-text assertions below unchanged.
        trigger["schedule"]["max_inflight"] = json!(1);
        let config = base_config(evidence, &mock, &control, vec![trigger], false, None);
        let mut host = process(evidence, &config, 3);
        let finished = host.wait(Duration::from_secs(30));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &requests);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        assert_eq!(finished.code, 0, "hr-host exits cleanly; stderr: {}", finished.stderr);
        assert_eq!(requests.len(), 5, "max_fires=5 yields exactly five real requests and stops: {}", requests.len());
        for (round, request) in requests.iter().enumerate() {
            let raw = request_raw(request);
            assert_eq!(raw.matches("[HR_CLOCK]").count(), 1, "round {} one clock: {raw}", round + 1);
            assert!(!raw.contains("[SYS_GRACE]"), "auto periodic round {} is not Grace: {raw}", round + 1);
            let aging = raw.matches("[TG_AGING]").count();
            if round < 2 {
                assert_eq!(aging, 0, "round {} is below the aging threshold: {raw}", round + 1);
            } else {
                assert_eq!(aging, 1, "round {} carries exactly one well-formed aging warning: {raw}", round + 1);
                assert!(raw.contains("[TG_AGING] id="), "round {} aging names its source: {raw}", round + 1);
                assert!(raw.contains(&format!("fires={round}/5")), "round {} aging fire counts: {raw}", round + 1);
                assert!(raw.contains(&format!("remaining={}", 5 - round)), "round {} aging remaining: {raw}", round + 1);
                let ttl = parse_after(raw, "ttl_ms=").expect("aging warning carries real TTL");
                assert!(ttl > 3000, "TTL is far from expiry in max-fires case: {ttl}");
            }
            assert!(!raw.contains("[[HR_CLOCK]"), "malformed doubled marker in round {}: {raw}", round + 1);
            assert!(!raw.contains("[[TG_AGING]"), "malformed doubled aging marker in round {}: {raw}", round + 1);
        }
        assert_eq!(count_kind(&events, "round.started"), 5, "events: {:?}", kinds(&events));
        assert_eq!(count_kind(&events, "round.finished"), 5, "events: {:?}", kinds(&events));
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no malformed/aborted round");
        assert!(!archive_files_contain(evidence, "[TG_AGING]"), "aging warning leaked into archive bytes");
        assert!(!archive_files_contain(evidence, "[HR_CLOCK]"), "clock leaked into archive bytes");
        let summary = finished.summary();
        assert_eq!(summary["model"]["requests"], 5, "{summary}");
        assert_eq!(summary["rounds"], 5, "{summary}");
    });
    assert!(ok, "P02 process-level max-fires aging case failed");
}

#[test]
fn p02_real_periodic_ttl_warning_decreases_and_expiry_is_silent() {
    let ok = run_case("p02_aging_ttl_process", |evidence| {
        let control = write_control(evidence, &adapter_control(evidence));
        let mock = MockModel::start(evidence, vec![vec![completed_event()]]);
        let blocks = json!([{"kind":"text","text":"P02 real process: periodic TTL aging boundary and silent expiry."}]);
        // The process clock starts at 0 and grows with wall time; expiry is an
        // absolute host-clock instant. Warnings begin when TTL <= 3000ms.
        let trigger = model_trigger("reactor", periodic_source(900, 250), 100, "auto", true, blocks, true, &[], &[], 4_200_000);
        let config = base_config(evidence, &mock, &control, vec![trigger], false, None);
        let mut host = process(evidence, &config, 6);
        // The process clock origin precedes self-test by startup time. At wall
        // 4.9s the 4.2s expiry is already past; stay alive past 5.6s to prove
        // the expired periodic source makes no further model request.
        thread::sleep(Duration::from_millis(4900));
        let before_expiry_silence = mock.requests().len();
        thread::sleep(Duration::from_millis(700));
        let after_expiry_silence = mock.requests().len();
        let finished = host.wait(Duration::from_secs(20));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &requests);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        assert_eq!(finished.code, 0, "hr-host exits cleanly; stderr: {}", finished.stderr);
        assert_eq!(before_expiry_silence, after_expiry_silence, "no model request after TTL expiry");
        assert_eq!(requests.len(), after_expiry_silence, "no model request after TTL expiry until exit");
        assert!(requests.len() >= 5, "multiple real periodic requests occurred: {}", requests.len());
        assert!(requests.len() <= 16, "bounded by expiry schedule, not an unbounded loop: {}", requests.len());
        let mut ttl_values = Vec::new();
        let mut first_warning_round = None;
        for (round, request) in requests.iter().enumerate() {
            let raw = request_raw(request);
            assert_eq!(raw.matches("[HR_CLOCK]").count(), 1, "round {} one clock", round + 1);
            assert!(!raw.contains("[SYS_GRACE]"), "auto periodic round {} is not Grace", round + 1);
            let aging = raw.matches("[TG_AGING]").count();
            assert!(aging <= 1, "no malformed duplicate aging in round {}: {raw}", round + 1);
            assert!(!raw.contains("[[TG_AGING]"), "malformed doubled aging marker in round {}: {raw}", round + 1);
            if aging == 1 {
                let ttl = parse_after(raw, "ttl_ms=").expect("aging line carries ttl_ms");
                assert!((1..=3000).contains(&ttl), "round {} warning TTL is at/below the 3000ms boundary and positive: {ttl}", round + 1);
                assert!(raw.contains("[TG_AGING] id="), "aging names source: {raw}");
                assert!(raw.contains(&format!("fires={round}/100")), "aging fire counts: {raw}");
                let previous = *ttl_values.last().unwrap_or(&u64::MAX);
                assert!(ttl <= previous, "TTL warning decreases over time: prev={previous} now={ttl}");
                ttl_values.push(ttl);
                first_warning_round.get_or_insert(round);
            } else {
                assert!(first_warning_round.is_none(), "after the first TTL warning every later request still warns: round {}: {raw}", round + 1);
            }
        }
        assert!(first_warning_round.is_some(), "real requests reached the TTL warning boundary");
        let first_warning = first_warning_round.unwrap();
        assert!(first_warning >= 1, "the first warning is not fabricated on the earliest request");
        assert!(ttl_values.len() >= 3, "real process sampled several decreasing TTL warnings: {ttl_values:?}");
        assert_eq!(count_kind(&events, "round.started"), requests.len(), "events: {:?}", kinds(&events));
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no malformed/aborted periodic round");
        assert!(!archive_files_contain(evidence, "[TG_AGING]"), "TTL aging warning leaked into archive bytes");
        assert!(!archive_files_contain(evidence, "[HR_CLOCK]"), "clock leaked into archive bytes");
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped", "{summary}");
        assert_eq!(summary["model"]["requests"].as_u64().unwrap_or(u64::MAX), requests.len() as u64, "{summary}");
    });
    assert!(ok, "P02 process-level TTL aging/expiry case failed");
}

fn track_schema(request: &Value) -> Value {
    request["body"]["tools"].as_array().and_then(|tools| tools.iter().find(|tool| tool["name"] == "track")).cloned()
        .unwrap_or_else(|| panic!("the actual model request offers the track tool: {}", serde_json::to_string(&request["body"]["tools"]).unwrap_or_default()))
}

#[test]
fn p04_real_hr_host_default_tracking_enum_and_unknown_algorithm_zero_effect() {
    let ok = run_case("p04_tracking_default_process", |evidence| {
        let control = write_control(evidence, &adapter_control(evidence));
        let mut script = tool_call(0, "track", &json!({"name":"go","algorithm":"does_not_exist"}));
        script.push(completed_event());
        let mock = MockModel::start(evidence, vec![script]);
        let blocks = json!([{"kind":"text","text":"P04 real process: inspect host-published tracking enum and reject an unknown algorithm."}]);
        let trigger = model_trigger("reactor", periodic_source(100, 1000), 1, "auto", true, blocks, true, &["track"], &["track"], FAR);
        let config = base_config(evidence, &mock, &control, vec![trigger], true, None);
        let mut host = process(evidence, &config, 2);
        let finished = host.wait(Duration::from_secs(30));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &requests);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let journal = read_jsonl(&evidence.path("device-journal.jsonl"));
        assert_eq!(finished.code, 0, "hr-host exits cleanly; stderr: {}", finished.stderr);
        assert_eq!(requests.len(), 1, "one real model request: {}", requests.len());
        let schema = track_schema(&requests[0]);
        let enum_values = schema["parameters"]["properties"]["algorithm"]["enum"].as_array()
            .unwrap_or_else(|| panic!("tools.track.parameters.algorithm.enum is exposed: {schema}"));
        assert_eq!(Value::Array(enum_values.clone()), json!(["last_position", "constant_velocity"]),
            "default formal config publishes both builtins to the model schema: {schema}");
        assert_eq!(schema["parameters"]["properties"]["method"]["enum"], json!(["last_position", "constant_velocity"]));
        assert_eq!(schema["parameters"]["properties"]["version"]["minimum"], json!(1));
        let rejected = events_of(&events, "track.algorithm.rejected");
        assert_eq!(rejected.len(), 1, "unknown algorithm is rejected by the live host registry: {:?}", kinds(&events));
        assert_eq!(rejected[0]["data"]["code"], "unknown_algorithm", "{}", rejected[0]["data"]);
        assert!(events_of(&events, "track.algorithm.selected").is_empty(), "no selected event for a refused algorithm");
        assert_eq!(count_kind(&events, "effect.dispatched"), 0, "zero device effects for refused algorithm");
        assert_eq!(count_journal(&journal, "act_received"), 0, "adapter received zero acts: {journal:?}");
        assert!(count_kind(&events, "round.aborted") <= 1, "a refused track tool program round may abort without effects, but no unrelated abort");
        assert_eq!(count_kind(&events, "round.finished"), 1, "the model round finishes cleanly");
        assert_eq!(count_kind(&events, "round.committed"), 1, "the model round commits with a refused tool result, zero effects");
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped", "{summary}");
        assert_eq!(summary["effects"]["applied"], 0, "{summary}");
    });
    assert!(ok, "P04 process-level default tracking enum/unknown rejection case failed");
}

#[test]
fn p04_real_hr_host_dynamic_disabled_enum_and_disabled_algorithm_zero_effect() {
    let ok = run_case("p04_tracking_dynamic_process", |evidence| {
        let control = write_control(evidence, &adapter_control(evidence));
        let mut script = tool_call(0, "track", &json!({"name":"go","algorithm":"constant_velocity"}));
        script.push(completed_event());
        let mock = MockModel::start(evidence, vec![script]);
        let blocks = json!([{"kind":"text","text":"P04 real process: disabled algorithm is absent from the dynamic enum and refused at execution."}]);
        let trigger = model_trigger("reactor", periodic_source(100, 1000), 1, "auto", true, blocks, true, &["track"], &["track"], FAR);
        let tracking = json!({
            "algorithms": [
                {"name":"last_position","version":1,"kind":"builtin","enabled":true},
                {"name":"constant_velocity","version":1,"kind":"builtin","enabled":false},
                {"name":"ghost_rust","version":1,"kind":"trusted_rust","enabled":true}
            ],
            "default": {"name":"last_position","version":1}
        });
        let config = base_config(evidence, &mock, &control, vec![trigger], true, Some(tracking));
        let mut host = process(evidence, &config, 2);
        let finished = host.wait(Duration::from_secs(30));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &requests);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let journal = read_jsonl(&evidence.path("device-journal.jsonl"));
        assert_eq!(finished.code, 0, "hr-host exits cleanly; stderr: {}", finished.stderr);
        assert_eq!(requests.len(), 1, "one real model request: {}", requests.len());
        let schema = track_schema(&requests[0]);
        assert_eq!(schema["parameters"]["properties"]["algorithm"]["enum"], json!(["last_position"]),
            "the per-round schema reflects live enabled/available algorithms, not the static builtin list: {schema}");
        let rejected = events_of(&events, "track.algorithm.rejected");
        assert_eq!(rejected.len(), 1, "disabled algorithm call reaches host rejection: {:?} kinds={:?}", rejected, kinds(&events));
        assert_eq!(rejected[0]["data"]["code"], "algorithm_disabled", "{}", rejected[0]["data"]);
        assert!(events_of(&events, "track.algorithm.selected").is_empty());
        assert_eq!(count_kind(&events, "effect.dispatched"), 0, "zero device effects for disabled algorithm");
        assert_eq!(count_journal(&journal, "act_received"), 0, "adapter received zero acts: {journal:?}");
        assert_eq!(count_kind(&events, "round.finished"), 1, "the model round finishes cleanly");
        assert!(count_kind(&events, "round.aborted") <= 1, "a refused track tool program round may abort without effects, but no unrelated abort");
        assert_eq!(count_kind(&events, "round.committed"), 1, "the model round commits with a refused tool result, zero effects");
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped", "{summary}");
        assert_eq!(summary["effects"]["applied"], 0, "{summary}");
    });
    assert!(ok, "P04 process-level dynamic enum/disabled rejection case failed");
}

#[test]
fn p07_real_hr_host_frame_change_samples_locally_then_requests_clicks_and_new_frame() {
    let ok = run_case("p07_frame_change_process", |evidence| {
        let change_signal = evidence.path("change.signal");
        let mut control = adapter_control(evidence);
        control["change_file"] = json!(text(&change_signal));
        let control = write_control(evidence, &control);
        // The first real scene observation only establishes the baseline; it is
        // not a startup model anchor (P07 real-Chrome finding). Once a local
        // pixel change settles, exactly one model request carries the scripted
        // click.
        let mut changed_script = tool_call(0, "click", &json!({"x":20,"y":20}));
        changed_script.push(completed_event());
        let mock = MockModel::start(evidence, vec![changed_script]);
        let blocks = json!([{"kind":"text","text":"P07 real process: describe and click after the visible change."}]);
        let mut trigger = model_trigger(
            "reactor",
            json!({"kind":"frame_change","frame_change":{"feed":1,"settle_ms":150,"max_wait_ms":600,"cooldown_ms":100,"noise_filter":"standard"}}),
            10,
            "auto",
            true,
            blocks,
            true,
            &["click"],
            &["click"],
            FAR,
        );
        trigger["capture"] = json!({"feeds": [{
            "id": 1,
            "window": {"latest": {"count": 1, "max_age_ms": 1000}},
            "formats": ["raw"],
            "scale": "css"
        }]});
        let config = base_config(evidence, &mock, &control, vec![trigger], false, None);
        let mut host = process(evidence, &config, 6);
        let journal_path = evidence.path("device-journal.jsonl");
        // Wait until the real local watcher has sampled its initial baseline.
        let baseline_deadline = Instant::now() + Duration::from_secs(5);
        let mut baseline_samples = 0usize;
        while Instant::now() < baseline_deadline {
            baseline_samples = read_jsonl(&journal_path).iter().filter(|entry| entry["event"] == "change_capture" && entry["changed"] == false).count();
            if baseline_samples >= 3 { break; }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(baseline_samples >= 3, "the real adapter saw local baseline sampling: {baseline_samples} samples; {}", host.stderr());
        assert_eq!(mock.requests().len(), 0, "initial scene observation only establishes the baseline; no startup anchor request: {}", host.stderr());
        assert_eq!(count_journal(&read_jsonl(&journal_path), "act_received"), 0, "baseline sampling performs no action");

        // From the established baseline, three seconds of local sampling on
        // the static synthetic page must make no model request.
        thread::sleep(Duration::from_millis(3000));
        assert_eq!(mock.requests().len(), 0, "3s of static local sampling after the baseline makes no model request: {}", host.stderr());
        let journal_static = read_jsonl(&journal_path);
        let raw_static: Vec<&Value> = journal_static.iter().filter(|entry| entry["event"] == "change_capture").collect();
        assert!(raw_static.len() >= 5, "the real adapter saw local raw sampling while static: {} entries", raw_static.len());
        assert!(raw_static.iter().all(|entry| entry["changed"] == false), "all static samples are the baseline pattern");
        let events_static = read_jsonl(&evidence.path("obs/events.jsonl"));
        assert_eq!(count_kind(&events_static, "round.started"), 0, "no model round exists before the settled pixel change");
        let static_changes = events_of(&events_static, "frame.change");
        assert_eq!(static_changes.len(), 0, "initial baseline and static sampling emit no frame.change: {static_changes:?}");

        // Gated page change: only local raw samples change; no scene event.
        evidence.write("change.signal", "go");
        let deadline = Instant::now() + Duration::from_secs(4);
        while mock.requests().len() < 1 && Instant::now() < deadline { thread::sleep(Duration::from_millis(20)); }
        assert_eq!(mock.requests().len(), 1, "one settled local change asks the real model exactly once: {}", host.stderr());
        let finished = host.wait(Duration::from_secs(20));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &requests);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let journal = read_jsonl(&journal_path);
        assert_eq!(finished.code, 0, "hr-host exits cleanly; stderr: {}", finished.stderr);
        assert_eq!(requests.len(), 1, "no second pixel-change request while the changed frame stays settled: {}", requests.len());
        let raw_request = request_raw(&requests[0]);
        assert_eq!(raw_request.matches("[HR_CLOCK]").count(), 1, "P07 changed-frame model request still has volatile clock");
        assert!(raw_request.contains("P07 real process: describe and click after the visible change."), "configured prompt reached real request");
        assert!(raw_request.contains("data:image/"), "the changed watcher frame is carried as media in the real model request: {}", &raw_request[..raw_request.len().min(1000)]);
        let changes = events_of(&events, "frame.change");
        assert_eq!(changes.len(), 1, "one merged local settled change observation: {:?}", kinds(&events));
        let changed: Vec<&&Value> = changes.iter().filter(|event| event["data"]["reason"] == "settled").collect();
        assert_eq!(changed.len(), 1, "exactly one settled change emission: {changes:?}");
        assert_eq!(changed[0]["data"]["forced"], false);
        assert_eq!(changed[0]["data"]["settled"], true);
        assert_eq!(changed[0]["data"]["algorithm"], "hr-change-tile-v1");
        assert_eq!(changed[0]["data"]["algorithm_version"], 1);
        assert_eq!(changed[0]["data"]["bboxes"], json!([{"x":8,"y":8,"width":12,"height":12}]));
        assert!(changed[0]["data"]["captured_us"].as_u64().is_some(), "settled change carries the post-change capture timestamp");
        let raw_changed: Vec<&Value> = journal.iter().filter(|entry| entry["event"] == "change_capture" && entry["changed"] == true).collect();
        assert!(!raw_changed.is_empty(), "the adapter sampled new changed raw frames after the gate: {journal:?}");
        assert_eq!(count_journal(&journal, "act_received"), 1, "only the post-change model action reached the real synthetic adapter once: {journal:?}");
        assert_eq!(count_journal(&journal, "act_applied"), 1, "the click was applied once after the changed frame request");
        assert_eq!(count_kind(&events, "effect.dispatched"), 1, "one effect dispatched");
        assert_eq!(count_kind(&events, "effect.applied"), 1, "one effect applied");
        assert_eq!(count_kind(&events, "round.started"), 1, "only the changed-frame round");
        assert_eq!(count_kind(&events, "round.finished"), 1);
        assert_eq!(count_kind(&events, "round.aborted"), 0);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], "stopped", "{summary}");
        assert_eq!(summary["model"]["requests"], 1, "{summary}");
        assert_eq!(summary["effects"]["applied"], 1, "{summary}");
        let _ = raw_changed;
    });
    assert!(ok, "P07 process-level frame_change case failed");
}
