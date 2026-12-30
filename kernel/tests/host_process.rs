//! End-to-end tests of the `hr-host` process.
//!
//! Every test starts the real binary. The device tests drive the Playwright
//! adapter headless on a local fixture or a blank viewport. No test opens a network
//! connection to anything but the host's own loopback panel, and no test
//! calls a model: the model section is either absent, a scripted model, or
//! an HTTP provider whose Triggers never fire.
//!
//! What each test covers:
//!
//! * `a_pure_program_configuration_runs_and_stops_gracefully` — `model: null`,
//!   zero model rounds by the kernel's own admission counters, a Kernel
//!   Program round that reaches the device, a flushed JSONL file, exit code 0.
//! * `the_panel_serves_the_default_view_and_stops_the_host` — panel reachable,
//!   no raw data by default, `POST /estop` without the header refused, with
//!   the header an emergency stop and exit code 3.
//! * `a_model_key_never_leaves_the_process` — the key from the environment and
//!   from a key file is in no output and in no process's command line.
//! * `a_model_key_is_not_in_the_adapter_environment` — the adapter child does
//!   not inherit the variable that holds the key.
//! * `assembly_failures_leave_nothing_behind` — a refused root grant, an
//!   unavailable managed deployment and a Trigger the kernel refuses at registration:
//!   each exits 2 with no node / chrome process left and the panel port free.
//! * `configuration_errors_are_listed_one_by_one`,
//!   `a_missing_key_source_is_a_configuration_error`,
//!   `the_start_offset_is_part_of_the_validation_clock`.
//! * `the_documented_examples_are_valid`, `the_documented_example_runs`,
//!   `the_field_table_matches_the_document`.
//! * `an_untrusted_managed_program_is_refused`,
//!   `a_managed_source_that_declares_a_dependency_is_refused`,
//!   `a_managed_program_that_does_not_build_stops_the_host`.
//! * `a_real_ctrl_break_is_an_emergency_stop` — a real console event.
//! * Four `#[ignore]` tests compile a managed worker with `rustc`
//!   (`--ignored`): a round that ends, a round in flight at a graceful stop,
//!   a call past its deadline, and a round that never answers.
//!
//! A test that fails kills the host and everything it started, so a failure
//! leaves no process behind. The waits are long because the machine may be
//! running other builds.
#[path = "fixtures/capture_browser.rs"]
mod capture_browser;

use hyperreactor_kernel::host::config::{FIELDS, HostConfig};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const EXIT_OK: i32 = 0;
const EXIT_RUNTIME: i32 = 1;
const EXIT_CONFIG: i32 = 2;
const EXIT_ESTOP: i32 = 3;
/// Longest a host process may take before a test kills it.
const PATIENCE: Duration = Duration::from_secs(180);
/// Kernel program id (`u64::MAX`) and the revision a managed program gets.
const KERNEL_PROGRAM: u64 = u64::MAX;
const MANAGED_PROGRAM: u64 = 1 << 32;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the kernel lives inside the repository")
        .to_path_buf()
}

fn host_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hr-host"))
}

/// A directory of one test, removed when the test ends.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the system clock is after the epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("hr-host-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create the temporary directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// A string unique to this directory, for process lookups.
    fn marker(&self) -> String {
        self.path
            .file_name()
            .expect("the directory has a name")
            .to_string_lossy()
            .into_owned()
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path.join(name);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).expect("create the parent directory");
        }
        std::fs::write(&path, text).expect("write the file");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // A browser profile stays locked for a moment after its process left.
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.path).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A periodic Trigger whose rounds run the Kernel Program's `capture` entry
/// and whose pre-roll asks the device for frames.
fn capture_trigger() -> Value {
    json!({
        "source": {"kind": "periodic", "first_ms": 1500, "period_ms": 2000},
        "limits": {"max_fires": 3},
        "target": {"kind": "program", "program": {"id": KERNEL_PROGRAM, "function": "capture"}},
        "rights": ["fire", "renew", "commit", "run", "view"],
        "capture": {"feeds": [{"id": 1, "formats": ["raw"], "window": {"preroll_ms": 300, "fps": 5}}]}
    })
}

/// A configuration that starts the headless adapter on the local fixture.
fn base_config(dir: &TempDir) -> Value {
    json!({
        "device": {
            "url": text(&repo().join("browser/adapter-fixture.html")),
            "adapter": text(&repo().join("browser/adapter.mjs")),
            "user_data_dir": text(&dir.path().join("profile")),
        },
        "obs": {"dir": text(&dir.path().join("obs"))},
        "panel": {"port": 0},
        "security": {"policy": {"rules": {"url_scheme": "off", "scene_not_foreground": "off"}}},
        "triggers": [capture_trigger()]
    })
}

fn viewport_config(dir: &TempDir) -> Value {
    capture_browser::for_viewport(base_config(dir))
}

fn config_path(dir: &TempDir, config: &Value) -> PathBuf {
    dir.write("config.json", &serde_json::to_string_pretty(config).expect("the configuration is JSON"))
}

fn jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("invalid JSONL line: {error}: {line}")))
        .collect()
}

fn kinds(events: &[Value]) -> BTreeSet<String> {
    events
        .iter()
        .filter_map(|event| event.get("kind").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn assert_full_release(events: &[Value], purpose: &str) {
    let receipts: Vec<_> = events.iter().filter(|event| {
        event["kind"] == "input.released" && event["data"]["purpose"] == purpose
    }).collect();
    assert_eq!(receipts.len(), 1, "{purpose} release receipt");
    assert_eq!(receipts[0]["data"]["requested"]["all"], true);
    assert!(receipts[0]["data"]["ticket"].is_u64());
    assert_eq!(events.last().unwrap()["kind"], "host.stopped");
}

/// What a finished host process left behind.
struct Finished {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Finished {
    /// The summary object the host prints as its last stdout line.
    fn summary(&self) -> Value {
        let line = self
            .stdout
            .lines()
            .rfind(|line| line.starts_with('{'))
            .unwrap_or_else(|| {
                panic!(
                    "no summary on stdout (exit {}): stdout {:?}, stderr {:?}",
                    self.code, self.stdout, self.stderr
                )
            });
        serde_json::from_str(line).unwrap_or_else(|error| panic!("invalid summary: {error}: {line}"))
    }
}

/// A host process with its output collected on two threads.
struct Running {
    child: Arc<Mutex<Child>>,
    stdout: Receiver<String>,
    stdout_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    stderr: Arc<Mutex<String>>,
    stderr_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Wait for a reader thread to reach the end of its pipe, at most `limit`.
fn join_bounded(handle: std::thread::JoinHandle<()>, limit: Duration) {
    let deadline = Instant::now() + limit;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = handle.join();
}

impl Running {
    fn start(config: &Path, extra: &[&str], env: &[(&str, &str)]) -> Self {
        Self::spawn(config, extra, env, None)
    }

    #[cfg(windows)]
    fn start_in_its_own_process_group(config: &Path, extra: &[&str]) -> Self {
        Self::spawn(config, extra, &[], Some(0x0000_0200))
    }

    fn spawn(config: &Path, extra: &[&str], env: &[(&str, &str)], creation_flags: Option<u32>) -> Self {
        let mut command = Command::new(host_bin());
        command
            .arg("--config")
            .arg(config)
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in env {
            command.env(name, value);
        }
        #[cfg(windows)]
        if let Some(flags) = creation_flags {
            use std::os::windows::process::CommandExt;
            command.creation_flags(flags);
        }
        #[cfg(not(windows))]
        let _ = creation_flags;
        let mut child = command.spawn().expect("the host process starts");
        let (tx, stdout) = channel();
        let out = child.stdout.take().expect("stdout is piped");
        let stdout_thread = std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let err = child.stderr.take().expect("stderr is piped");
        let collected = stderr.clone();
        let stderr_thread = std::thread::spawn(move || {
            // Kept line by line, so a caller that gives up waiting for the
            // thread still sees what the process wrote.
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                let mut text = collected.lock().unwrap_or_else(PoisonError::into_inner);
                text.push_str(&line);
                text.push('\n');
            }
        });
        Self {
            child: Arc::new(Mutex::new(child)),
            stdout,
            stdout_thread: Mutex::new(Some(stdout_thread)),
            stderr,
            stderr_thread: Mutex::new(Some(stderr_thread)),
        }
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The panel URL, from the line the host prints once it listens.
    fn panel_url(&self) -> String {
        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline {
            match self.stdout.recv_timeout(Duration::from_millis(500)) {
                Ok(line) => {
                    if let Some(url) = line.strip_prefix("hr-host: panel ") {
                        return url.trim().to_owned();
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("the host exited before it announced a panel; stderr: {}", self.stderr())
                }
            }
        }
        panic!("the host did not announce a panel in time; stderr: {}", self.stderr());
    }

    fn wait(&self) -> Finished {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let status = self
                .child
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .try_wait()
                .expect("the host process can be waited for");
            if let Some(status) = status {
                // The pipes end with the process: collect what they held.
                let take = |slot: &Mutex<Option<std::thread::JoinHandle<()>>>| {
                    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
                };
                if let Some(thread) = take(&self.stdout_thread) {
                    join_bounded(thread, Duration::from_secs(60));
                }
                if let Some(thread) = take(&self.stderr_thread) {
                    join_bounded(thread, Duration::from_secs(60));
                }
                return Finished {
                    code: status.code().unwrap_or(-1),
                    stdout: self.stdout.try_iter().collect::<Vec<_>>().join("\n"),
                    stderr: self.stderr(),
                };
            }
            if Instant::now() >= deadline {
                self.kill_tree();
                panic!("the host process did not finish in time; stderr: {}", self.stderr());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn is_running(&self) -> bool {
        self.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_wait()
            .expect("the host process can be waited for")
            .is_none()
    }

    /// Kill the host and everything it started: the adapter, the browser it
    /// opened, a managed worker and a compiler. A test that fails must not
    /// leave a process behind.
    fn kill_tree(&self) {
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &child.id().to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill_tree();
    }
}

/// One HTTP/1.1 request to the loopback panel. Returns the status and body.
fn http(url: &str, request: &str) -> (u16, String) {
    let rest = url.strip_prefix("http://").expect("a loopback URL");
    let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
    let mut stream = TcpStream::connect(authority).unwrap_or_else(|error| panic!("connect to {authority}: {error}"));
    stream.set_read_timeout(Some(Duration::from_secs(10))).expect("set the read timeout");
    stream.write_all(request.as_bytes()).expect("send the request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read the response");
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {head:?}"));
    (status, body.to_owned())
}

fn get(url: &str, path: &str) -> (u16, String) {
    let authority = url.trim_start_matches("http://").trim_end_matches('/');
    http(
        url,
        &format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"),
    )
}

fn post_estop(url: &str, header: Option<&str>) -> (u16, String) {
    let authority = url.trim_start_matches("http://").trim_end_matches('/');
    let body = r#"{"reason":"test"}"#;
    let extra = header.map_or(String::new(), |header| format!("{header}\r\n"));
    http(
        url,
        &format!(
            "POST /estop HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
}

/// `pid`, `name` and command line of the processes of the given names whose
/// command line names this test's directory.
fn processes(marker: &str, names: &[&str]) -> Vec<(u32, String, String)> {
    #[cfg(not(windows))]
    {
        let _ = (marker, names);
        return Vec::new();
    }
    #[cfg(windows)]
    {
        let filter = names
            .iter()
            .map(|name| format!("Name='{name}'"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let script = format!(
            "Get-CimInstance Win32_Process -Filter \"{filter}\" | Where-Object {{ $_.CommandLine -like '*{marker}*' }} | ForEach-Object {{ \"$($_.ProcessId)`t$($_.Name)`t$($_.CommandLine)\" }}"
        );
        let output = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .expect("the process lookup runs");
        assert!(
            output.status.success(),
            "the process lookup failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, '\t');
                Some((
                    parts.next()?.trim().parse().ok()?,
                    parts.next()?.to_owned(),
                    parts.next().unwrap_or_default().to_owned(),
                ))
            })
            .collect()
    }
}

#[cfg(target_os = "linux")]
#[path = "fixtures/linux_pids.rs"]
mod linux_pids;

#[cfg(target_os = "linux")]
fn live_devices(marker: &str) -> Vec<String> {
    // The adapter and the detached browser both name the unique fixture
    // directory in their arguments. Only request PIDs for that path component.
    assert!(marker.starts_with("hr-host-"));
    assert!(marker.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    let mut found = Vec::new();
    for pid in linux_pids::pgrep(&["--full", "--", &format!("/{marker}/")]) {
        // Node 24 can report MainThread as its task name. Check the executable.
        let exe = match std::fs::read_link(format!("/proc/{pid}/exe")) {
            Ok(exe) => exe,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, // exited
            Err(e) => panic!("reading fixture executable for {pid}: {e}"),
        };
        let name = match exe.file_name().and_then(|s| s.to_str()) {
            Some("node" | "nodejs") => "node",
            Some("chrome" | "chromium" | "chromium-browser") => "chrome",
            _ => continue,
        };
        found.push(format!("{pid} {name}"));
    }
    found
}

#[cfg(not(target_os = "linux"))]
fn live_devices(marker: &str) -> Vec<String> {
    processes(marker, &["node.exe", "chrome.exe"])
        .into_iter()
        .map(|(pid, name, _)| format!("{pid} {name}"))
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn linux_device_check_distinguishes_concurrent_profiles_outside_the_host_group() {
    use std::os::unix::process::CommandExt;

    let dir = TempDir::new("device-check");
    let other = TempDir::new("device-check");
    // Playwright starts the browser in its own group. Use two disposable
    // Node children with separate profiles and close stdin to reap each one.
    let spawn = |dir: &TempDir| {
        Command::new("node")
            .args(["-e", "process.stdin.resume()", "--"])
            .arg(format!("--user-data-dir={}", dir.path().join("profile").display()))
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("start the profile fixture")
    };
    let mut device = spawn(&dir);
    let mut parallel = spawn(&other);
    let before = live_devices(&dir.marker());
    assert!(device.wait().unwrap().success());
    let after = live_devices(&dir.marker());
    let concurrent = live_devices(&other.marker());
    assert!(parallel.wait().unwrap().success());
    assert_eq!(before, [format!("{} node", device.id())]);
    assert!(after.is_empty(), "{after:?}");
    assert_eq!(concurrent, [format!("{} node", parallel.id())]);
}

/// Node and Chrome processes of this test. The lookup is retried until it is
/// empty: a browser takes a moment to die.
fn leftover_processes(marker: &str) -> Vec<String> {
    // A browser takes a moment to die, and a loaded machine takes longer: wait
    // for the condition, with a bound wide enough not to report a leftover
    // that was only slow to exit.
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let found = live_devices(marker);
        if found.is_empty() || Instant::now() >= deadline {
            return found;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn assert_no_leftovers(dir: &TempDir) {
    let found = leftover_processes(&dir.marker());
    assert!(found.is_empty(), "processes left behind: {found:?}");
}

/// The port of a panel URL is free again.
fn assert_port_free(url: &str) {
    let authority = url.trim_start_matches("http://").trim_end_matches('/');
    let listener = TcpListener::bind(authority)
        .unwrap_or_else(|error| panic!("the panel port {authority} is still taken: {error}"));
    drop(listener);
}

/// The JSON blocks of `docs/CONFIG.md` that follow an `<!-- example -->`
/// marker: complete example files.
fn documented_examples() -> Vec<Value> {
    let doc = std::fs::read_to_string(repo().join("docs/CONFIG.md")).expect("docs/CONFIG.md exists");
    let mut examples = Vec::new();
    let mut marked = false;
    let mut lines = doc.lines();
    while let Some(line) = lines.next() {
        match line.trim() {
            "<!-- example -->" => marked = true,
            "```json" if marked => {
                let block: String = lines.by_ref().take_while(|line| line.trim() != "```").collect::<Vec<_>>().join("\n");
                examples.push(serde_json::from_str(&block).expect("a marked example is JSON"));
                marked = false;
            }
            _ => {}
        }
    }
    examples
}

/// The first JSON block of `docs/CONFIG.md` that is a model script.
fn documented_script() -> Value {
    let doc = std::fs::read_to_string(repo().join("docs/CONFIG.md")).expect("docs/CONFIG.md exists");
    let mut lines = doc.lines();
    while let Some(line) = lines.next() {
        if line.trim() != "```json" {
            continue;
        }
        let block: String = lines.by_ref().take_while(|line| line.trim() != "```").collect::<Vec<_>>().join("\n");
        if let Ok(value) = serde_json::from_str::<Value>(&block)
            && value.get("scripts").is_some()
        {
            return value;
        }
    }
    panic!("docs/CONFIG.md shows a model script");
}

/// A probe adapter: it records its own environment next to itself, answers
/// `hello` and fails every other request.
const PROBE_ADAPTER: &str = r#"import { writeFileSync } from "node:fs";
const write = (object) => process.stdout.write(JSON.stringify(object) + "\n");
writeFileSync(new URL("./probe-env.json", import.meta.url), JSON.stringify(process.env));
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let index;
  while ((index = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, index);
    buffer = buffer.slice(index + 1);
    let msg;
    try { msg = JSON.parse(line); } catch { continue; }
    if (msg.type === "hello") {
      write({ id: msg.id, type: "hello", caps: { device: "probe", version: "1", ops: [], formats: [], scales: [], events: [], engine: { channel: "probe", product: "Probe/1.0", version: "1.0" } }, clock_ns: Number(process.hrtime.bigint()) });
    } else if (msg.type === "bye") {
      write({ id: msg.id, type: "bye" });
      process.exit(0);
    } else if (Number.isInteger(msg.id)) {
      write({ id: msg.id, type: msg.type, error: { code: "unsupported", message: "probe" } });
    }
  }
});
"#;

/// A managed worker that answers every call at once.
const WORKER_FAST: &str = r#"use std::io::{self,BufRead,Write};
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(_n)=line.parse::<u32>() else {break;};
        writeln!(out,"idle").unwrap();
        out.flush().unwrap();
    }
}
"#;

/// A managed worker that answers each call after 1.5 seconds.
const WORKER_SLOW: &str = r#"use std::io::{self,BufRead,Write};
use std::thread;
use std::time::Duration;
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(_n)=line.parse::<u32>() else {break;};
        thread::sleep(Duration::from_millis(1500));
        writeln!(out,"idle").unwrap();
        out.flush().unwrap();
    }
}
"#;

/// A managed worker that never answers a call.
const WORKER_SILENT: &str = r#"use std::io::{self,BufRead,Write};
use std::thread;
use std::time::Duration;
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(_n)=line.parse::<u32>() else {break;};
        loop { thread::sleep(Duration::from_secs(3600)); }
    }
}
"#;

fn managed_config(dir: &TempDir, source: &Path) -> Value {
    json!({
        "managed": {
            "root": text(&dir.path().join("managed")),
            "id_base": MANAGED_PROGRAM,
            "runtime": "trusted_low_integrity",
            "submissions": [{"source": text(source), "language": "rust", "trust": "trusted"}]
        }
    })
}

fn managed_trigger(periodic: bool) -> Value {
    let source = if periodic {
        json!({"kind": "periodic", "period_ms": 1000})
    } else {
        json!({"kind": "once", "at_ms": 0})
    };
    json!({
        "source": source,
        "limits": {"max_fires": if periodic { 100 } else { 1 }},
        "target": {"kind": "program", "program": {"id": MANAGED_PROGRAM, "function": "run"}},
        "rights": ["fire", "renew", "commit", "run"]
    })
}

#[cfg(windows)]
fn assert_managed_receipts(events: &[Value], kind: &str, expected: usize) {
    let mut calls = BTreeSet::new();
    for event in events.iter().filter(|e| e["data"]["report"].as_str().is_some_and(|s| s.starts_with(kind))) {
        let program = event["data"]["program"].as_u64().expect("managed receipt identifies the version");
        let call = event["data"]["call"].as_u64().expect("managed receipt identifies the call");
        assert!(calls.insert((program, call)), "one receipt per version and call");
        let started: Vec<_> = events.iter().filter(|e|
            e["kind"] == "program.started" && e["data"]["program"] == program && e["data"]["call"] == call
        ).collect();
        assert_eq!(started.len(), 1);
        assert!(event["round"].is_u64() && event["trigger"]["slot"].is_u64());
        assert_eq!(event["trigger"], started[0]["trigger"]);
        assert_eq!(event["round"], started[0]["round"]);
        let (program_end, round_end) = if kind == "Completed" {
            ("program.finished", "round.finished")
        } else {
            ("program.cancelled", "round.aborted")
        };
        assert_eq!(event["kind"], program_end);
        let ends: Vec<_> = events.iter().filter(|e|
            e["kind"] == round_end && e["round"] == event["round"] && e["trigger"] == event["trigger"]
        ).collect();
        assert_eq!(ends.len(), 1);
        if kind == "CallIsolated" {
            assert!(event["data"]["reason"].is_string());
            assert_eq!(event["data"]["reason"], ends[0]["data"]["reason"]);
        }
    }
    assert_eq!(calls.len(), expected);
}

#[test]
fn utf8_config_preamble_is_optional_only_at_the_start_of_the_document() {
    let dir = TempDir::new("config-utf8");
    let name = "临时 目录/配置.json";
    let document = "{\r\n  \"device\": {\"url\": \"示例\u{feff}页面.html\"}\r\n}";
    let check = |path: &Path| Running::start(path, &["--recovery-check"], &[]).wait();
    for prefix in ["", "\u{feff}"] {
        let path = dir.write(name, &format!("{prefix}{document}"));
        let result = check(&path);
        assert_eq!(result.code, EXIT_OK, "{}", result.stderr);
        assert!(result.stdout.contains(r#""read_only":true"#));
        let loaded = HostConfig::load(&path).unwrap();
        assert_eq!(loaded.device.url, "示例\u{feff}页面.html");
        assert_eq!(HostConfig::check_file(&path, 0).unwrap().0, loaded);
    }

    for invalid in [
        format!("\u{feff}\u{feff}{document}"),
        format!(" \u{feff}{document}"),
        format!("\u{feff}{}", r#"{"device":{"url":"a","u\u0072l":"b"}}"#),
    ] {
        let path = dir.write(name, &invalid);
        assert!(HostConfig::load(&path).is_err());
        assert!(HostConfig::check_file(&path, 0).is_err());
        assert_eq!(check(&path).code, EXIT_CONFIG);
    }
}

#[test]
fn registered_model_routes_dispatch_to_independent_scripts_and_reject_unknown_pairs() {
    let dir = TempDir::new("model-routes");
    let mut config = viewport_config(&dir);
    let endpoint = |name: &str, tokens: u64| {
        let script = json!({"scripts":[[{"type":"completed","usage":{"output_tokens":tokens}}]]});
        let path = dir.write(&format!("{name}.json"), &script.to_string());
        json!({"kind":"script", "path":text(&path), "provider":name, "model":"shared"})
    };
    config["model"] = endpoint("first", 11);
    config["model_routes"] = json!([{"model":endpoint("second", 22)}]);
    let trigger = json!({
        "source":{"kind":"once","at_ms":0},
        "limits":{"max_fires":1},
        "target":{"kind":"llm"},
        "input":{"blocks":[{"kind":"text","text":"hello"}]},
        "lifecycle":{"renew_mode":"auto"}
    });
    config["triggers"] = json!([trigger,trigger]);
    config["triggers"][1]["inference"] = json!({"provider":"second","model":"shared"});
    let run = |doc: &Value| {
        let path = config_path(&dir, doc);
        Running::start(&path, &["--self-test","--panel-port","0"], &[]).wait()
    };
    let mut duplicate = config.clone();
    duplicate["model_routes"][0]["model"] = config["model"].clone();
    let refused = run(&duplicate);
    assert_eq!(refused.code, EXIT_CONFIG, "{}", refused.stderr);
    assert!(refused.stderr.contains("duplicate provider"), "{}", refused.stderr);
    let mut unknown = config.clone();
    unknown["triggers"][1]["inference"]["model"] = json!("unknown");
    assert_eq!(run(&unknown).code, EXIT_CONFIG);
    let finished = run(&config);
    assert_eq!(finished.code, EXIT_OK, "{}", finished.stderr);
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    for (name, tokens) in [("first",11),("second",22)] {
        let request = events.iter().find(|e| e["data"]["provider"] == name
            && e["data"]["model"] == "shared").expect("request with configured provider");
        let round = request["round"].as_u64().unwrap();
        assert!(events.iter().any(|e| e["round"] == round && e["data"]["output_tokens"] == tokens),
            "the intended script handled {name} round {round}");
    }
}

#[cfg(not(feature = "sqlite"))]
#[test]
fn standalone_operator_commands_refuse_storage_without_echoing_arguments() {
    let dir = TempDir::new("no-archive");
    let database = text(&dir.path().join("private-operator.sqlite"));
    for (operation, flag, args) in [
        ("goals", "valid", vec!["verify", "--db", &database, "--operator", "local-operator"]),
        ("privacy", "ok", vec!["label-node", &database, "1", "--add", "health"]),
    ] {
        let output = Command::new(host_bin())
            .current_dir(dir.path())
            .arg(operation)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(EXIT_CONFIG));
        assert!(output.stdout.is_empty());
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(!err.contains("private-operator") && !err.contains("local-operator"));
        let prefix = format!("hr-host: {operation} error ");
        let body: Value = serde_json::from_str(err.trim().strip_prefix(&prefix).unwrap()).unwrap();
        assert_eq!(body["operation"], operation);
        assert_eq!(body[flag], false);
        assert_eq!(body["error"]["code"], "sqlite_unavailable");
        let help = Command::new(host_bin())
            .current_dir(dir.path())
            .args([operation, "--help"])
            .output()
            .unwrap();
        assert!(help.status.success() && help.stderr.is_empty());
        assert!(String::from_utf8(help.stdout).unwrap().to_ascii_lowercase().contains("sqlite"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[cfg(unix)]
#[test]
fn local_page_url_preserves_unix_file_names_at_the_adapter_boundary() {
    let dir = TempDir::new("local-page");
    let name = r"page #100% 测试?\literal.html";
    let page = dir.write(name, "<title>fixture</title>");
    // Compare the actual --url argument with Node's conversion of the same
    // path. Use the echo adapter so this check needs no installed browser.
    let echo = text(&repo().join("kernel/tests/fixtures/adapter-echo.mjs"));
    let probe = format!(
        r#"import {{ writeFileSync }} from "node:fs";
import {{ pathToFileURL }} from "node:url";
const actual = process.argv[process.argv.indexOf("--url") + 1];
const expected = pathToFileURL({}).href;
writeFileSync(new URL("./urls.json", import.meta.url), JSON.stringify({{actual, expected}}));
process.argv.length = 2;
await import(pathToFileURL({}));
"#,
        json!(text(&page)), json!(echo)
    );
    dir.write("device.mjs", &probe);
    let mut config = base_config(&dir);
    config["device"] = json!({"adapter": "device.mjs", "url": name});
    let path = config_path(&dir, &config);
    let finished = Running::start(
        &path,
        &["--self-test", "--panel-port", "0"],
        &[("HRT_SELF_TEST_SECONDS", "1")],
    ).wait();
    assert_eq!(finished.code, EXIT_OK, "{}", finished.stderr);
    let urls: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("urls.json")).unwrap()).unwrap();
    assert_eq!(urls["actual"], urls["expected"]);
}

#[test]
fn a_pure_program_configuration_runs_and_stops_gracefully() {
    let dir = TempDir::new("pure");
    let mut config = viewport_config(&dir);
    // Admission is configured and the model is absent: zero model rounds.
    config["kernel"] = json!({"slots": 8, "admission": {"base_rpm": 60, "hard_rpm": 90, "concurrency": 4}});
    let path = config_path(&dir, &config);

    let host = Running::start(&path, &["--self-test"], &[]);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_OK, "stderr: {}", finished.stderr);

    let summary = finished.summary();
    assert_eq!(summary["outcome"], "stopped");
    assert_eq!(summary["drained"], true);
    assert_eq!(summary["triggers"], 1);
    assert_eq!(summary["model_rounds"], 0);
    assert_eq!(summary["model_requests"], 0);
    // The kernel's own admission counters are the measurement.
    assert_eq!(summary["model"]["admission_charges"], 0);
    assert_eq!(summary["model"]["admission_inflight"], 0);
    assert_eq!(summary["panel"], Value::Null, "port 0 in the file disables the panel");
    assert!(summary["effects"]["applied"].as_u64().unwrap() >= 1, "a capture reached the device");

    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    assert_full_release(&events, "shutdown");
    assert_eq!(summary["events"]["dropped"], 0, "small retained run did not evict events: {summary}");
    assert_eq!(summary["rounds_committed"], json!(events.iter().filter(|event| event["kind"] == "round.committed").count()), "summary committed count is the literal retained RoundCommitted event count: {summary}");
    // This capture Program finishes its rounds without emitting RoundCommitted;
    // the additive field counts the event, it does not infer commits from finishes.
    assert_eq!(summary["rounds_committed"], json!(0), "no round.committed event was emitted by this Program-only configuration: {summary}");
    assert_eq!(summary["rounds_aborted"], json!(events.iter().filter(|event| event["kind"] == "round.aborted").count()), "summary aborted count matches retained RoundAborted events: {summary}");
    assert_eq!(summary["rounds_aborted"], json!(0), "no Program round aborted: {summary}");
    let kinds = kinds(&events);
    for expected in [
        "host.started",
        "trigger.created",
        "trigger.fired",
        "round.started",
        "program.started",
        "effect.dispatched",
        "effect.applied",
        "round.finished",
        "frame.captured",
        "host.stopped",
    ] {
        assert!(kinds.contains(expected), "{expected} is missing from {kinds:?}");
    }
    assert!(!kinds.contains("round.aborted"), "no round was aborted: {kinds:?}");
    // A round ends as soon as its effect is settled, not at the next timer.
    for finished in events.iter().filter(|event| event["kind"] == "round.finished") {
        let round = finished["round"].as_u64();
        let settled = events
            .iter()
            .filter(|event| {
                matches!(event["kind"].as_str(), Some("effect.applied" | "effect.rejected" | "effect.uncertain"))
                    && event["round"].as_u64() == round
            })
            .filter_map(|event| event["at_us"].as_u64())
            .max()
            .expect("a settled effect");
        let ended = finished["at_us"].as_u64().expect("a timestamp");
        assert!(
            ended - settled < 1_500_000,
            "round {round:?} ended {} us after its effect",
            ended - settled
        );
    }
    // The file holds every event the bus emitted, in order, without a gap.
    let seqs: Vec<u64> = events.iter().filter_map(|event| event["seq"].as_u64()).collect();
    assert_eq!(seqs, (1..=summary["events"]["emitted"].as_u64().unwrap()).collect::<Vec<_>>());
    assert_eq!(summary["events"]["written"].as_u64(), Some(seqs.len() as u64));
    assert_eq!(events.last().unwrap()["kind"], "host.stopped");
    assert_eq!(events.last().unwrap()["data"]["outcome"], "stopped");
    // Every Trigger the host took out of service at the stop is reported.
    let revoked = events
        .iter()
        .filter(|event| event["kind"] == "trigger.finished" && event["data"]["status"] == "revoked")
        .count();
    assert!(revoked >= 1, "the graceful stop revokes FIRE from the live Triggers");

    assert_no_leftovers(&dir);
}

fn fixture_runtime() -> String {
    let node = Command::new(std::env::var("HR_ADAPTER_TEST_NODE").unwrap_or_else(|_| "node".into()))
        .args(["-p", "process.execPath"]).output().expect("resolve fixture runtime");
    assert!(node.status.success());
    String::from_utf8(node.stdout).unwrap().trim().to_owned()
}

#[test]
fn stdio_device_runs_a_trigger_without_browser_arguments() {
    let dir = TempDir::new("stdio");
    dir.write("echo.mjs", include_str!("fixtures/adapter-echo.mjs"));
    dir.write("device probe.mjs", r#"
        import { writeFileSync } from "node:fs";
        const args = process.argv.slice(2);
        if (process.env.HRT_PARENT_ONLY || args.length !== 2 ||
            args[0] !== "--heartbeat" || args[1] !== "one & two 设备.txt") {
          throw Error("unexpected device environment or arguments");
        }
        writeFileSync("started.txt", "ready");
        await import("./echo.mjs");
    "#);
    let model = dir.write("model.json", &json!({"scripts":[[
        {"type":"function_args_done", "call_id":"motion", "name":"move",
         "arguments":json!({"x":120,"y":80}).to_string()},
        {"type":"completed"}
    ]]}).to_string());
    let mut config = base_config(&dir);
    config["device"] = json!({"kind":"stdio",
        "command":[fixture_runtime(),"device probe.mjs","--heartbeat","one & two 设备.txt"]
    });
    config["model"] = json!({"kind":"script","path":text(&model)});
    config["triggers"] = json!([{
        "rights":["fire","renew","commit","inference","hid","view"],
        "source":{"kind":"once","at_ms":0}, "limits":{"max_fires":1},
        "target":{"kind":"llm"}, "inference":{"protocol":"functions"},
        "input":{"blocks":[{"kind":"text","text":"move in the fixture"}],"tools":{"tail":["move"]}},
        "output":{"actions":["move"]}, "lifecycle":{"renew_mode":"once"}
    }]);
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[
        ("HRT_SELF_TEST_SECONDS", "1"), ("HRT_PARENT_ONLY", "parent")
    ]).wait();
    assert_eq!(finished.code, EXIT_OK, "{}", finished.stderr);
    assert!(dir.path().join("started.txt").is_file());
    assert!(dir.path().join("one & two 设备.txt").is_file());
    let summary = finished.summary();
    assert_eq!(summary["effects"]["dispatched"], 1, "{summary}");
    assert_eq!(summary["effects"]["applied"], 1, "{summary}");
    assert_eq!(summary["drained"], true, "{summary}");
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let emitted = kinds(&events);
    for kind in ["trigger.fired", "effect.dispatched", "effect.applied", "host.stopped"] {
        assert!(emitted.contains(kind), "{kind} missing from {emitted:?}");
    }
    assert!(!events.iter().any(|event| event.to_string().contains("one & two")));
}

#[test]
fn stdio_device_rejects_missing_executables_and_browser_overrides_before_start() {
    let dir = TempDir::new("stdio-refusal");
    let mut config = base_config(&dir);
    config["device"] = json!({"kind":"stdio","command":["missing-device","private-argument"]});
    let path = config_path(&dir, &config);
    for (args, field) in [
        (vec!["--self-test"], "device.command"),
        (vec!["--self-test", "--headed"], "device.headless"),
        (vec!["--self-test", "--headless"], "device.headless"),
    ] {
        let finished = Running::start(&path, &args, &[]).wait();
        assert_eq!(finished.code, EXIT_CONFIG, "{}", finished.stderr);
        assert!(finished.stderr.contains(field), "{}", finished.stderr);
        assert!(!finished.stderr.contains("private-argument"));
        assert!(!dir.path().join("obs").exists());
    }
    dir.write("data.txt", "a data file");
    for path in ["node", "data.txt", "."] {
        config["device"]["command"] = json!([path]);
        let path = config_path(&dir, &config);
        let finished = Running::start(&path, &["--self-test"], &[]).wait();
        assert_eq!(finished.code, EXIT_CONFIG, "{}", finished.stderr);
        assert!(finished.stderr.contains("device.command"));
        assert!(!dir.path().join("obs").exists());
    }
}

#[test]
fn stdio_device_startup_does_not_echo_an_adapters_arguments() {
    let dir = TempDir::new("stdio-early-exit");
    dir.write("early.mjs", "console.error(process.argv[2]); process.exitCode = 1;");
    let mut config = base_config(&dir);
    config["device"] = json!({"kind":"stdio","command":[fixture_runtime(),"early.mjs","probe-argument"]});
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    assert_eq!(finished.code, EXIT_RUNTIME, "{}", finished.stderr);
    assert!(finished.stderr.contains("stdio device closed during hello"), "{}", finished.stderr);
    assert!(!finished.stderr.contains("probe-argument"));
    assert!(!finished.stdout.contains("probe-argument"));
}

#[test]
fn summary_reports_retained_aborted_rounds_and_keeps_exit_zero() {
    let dir = TempDir::new("summary-aborted");
    let mut config = viewport_config(&dir);
    // A direct macro target with no published macro id is refused at start,
    // deterministically producing one aborted round without any device click.
    config["triggers"] = json!([{
        "source": {"kind": "once", "at_ms": 0},
        "limits": {"max_fires": 1},
        "target": {"kind": "macro", "macro": {"id": 9, "version": null}},
        "rights": ["fire", "renew", "commit", "run"],
        "lifecycle": {"renew_mode": "once"}
    }]);
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[("HRT_SELF_TEST_SECONDS", "2")]).wait();
    assert_eq!(finished.code, EXIT_OK, "a refused direct macro round is a normal round outcome, not a host failure: {}", finished.stderr);
    let summary = finished.summary();
    assert_eq!(summary["outcome"], "stopped");
    assert_eq!(summary["exit_code"], 0);
    assert_eq!(summary["effects"]["applied"], 0, "the refused macro never reached the device: {summary}");
    assert_eq!(summary["effects"]["dispatched"], 0, "the refused macro never dispatched an effect: {summary}");
    assert_eq!(summary["events"]["dropped"], 0, "the whole small run stayed in the retained ring: {summary}");
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let started = events.iter().filter(|event| event["kind"] == "round.started").count();
    let committed = events.iter().filter(|event| event["kind"] == "round.committed").count();
    let aborted = events.iter().filter(|event| event["kind"] == "round.aborted").count();
    assert_eq!((started, committed, aborted), (1, 0, 1), "one refused direct macro round: {:?}", kinds(&events));
    assert_eq!(summary["rounds"], json!(started), "rounds is the retained RoundStarted count: {summary}");
    assert_eq!(summary["rounds_committed"], json!(committed), "the summary exposes zero committed: {summary}");
    assert_eq!(summary["rounds_aborted"], json!(aborted), "the summary exposes the aborted round while exit code stays 0: {summary}");
    assert!(events.iter().any(|event| event["kind"] == "macro.refused"), "refusal is visible in the event stream");
    assert!(!events.iter().any(|event| event["kind"] == "macro.invoked"), "no macro was invoked");
    assert_no_leftovers(&dir);
}

#[test]
fn the_panel_serves_the_default_view_and_stops_the_host() {
    let dir = TempDir::new("panel");
    let path = config_path(&dir, &viewport_config(&dir));
    let host = Running::start(&path, &["--self-test", "--panel-port", "0"], &[]);
    let url = host.panel_url();

    let (status, body) = get(&url, "/");
    assert_eq!(status, 200);
    assert!(body.contains("<html"), "the panel page is served");

    // The host announces the panel before it starts the device; wait until
    // the first host event is on the bus.
    let deadline = Instant::now() + Duration::from_secs(90);
    let events = loop {
        let (status, body) = get(&url, "/events");
        assert_eq!(status, 200);
        let events: Value = serde_json::from_str(&body).expect("the event list is JSON");
        let events = events["events"].as_array().expect("an event array").clone();
        if events.iter().any(|event| event["kind"] == "host.started") || Instant::now() >= deadline {
            break events;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(events.iter().any(|event| event["kind"] == "host.started"));

    let (status, body) = get(&url, "/summary");
    assert_eq!(status, 200);
    let summary: Value = serde_json::from_str(&body).expect("the summary is JSON");
    assert!(summary.get("triggers").is_some());

    // The default view carries no raw data: `host.started` names the config
    // file in `data.file`, a field the projection does not read, and only
    // `raw=1` sends it.
    assert!(
        events.iter().all(|event| event["data"].get("file").is_none()),
        "the default event view carries raw data"
    );
    let (status, raw) = get(&url, "/events?raw=1");
    assert_eq!(status, 200);
    let raw: Value = serde_json::from_str(&raw).expect("the event list is JSON");
    let started = raw["events"]
        .as_array()
        .and_then(|events| events.iter().find(|event| event["kind"] == "host.started"))
        .expect("the raw view has the host.started event");
    assert_eq!(started["data"]["file"], text(&path));

    // Without the header the request is refused and nothing stops.
    let (status, _) = post_estop(&url, None);
    assert_eq!(status, 403);
    assert!(host.is_running());

    let (status, body) = post_estop(&url, Some("X-HRt-Estop: 1"));
    assert_eq!(status, 200, "{body}");
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);
    assert_eq!(finished.summary()["outcome"], "estop");

    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let estop = events
        .iter()
        .find(|event| event["kind"] == "estop")
        .unwrap_or_else(|| panic!("no estop event in {events:#?}"));
    assert_eq!(estop["data"]["reason"], "panel: test");
    assert_full_release(&events, "estop");
    assert_eq!(events.last().unwrap()["data"]["outcome"], "estop");

    assert_no_leftovers(&dir);
    assert_port_free(&url);
}

#[test]
fn a_model_key_never_leaves_the_process() {
    let secret = "hr-test-secret-9f3a7c1e-do-not-print";
    for from_file in [false, true] {
        let dir = TempDir::new(if from_file { "keyfile" } else { "keyenv" });
        let mut config = base_config(&dir);
        let mut model = json!({"kind": "http", "provider": "deepseek-official", "model": "deepseek-chat"});
        let env = if from_file {
            let key = dir.write("model.key", &format!("{secret}\n"));
            model["key_file"] = json!(text(&key));
            Vec::new()
        } else {
            model["key_env"] = json!("HRT_HOST_TEST_KEY");
            vec![("HRT_HOST_TEST_KEY", secret)]
        };
        config["model"] = model;
        let path = config_path(&dir, &config);
        let host = Running::start(&path, &["--self-test", "--panel-port", "0"], &env);
        let url = host.panel_url();
        let (_, raw_events) = get(&url, "/events?raw=1");
        let (_, raw_summary) = get(&url, "/summary?raw=1");
        let (_, plain_events) = get(&url, "/events");
        let (_, plain_summary) = get(&url, "/summary");
        // What the operating system says the processes were started with.
        let deadline = Instant::now() + Duration::from_secs(90);
        let command_lines = loop {
            let found = processes(&dir.marker(), &["hr-host.exe", "node.exe", "chrome.exe"]);
            if found.iter().any(|(_, name, _)| name == "node.exe") || Instant::now() >= deadline {
                break found;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let (status, _) = post_estop(&url, Some("X-HRt-Estop: 1"));
        assert_eq!(status, 200);
        let finished = host.wait();

        let file = std::fs::read_to_string(dir.path().join("obs/events.jsonl")).expect("the JSONL file exists");
        for (where_, text) in [
            ("stdout", finished.stdout.as_str()),
            ("stderr", finished.stderr.as_str()),
            ("JSONL", file.as_str()),
            ("panel events", plain_events.as_str()),
            ("panel summary", plain_summary.as_str()),
            ("panel raw events", raw_events.as_str()),
            ("panel raw summary", raw_summary.as_str()),
        ] {
            assert!(!text.contains(secret), "the key is in the {where_}");
        }
        assert!(
            command_lines.iter().any(|(_, name, _)| name == "hr-host.exe"),
            "the host process was not found: {command_lines:?}"
        );
        for (pid, name, line) in &command_lines {
            assert!(!line.contains(secret), "the key is in the command line of {pid} {name}");
        }
        assert_no_leftovers(&dir);
    }
}

#[test]
fn a_model_key_is_not_in_the_adapter_environment() {
    let secret = "hr-test-secret-2c8d4b60-do-not-print";
    let dir = TempDir::new("probe");
    let probe = dir.write("probe.mjs", PROBE_ADAPTER);
    let mut config = base_config(&dir);
    config["device"]["adapter"] = json!(text(&probe));
    config["model"] = json!({"kind": "http", "provider": "deepseek-official", "model": "deepseek-chat", "key_env": "HRT_HOST_TEST_KEY"});
    let extra = |name: &str, key: &str| json!({
        "model":{"kind":"http", "provider":"local", "model":name,
                 "base_url":"http://127.0.0.1:1", "key_env":key}
    });
    config["model_routes"] = json!([
        extra("shared", "HRT_HOST_TEST_KEY"),
        extra("independent", "HRT_HOST_TEST_EXTRA")
    ]);
    let path = config_path(&dir, &config);
    let other = "route-probe-marker";
    let host = Running::start(&path, &["--self-test", "--panel-port", "0"], &[
        ("HRT_HOST_TEST_KEY", secret), ("HRT_HOST_TEST_EXTRA", other)
    ]);
    let url = host.panel_url();

    // The probe writes its environment before it answers `hello`.
    let dump = dir.path().join("probe-env.json");
    let deadline = Instant::now() + Duration::from_secs(90);
    while !dump.is_file() {
        assert!(Instant::now() < deadline, "the adapter did not start; stderr: {}", host.stderr());
        std::thread::sleep(Duration::from_millis(50));
    }
    let (status, _) = post_estop(&url, Some("X-HRt-Estop: 1"));
    assert_eq!(status, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);

    let text = std::fs::read_to_string(&dump).expect("the adapter recorded its environment");
    let env: Value = serde_json::from_str(&text).expect("the environment is JSON");
    let env = env.as_object().expect("the environment is an object");
    assert!(env.keys().any(|name| name.eq_ignore_ascii_case("PATH")), "the adapter still inherits the ordinary environment");
    assert!(!env.contains_key("HRT_HOST_TEST_EXTRA") && !text.contains(other));
    assert!(!env.contains_key("HRT_HOST_TEST_KEY"), "the adapter inherited the key variable");
    assert!(!text.contains(secret), "the key value is in the adapter environment");
    assert_no_leftovers(&dir);
}

#[test]
fn the_summary_reports_the_engine_reported_in_hello_caps() {
    let dir = TempDir::new("engine-summary");
    let probe = dir.write("probe.mjs", PROBE_ADAPTER);
    let mut config = base_config(&dir);
    config["device"]["adapter"] = json!(text(&probe));
    let path = config_path(&dir, &config);
    let host = Running::start(&path, &["--self-test", "--panel-port", "0"], &[]);
    let url = host.panel_url();
    let (status, _) = post_estop(&url, Some("X-HRt-Estop: 1"));
    assert_eq!(status, 200);
    let finished = host.wait();
    let summary = finished.summary();
    assert_eq!(
        summary["device"]["engine"],
        json!({"channel": "probe", "product": "Probe/1.0", "version": "1.0"}),
        "{summary}"
    );
    assert_no_leftovers(&dir);
}

#[test]
fn assembly_failures_leave_nothing_behind() {
    // 1. A root grant against the Ring direction: refused by the
    //    configuration, before anything starts.
    let dir = TempDir::new("ring");
    let mut config = base_config(&dir);
    config["triggers"] = json!([
        {"slot": 0, "ring": "supervisor", "source": {"kind": "once", "at_ms": 0}, "limits": {"max_fires": 1},
         "target": {"kind": "program", "program": {"id": KERNEL_PROGRAM, "function": "capture"}},
         "rights": ["fire", "renew", "commit", "run", "view"]},
        {"slot": 1, "ring": "reactor", "source": {"kind": "once", "at_ms": 0}, "limits": {"max_fires": 1},
         "target": {"kind": "program", "program": {"id": KERNEL_PROGRAM, "function": "capture"}},
         "rights": ["fire", "renew", "commit", "run", "view"],
         "root_grants": [{"holder": "self", "target": "T1", "right": "read"}]}
    ]);
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test", "--panel-port", "0"], &[]).wait();
    assert_eq!(finished.code, EXIT_CONFIG, "stderr: {}", finished.stderr);
    assert!(
        finished.stderr.contains("Ring reactor may not manage Ring supervisor"),
        "{}",
        finished.stderr
    );
    assert!(!finished.stdout.contains("hr-host: panel"), "nothing was started: {}", finished.stdout);
    assert_no_leftovers(&dir);

    // 2. Windows rejects the file used as a deployment root. Other platforms
    //    reject managed programs. Both must release the device and the panel.
    let dir = TempDir::new("root");
    let mut config = viewport_config(&dir);
    let blocker = dir.write("not-a-directory", "x");
    config["programs"] = json!({
        "managed": {
            "root": text(&blocker),
            "id_base": MANAGED_PROGRAM,
            "runtime": "trusted_low_integrity",
            "submissions": [{
                "source": text(&repo().join("kernel/examples/workers/threshold.rs")),
                "language": "rust",
                "trust": "trusted"
            }]
        }
    });
    let path = config_path(&dir, &config);
    let host = Running::start(&path, &["--self-test", "--panel-port", "0"], &[]);
    let url = host.panel_url();
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_CONFIG, "stderr: {}", finished.stderr);
    #[cfg(windows)]
    assert!(finished.stderr.contains("programs.managed.root"), "{}", finished.stderr);
    #[cfg(not(windows))]
    assert!(
        finished.stderr.contains("programs.managed: managed programs need Windows"),
        "{}",
        finished.stderr
    );
    assert_no_leftovers(&dir);
    assert_port_free(&url);

    // 3. A Trigger the kernel refuses at registration: the model quota does
    //    not admit a 10 Hz model Trigger.
    let dir = TempDir::new("quota");
    let mut config = viewport_config(&dir);
    config["kernel"] = json!({"admission": {"base_rpm": 60, "hard_rpm": 90, "concurrency": 4}});
    config["model"] = json!({"kind": "script", "path": text(&dir.write("model.json", r#"{"scripts":[[{"type":"completed"}]]}"#))});
    config["triggers"] = json!([{
        "source": {"kind": "periodic", "period_ms": 100},
        "limits": {"max_fires": 10000, "budget": {"rpm_class": "reserved"}},
        "target": {"kind": "llm"}
    }]);
    let path = config_path(&dir, &config);
    let host = Running::start(&path, &["--self-test", "--panel-port", "0"], &[]);
    let url = host.panel_url();
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_CONFIG, "stderr: {}", finished.stderr);
    assert!(finished.stderr.contains("triggers[0]"), "{}", finished.stderr);
    assert_no_leftovers(&dir);
    assert_port_free(&url);
}

#[cfg(windows)]
#[test]
fn the_device_tree_dies_with_the_host() {
    let dir = TempDir::new("tree");
    // The capture Trigger of the base configuration exhausts itself in about
    // six seconds, and a host whose Triggers are done ends its self-test. This
    // case kills the adapter while the host runs, so the Trigger must keep
    // firing for the whole window.
    let mut config = base_config(&dir);
    config["triggers"][0]["limits"]["max_fires"] = json!(10_000);
    let path = config_path(&dir, &config);
    // A long self-test window: the case kills the adapter itself, and the
    // host must still be up when it does.
    let host = Running::start(&path, &["--self-test"], &[("HRT_SELF_TEST_SECONDS", "90")]);
    // Wait until the host is in its own loop. The adapter answers `hello`
    // only after its browser is up and its page is loaded; a kill that lands
    // before that kills a starting adapter and says nothing about the device
    // tree. `host.started` is written once the loop runs.
    let started = dir.path().join("obs").join("events.jsonl");
    let deadline = Instant::now() + Duration::from_secs(240);
    loop {
        if std::fs::read_to_string(&started)
            .unwrap_or_default()
            .contains("host.started")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the host did not reach its loop; stderr: {}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // The adapter and its browser are up now.
    let adapter = loop {
        let found = processes(&dir.marker(), &["node.exe", "chrome.exe"]);
        if found.iter().any(|(_, name, _)| name == "node.exe")
            && found.iter().any(|(_, name, _)| name == "chrome.exe")
        {
            break found
                .into_iter()
                .find(|(_, name, _)| name == "node.exe")
                .expect("the adapter");
        }
        assert!(Instant::now() < deadline, "the device did not start; stderr: {}", host.stderr());
        // A host that ended before its adapter was found says so at once,
        // instead of waiting for the deadline.
        assert!(
            host.is_running(),
            "the host ended before its adapter was found; stderr: {}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    // Kill the adapter outright: it cannot close its browser, and the host
    // cannot ask it to.
    let killed = Command::new("taskkill")
        .args(["/PID", &adapter.0.to_string(), "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("taskkill runs");
    assert!(killed.success(), "the adapter was not killed");
    let finished = host.wait();
    // A host that never reached its loop, or that died for any other reason,
    // is a failure: no environment skip hides a device that cannot start.
    assert_eq!(finished.code, EXIT_RUNTIME, "stderr: {}", finished.stderr);
    assert_eq!(finished.summary()["outcome"], "device_lost");
    // The browser the adapter left behind went with the host.
    //
    // What this case proves: the host ends when its adapter dies, and no node
    // or chrome process of this test is left. It does not prove the job-object
    // fallback: a browser whose adapter was killed also exits on its own, so a
    // host that never adopted the device tree into its job object still passes
    // here. The job object is the backstop for an adapter that leaves a
    // browser behind, not for this path.
    assert_no_leftovers(&dir);
}

#[test]
fn a_config_preamble_cannot_hide_the_start_offset_from_recovery_check() {
    let dir = TempDir::new("clock-offset");
    let mut trigger = capture_trigger();
    trigger["limits"]["expires_at_us"] = json!(60_000_000);
    for prefix in ["", "\u{feff}"] {
        for (start_us, expected) in [(0, EXIT_OK), (90_000_000, EXIT_CONFIG)] {
            let config = json!({
                "clock": {"start_us": start_us},
                "device": {"url": "示例.html"},
                "triggers": [trigger]
            });
            let document = format!("{prefix}{config}");
            // Embedded callers supply the full host time, including any offset.
            assert!(HostConfig::check(&document, 0).is_ok());
            // Elapsed startup time also counts and must not wrap the clock.
            assert!(HostConfig::check_at_start(&document, u64::MAX - 60_000_000)
                .is_err_and(|errors| errors.iter().any(|e| e.path == "triggers[0].limits.expires_at_us")));
            let path = dir.write("配置.json", &document);
            let result = Running::start(&path, &["--recovery-check"], &[]).wait();
            assert_eq!(result.code, expected, "prefix={prefix:?}, start={start_us}: {}", result.stderr);
            if expected == EXIT_CONFIG {
                assert!(result.stderr.contains("triggers[0].limits.expires_at_us"), "{}", result.stderr);
            }
        }
    }
}

#[test]
fn the_start_offset_is_part_of_the_validation_clock() {
    let dir = TempDir::new("offset");
    let mut config = base_config(&dir);
    // The host clock starts at 10 s; an instance that expires at 5 s is
    // already expired when the configuration is validated.
    config["clock"] = json!({"start_us": 10_000_000});
    config["triggers"] = json!([{
        "source": {"kind": "once", "at_ms": 0},
        "limits": {"expires_at_us": 5_000_000},
        "target": {"kind": "program", "program": {"id": KERNEL_PROGRAM, "function": "capture"}},
        "rights": ["fire", "renew", "commit", "run", "view"]
    }]);
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test", "--panel-port", "0"], &[]).wait();
    assert_eq!(finished.code, EXIT_CONFIG, "stderr: {}", finished.stderr);
    assert!(
        finished.stderr.contains("triggers[0].limits.expires_at_us"),
        "{}",
        finished.stderr
    );
    assert!(!finished.stdout.contains("hr-host: panel"), "nothing was started: {}", finished.stdout);
    assert_no_leftovers(&dir);
}

#[test]
fn a_missing_key_source_is_a_configuration_error() {
    let dir = TempDir::new("nokey");
    let mut config = base_config(&dir);
    config["model"] = json!({"kind": "http", "provider": "deepseek-official", "model": "deepseek-chat"});
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    assert_eq!(finished.code, EXIT_CONFIG);
    assert!(finished.stderr.contains("model.key_env: no key source"), "{}", finished.stderr);

    // The variable is named but not set: the error names the variable only.
    config["model"]["key_env"] = json!("HRT_HOST_TEST_ABSENT");
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    assert_eq!(finished.code, EXIT_CONFIG);
    assert!(
        finished.stderr.contains("model.key_env: environment variable `HRT_HOST_TEST_ABSENT` is not set"),
        "{}",
        finished.stderr
    );
    // The key file is named but absent.
    config["model"] = json!({
        "kind": "http", "provider": "deepseek-official", "model": "deepseek-chat",
        "key_file": text(&dir.path().join("absent.key"))
    });
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    assert_eq!(finished.code, EXIT_CONFIG);
    assert!(finished.stderr.contains("model.key_file: cannot read"), "{}", finished.stderr);
}

#[test]
fn capture_change_budgets_survive_all_config_loaders() {
    let dir = TempDir::new("capture-change-config");
    let mut config = base_config(&dir);
    config["capture"] = json!({"change": {
        "enabled": false, "sample_ms": 130, "timeout_ms": 800, "max_watchers": 3, "max_frame_bytes": 1024
    }});
    let path = config_path(&dir, &config);
    let (parsed, _) = HostConfig::check_file(&path, 0).unwrap();
    let change = &parsed.capture.change;
    assert!(!change.enabled);
    assert_eq!((change.sample_ms, change.timeout_ms, change.max_watchers, change.max_frame_bytes), (130, 800, 3, 1024));
    assert_eq!(HostConfig::from_value(config.clone()).unwrap().capture, parsed.capture);
    assert_eq!(HostConfig::from_json_str(&config.to_string()).unwrap().capture, parsed.capture);

    config["capture"]["change"] = json!({"sample_ms": 200});
    let mut expected = HostConfig::default().capture;
    expected.change.sample_ms = 200;
    assert_eq!(HostConfig::from_value(config).unwrap().capture, expected);
}

#[test]
fn invalid_browser_capture_quality_prevents_startup() {
    let dir = TempDir::new("browser-quality");
    let adapter = dir.write("probe.mjs", r#"
        import { writeFileSync } from "node:fs";
        writeFileSync(new URL("./started", import.meta.url), "unexpected");
    "#);
    let mut config = base_config(&dir);
    config["device"]["adapter"] = json!(text(&adapter));
    config["device"]["capture_quality"] = json!(101);
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    assert_eq!(finished.code, EXIT_CONFIG, "{}", finished.stderr);
    assert!(finished.stderr.contains("device.capture_quality:"));
    assert!(finished.stdout.is_empty());
    assert!(!dir.path().join("started").exists());
    assert!(!dir.path().join("obs").exists());
}

#[test]
fn invalid_capture_change_budgets_prevent_startup() {
    let dir = TempDir::new("capture-change-invalid");
    let mut config = base_config(&dir);
    config["capture"]["change"] = json!({
        "enabled": false, "sample_ms": 0, "timeout_ms": 60001, "max_watchers": 257, "max_frame_bytes": 15
    });
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    assert_eq!(finished.code, EXIT_CONFIG);
    assert!(finished.stdout.is_empty());
    for field in ["sample_ms", "timeout_ms", "max_watchers", "max_frame_bytes"] {
        assert!(finished.stderr.contains(&format!("capture.change.{field}:")), "{}", finished.stderr);
    }
}

#[test]
fn configuration_errors_are_listed_one_by_one() {
    let dir = TempDir::new("errors");
    let mut config = base_config(&dir);
    config["kernal"] = json!({"slots": 4});
    config["device"]["urll"] = json!("x");
    config["model"] = json!({"kind": "http", "provider": "opendesign-amr", "model": "minimax-m4"});
    config["triggers"] = json!([
        {"source": {"kind": "periodic", "period_ms": 0}, "limits": {"max_fires": 2},
         "target": {"kind": "program", "program": {"id": 7, "function": "click"}},
         "anchor": "T9", "rights": ["fire", "run", "nope"],
         "input": {"blocks": [{"kind": "audio", "source": "program:999.foo"}, {"kind": "sql", "source": "sql:daily"}]},
         "root_grants": [{"holder": "T4", "target": "self", "right": "read"}]},
        {"source": {"kind": "once", "at_ms": 0}, "limits": {"max_fires": 1}, "target": {"kind": "llm"}}
    ]);
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    assert_eq!(finished.code, EXIT_CONFIG);
    let lines: Vec<&str> = finished
        .stderr
        .lines()
        .filter(|line| line.starts_with("hr-host: config error: "))
        .collect();
    for expected in [
        "kernal: unknown field",
        "device.urll: unknown field",
        "model.key_env: no key source",
        "triggers[0].source.period_ms",
        "triggers[0].target.program.id: program 7 is not installed",
        "triggers[0].anchor: anchor `T9` names no Trigger",
        "triggers[0].rights[2]: unknown right `nope`",
        "triggers[0].input.blocks[0].source: program 999 is not installed",
        "triggers[0].input.blocks[1].source: sql program `daily` is not defined under sql_programs",
        "triggers[0].root_grants[0].holder: `T4` names no Trigger",
        "triggers[1].target.kind: the target is the model but `model` is null",
    ] {
        assert!(
            lines.iter().any(|line| line.contains(expected)),
            "`{expected}` is missing from {lines:#?}"
        );
    }
    assert!(finished.stdout.is_empty(), "a refused configuration starts nothing");

    // A valid configuration passes the same gate.
    let path = config_path(&dir, &viewport_config(&dir));
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    assert_eq!(finished.code, EXIT_OK, "stderr: {}", finished.stderr);
    assert_no_leftovers(&dir);
}

#[test]
fn the_command_line_is_checked() {
    // Neither invocation names a configuration, so neither starts a device.
    let finished = Command::new(host_bin()).arg("--bogus").output().expect("the host runs");
    assert_eq!(finished.status.code(), Some(EXIT_CONFIG));
    let finished = Command::new(host_bin()).output().expect("the host runs");
    assert_eq!(finished.status.code(), Some(EXIT_CONFIG));
    let finished = Command::new(host_bin()).arg("--help").output().expect("the host runs");
    assert_eq!(finished.status.code(), Some(EXIT_OK));
    let finished = Command::new(host_bin())
        .args(["--config", "no-such-file.json"])
        .output()
        .expect("the host runs");
    assert_eq!(finished.status.code(), Some(EXIT_CONFIG));
    assert!(String::from_utf8_lossy(&finished.stderr).contains("cannot read the configuration"));
}

#[test]
fn the_documented_examples_are_valid() {
    let examples = documented_examples();
    assert!(examples.len() >= 2, "docs/CONFIG.md carries two complete examples");
    for (index, example) in examples.iter().enumerate() {
        let text = serde_json::to_string(example).expect("the example is JSON");
        let config = HostConfig::from_json_str(&text)
            .unwrap_or_else(|errors| panic!("example {index} does not parse: {errors:?}"));
        let resolved = config
            .resolve(0)
            .unwrap_or_else(|errors| panic!("example {index} does not validate: {errors:?}"));
        assert!(!resolved.triggers.is_empty(), "example {index} registers a Trigger");
    }
    // One example runs a scripted model, one an HTTP provider.
    assert!(examples.iter().any(|example| example["model"]["kind"] == "script"));
    assert!(examples.iter().any(|example| example["model"]["kind"] == "http"));
}

#[test]
fn the_documented_example_runs() {
    // The scripted-model example of docs/CONFIG.md, as written, in a
    // directory that holds what the document says the operator provides: the
    // model script of section 5 and the browser directory.
    let example = documented_examples()
        .into_iter()
        .find(|example| example["model"]["kind"] == "script")
        .expect("the scripted-model example");
    let dir = TempDir::new("example");
    dir.write(
        "scripts/model-script.json",
        &serde_json::to_string(&documented_script()).expect("the script is JSON"),
    );
    // The example names `browser/adapter.mjs`; this directory holds a
    // one-line module that runs the repository's adapter, and the fixture
    // page it opens.
    let adapter = hyperreactor_kernel::adapter::local_file_url(&repo().join("browser/adapter.mjs")).unwrap();
    dir.write("browser/adapter.mjs", &format!("import \"{adapter}\";\n"));
    std::fs::copy(
        repo().join("browser/adapter-fixture.html"),
        dir.path().join("browser/adapter-fixture.html"),
    )
    .expect("copy the fixture page");
    let path = config_path(&dir, &example);
    let finished = Running::start(&path, &["--self-test", "--panel-port", "0"], &[]).wait();
    assert_eq!(finished.code, EXIT_OK, "stderr: {}", finished.stderr);
    let summary = finished.summary();
    assert_eq!(summary["outcome"], "stopped");
    assert!(summary["model"]["rounds"].as_u64().unwrap() >= 1, "the model Trigger fired");
    // Admission is configured in the example and charged for those rounds.
    assert!(summary["model"]["admission_charges"].as_u64().unwrap() >= 1);
    // The example declares the tools it offers, so the scripted click really
    // reaches the device: an example that runs but never acts is not a
    // working example.
    assert!(
        summary["effects"]["applied"].as_u64().unwrap() >= 1,
        "the documented example applied an effect: {}",
        finished.stdout
    );
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let committed = events.iter().filter(|event| event["kind"] == "round.committed").count();
    let aborted = events.iter().filter(|event| event["kind"] == "round.aborted").count();
    assert!(committed >= 1, "the documented model example emitted committed rounds: {summary}");
    assert_eq!(summary["rounds_committed"], json!(committed), "summary counts the retained RoundCommitted events: {summary}");
    assert_eq!(summary["rounds_aborted"], json!(aborted), "summary counts the retained RoundAborted events: {summary}");
    assert_eq!(summary["events"]["dropped"], json!(0), "the small run did not evict retained events: {summary}");
    assert_no_leftovers(&dir);
}

#[test]
fn the_field_table_matches_the_document() {
    let doc = std::fs::read_to_string(repo().join("docs/CONFIG.md")).expect("docs/CONFIG.md exists");
    let table = doc
        .split_once("<!-- fields:begin -->")
        .and_then(|(_, rest)| rest.split_once("<!-- fields:end -->"))
        .map(|(table, _)| table)
        .expect("the field table is delimited");
    let documented: BTreeSet<String> = table
        .lines()
        .filter_map(|line| line.strip_prefix("| `"))
        .filter_map(|line| line.split('`').next())
        .map(str::to_owned)
        .collect();
    let known: BTreeSet<String> = FIELDS.iter().map(|field| field.path.to_owned()).collect();
    let missing: Vec<&String> = known.difference(&documented).collect();
    let extra: Vec<&String> = documented.difference(&known).collect();
    assert!(missing.is_empty(), "fields missing from docs/CONFIG.md: {missing:?}");
    assert!(extra.is_empty(), "fields documented but not implemented: {extra:?}");
}

#[test]
fn an_untrusted_managed_program_is_refused() {
    let dir = TempDir::new("untrusted");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", "fn main() {}\n");
    config["programs"] = json!({
        "managed": {
            "root": text(&dir.path().join("managed")),
            "id_base": MANAGED_PROGRAM,
            "runtime": "trusted_low_integrity",
            "submissions": [{"source": text(&source), "language": "rust", "trust": "untrusted"}]
        }
    });
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    assert_eq!(finished.code, EXIT_CONFIG);
    assert!(
        finished
            .stderr
            .contains("programs.managed.submissions[0].trust: untrusted sources are never deployed"),
        "{}",
        finished.stderr
    );
}

#[cfg(windows)]
#[test]
fn a_managed_source_that_declares_a_dependency_is_refused() {
    let dir = TempDir::new("managed-dep");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", "extern crate serde;\nfn main() {}\n");
    config["programs"] = managed_config(&dir, &source);
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    // Refused when it is submitted: nothing is written and nothing compiles.
    assert_eq!(finished.code, EXIT_CONFIG, "stderr: {}", finished.stderr);
    assert!(
        finished.stderr.contains("programs.managed.submissions[0]"),
        "{}",
        finished.stderr
    );
    // The deployer creates its root before it validates; nothing else is
    // written and nothing compiles.
    let deployed = std::fs::read_dir(dir.path().join("managed"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(deployed, 0, "a version was deployed");
    assert_no_leftovers(&dir);
}

#[cfg(windows)]
#[test]
fn a_managed_program_that_does_not_build_stops_the_host() {
    let dir = TempDir::new("managed");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", "fn main() { this is not rust }\n");
    config["programs"] = managed_config(&dir, &source);
    let path = config_path(&dir, &config);
    let finished = Running::start(&path, &["--self-test"], &[]).wait();
    assert_eq!(finished.code, EXIT_RUNTIME, "stderr: {}", finished.stderr);
    assert!(
        finished.stderr.contains("managed program 4294967296 did not deploy"),
        "{}",
        finished.stderr
    );
    assert_eq!(finished.summary()["outcome"], "failed");
    assert_no_leftovers(&dir);
}

#[cfg(windows)]
#[test]
#[ignore = "compiles and launches a managed worker with rustc; run with --ignored"]
fn a_managed_round_ends() {
    let dir = TempDir::new("managed-ok");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", WORKER_FAST);
    config["programs"] = managed_config(&dir, &source);
    config["programs"]["managed"]["roi_protocol"] = json!(true);
    config["programs"]["managed"]["roi_tiles"] = json!(true);
    config["programs"]["managed"]["roi_relay"] = json!(true);
    config["triggers"] = json!([managed_trigger(false)]);
    let path = config_path(&dir, &config);
    // The host runs until this test stops it, so the deployment has all the
    // time it needs.
    let host = Running::start(&path, &["--panel-port", "0"], &[]);
    let url = host.panel_url();
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        let (_, body) = get(&url, "/events");
        let events: Value = serde_json::from_str(&body).expect("the event list is JSON");
        let kinds = kinds(events["events"].as_array().expect("an event array"));
        if kinds.contains("round.finished") {
            break;
        }
        assert!(Instant::now() < deadline, "no managed round ended; stderr: {}", host.stderr());
        std::thread::sleep(Duration::from_millis(200));
    }
    let (status, _) = post_estop(&url, Some("X-HRt-Estop: 1"));
    assert_eq!(status, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let kinds = kinds(&events);
    for expected in ["trigger.fired", "round.started", "program.started", "program.finished", "round.finished"] {
        assert!(kinds.contains(expected), "{expected} is missing from {kinds:?}");
    }
    assert!(!kinds.contains("round.aborted"), "no round was aborted: {kinds:?}");
    assert_no_leftovers(&dir);
}

#[cfg(windows)]
#[test]
#[ignore = "compiles and launches a managed worker with rustc; run with --ignored"]
fn a_managed_round_in_flight_is_finished_at_a_graceful_stop() {
    let dir = TempDir::new("managed-slow");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", WORKER_SLOW);
    config["programs"] = managed_config(&dir, &source);
    config["triggers"] = json!([managed_trigger(true)]);
    let path = config_path(&dir, &config);
    let started = Instant::now();
    let finished = Running::start(&path, &["--self-test"], &[("HRT_SELF_TEST_SECONDS", "20")]).wait();
    assert_eq!(finished.code, EXIT_OK, "stderr: {}", finished.stderr);
    // The worker answers in 1.5 s: the call in flight at the deadline ends
    // inside the drain budget, and the host does not wait longer than that.
    assert_eq!(finished.summary()["drained"], true, "stderr: {}", finished.stderr);
    assert!(started.elapsed() < Duration::from_secs(150), "the host took {:?}", started.elapsed());
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let kinds = kinds(&events);
    assert!(kinds.contains("round.finished"), "{kinds:?}");
    assert_no_leftovers(&dir);
}

#[cfg(windows)]
#[test]
#[ignore = "compiles and launches a managed worker with rustc; run with --ignored"]
fn a_managed_call_past_its_deadline_is_cancelled() {
    let dir = TempDir::new("managed-deadline");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", WORKER_SLOW);
    config["programs"] = managed_config(&dir, &source);
    // The worker needs 1.5 s per call; a call may take 0.5 s.
    config["programs"]["call_timeout_ms"] = json!(500);
    config["triggers"] = json!([managed_trigger(true)]);
    let path = config_path(&dir, &config);
    let started = Instant::now();
    let finished = Running::start(&path, &["--self-test"], &[("HRT_SELF_TEST_SECONDS", "20")]).wait();
    assert_eq!(finished.code, EXIT_OK, "stderr: {}", finished.stderr);
    // Every call was cancelled in the deployer, so nothing was still running
    // when the host reported the stop as drained.
    assert_eq!(finished.summary()["drained"], true, "stderr: {}", finished.stderr);
    assert!(started.elapsed() < Duration::from_secs(150), "the host took {:?}", started.elapsed());
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let deadlines = events
        .iter()
        .filter(|event| event["kind"] == "round.aborted" && event["data"]["reason"] == "deadline")
        .count();
    let isolated = events
        .iter()
        .filter(|event| {
            event["kind"] == "program.cancelled"
                && event["data"]["report"].as_str().is_some_and(|report| report.starts_with("CallIsolated"))
        })
        .count();
    assert!(deadlines >= 1, "no call outlived its deadline: {events:#?}");
    assert!(isolated >= deadlines, "{isolated} calls were isolated for {deadlines} deadlines");
    assert_managed_receipts(&events, "CallIsolated", isolated);
    assert_no_leftovers(&dir);
}

#[cfg(windows)]
#[test]
#[ignore = "compiles and launches a managed worker with rustc; run with --ignored"]
fn a_managed_round_that_never_answers_is_isolated() {
    let dir = TempDir::new("managed-silent");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", WORKER_SILENT);
    config["programs"] = managed_config(&dir, &source);
    config["triggers"] = json!([managed_trigger(true)]);
    let path = config_path(&dir, &config);
    let started = Instant::now();
    let finished = Running::start(&path, &["--self-test"], &[("HRT_SELF_TEST_SECONDS", "20")]).wait();
    // The deployer's watchdog isolates a call that gets no reply; the round
    // ends as aborted and the host leaves on time.
    assert_eq!(finished.code, EXIT_OK, "stderr: {}", finished.stderr);
    assert!(started.elapsed() < Duration::from_secs(150), "the host took {:?}", started.elapsed());
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let kinds = kinds(&events);
    assert!(kinds.contains("round.aborted"), "{kinds:?}");
    assert!(kinds.contains("host.stopped"), "{kinds:?}");
    assert_no_leftovers(&dir);
}

/// A managed worker that answers every call after 500 ms. Slow enough that a
/// second invocation of an ordered Trigger waits while another Trigger's
/// parallel invocation may be released first.
const WORKER_PACED: &str = r#"use std::io::{self,BufRead,Write};
use std::thread;
use std::time::Duration;
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(_n)=line.parse::<u32>() else {break;};
        thread::sleep(Duration::from_millis(500));
        writeln!(out,"done").unwrap();
        out.flush().unwrap();
    }
}
"#;

/// Formal process path: several Triggers share one managed program. The lane
/// releases an invocation of the parallel Trigger while an ordered Trigger
/// still has an older invocation pending; every round must end on its own
/// call and exactly once.
#[cfg(windows)]
#[test]
#[ignore = "compiles and launches a managed worker with rustc; run with --ignored"]
fn triggers_with_different_lanes_share_one_managed_program_and_each_round_ends_on_its_own_call() {
    let dir = TempDir::new("managed-shared");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", WORKER_PACED);
    config["programs"] = managed_config(&dir, &source);
    config["programs"]["call_timeout_ms"] = json!(15000);

    let mut first = managed_trigger(true);
    first["source"] = json!({"kind": "periodic", "first_ms": 100, "period_ms": 200});
    first["limits"] = json!({"max_fires": 2});
    first["schedule"] = json!({"max_inflight": 2});
    first["target"]["policy"] = json!("ordered");
    first["target"]["program"]["function"] = json!("slow_entry");

    let mut second = managed_trigger(true);
    second["source"] = json!({"kind": "periodic", "first_ms": 150, "period_ms": 250});
    second["limits"] = json!({"max_fires": 2});
    second["schedule"] = json!({"max_inflight": 2});
    second["target"]["policy"] = json!("parallel");
    second["target"]["program"]["function"] = json!("fast_entry");
    config["triggers"] = json!([first, second]);
    let path = config_path(&dir, &config);

    let host = Running::start(&path, &["--panel-port", "0"], &[]);
    let url = host.panel_url();
    let deadline = Instant::now() + Duration::from_secs(150);
    let (started, finished) = loop {
        let (status, body) = get(&url, "/events");
        assert_eq!(status, 200);
        let events: Value = serde_json::from_str(&body).expect("the event list is JSON");
        let list = events["events"].as_array().expect("an event array");
        let started = list.iter().filter(|event| event["kind"] == "program.started").count();
        let finished = list.iter().filter(|event| event["kind"] == "round.finished").count();
        if started == 4 && finished == 4 {
            break (started, finished);
        }
        assert!(
            Instant::now() < deadline,
            "four managed rounds did not pass through two lanes: started={started} finished={finished}; stderr: {}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!((started, finished), (4, 4));
    // Nothing is left to wait for; stop the host through the documented path.
    let (status, _) = post_estop(&url, Some("X-HRt-Estop: 1"));
    assert_eq!(status, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);

    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let started_rounds: BTreeSet<u64> = events
        .iter()
        .filter(|event| event["kind"] == "round.started")
        .filter_map(|event| event["round"].as_u64())
        .collect();
    let mut ended: std::collections::BTreeMap<u64, Vec<&str>> = std::collections::BTreeMap::new();
    for event in &events {
        let kind = event["kind"].as_str().unwrap_or("");
        if kind == "round.finished" || kind == "round.aborted" {
            if let Some(round) = event["round"].as_u64() {
                ended.entry(round).or_default().push(kind);
            }
        }
    }
    assert_eq!(started_rounds.len(), 4, "two Triggers fired two bounded rounds: {started_rounds:?}");
    assert_eq!(ended.len(), 4, "every started round has a terminal event: {ended:?}");
    for round in &started_rounds {
        assert_eq!(
            ended.get(round).map(Vec::len),
            Some(1),
            "round {round} ended exactly once: {ended:?}"
        );
        assert_eq!(ended[round][0], "round.finished", "round {round} was not aborted");
    }
    // Each released worker call was attributed to a different round, and the
    // event names both Triggers' functions.
    let started_calls: BTreeSet<u64> = events
        .iter()
        .filter(|event| event["kind"] == "program.started")
        .filter_map(|event| event["round"].as_u64())
        .collect();
    assert_eq!(started_calls.len(), 4, "each program.started names its own round: {events:#?}");
    assert_managed_receipts(&events, "Completed", 4);
    assert_no_leftovers(&dir);
}

/// A managed worker that reports ready and parks without ever answering its
/// first call. Only terminating its private job ends it.
const WORKER_PARKED: &str = r#"use std::io::{self, Write};
fn main(){
    println!("ready");
    io::stdout().flush().unwrap();
    let mut line=String::new();
    io::stdin().read_line(&mut line).unwrap();
    loop { std::thread::park(); }
}
"#;

/// A managed worker that answers its first two calls at once and parks on the
/// third. With a periodic exclusive Trigger the first two rounds complete and
/// leave a third call in flight for the revocation.
const WORKER_TWO_THEN_PARK: &str = r#"use std::io::{self,BufRead,Write};
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    let mut answered=0u32;
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(_n)=line.parse::<u32>() else {break;};
        answered+=1;
        if answered<=2 {
            writeln!(out,"idle").unwrap();
            out.flush().unwrap();
        } else {
            loop { std::thread::park(); }
        }
    }
}
"#;

/// Formal process path for the OS exit boundary: a Trigger that asked for an
/// exclusive instance owns the managed worker. A Ring 1 model command revokes
/// its RUN; the worker is killed by its job and the OS exit is reported before
/// the host stops.
#[cfg(windows)]
#[test]
#[ignore = "compiles and launches a managed worker with rustc; run with --ignored"]
fn a_revoked_exclusive_managed_instance_is_terminated_by_the_os_and_the_exit_is_reported() {
    let dir = TempDir::new("managed-exclusive");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", WORKER_PARKED);
    config["programs"] = managed_config(&dir, &source);
    config["programs"]["call_timeout_ms"] = json!(30000);
    let mut exclusive = managed_trigger(false);
    exclusive["target"]["exclusive_instance"] = json!(true);
    exclusive["target"]["policy"] = json!("exclusive");
    exclusive["target"]["program"]["function"] = json!("run");

    // A model Trigger that asks the Ring 1 management tool to stop T1 all.
    // The scripted model never contacts a network or a real provider.
    let script = dir.write(
        "model.json",
        r#"{"scripts":[[{"type":"function_args_done","call_id":"stop-1","name":"tg","arguments":"{\"cmd\":\"stop T1 all\"}"},{"type":"completed"}]]}"#,
    );
    config["model"] = json!({"kind": "script", "path": text(&script)});
    let manager = json!({
        "ring": "supervisor",
        "owner": "host",
        "anchor": "self",
        "rights": ["fire", "hid", "tts", "hud", "virtual", "commit", "revoke", "renew",
                   "condition", "message", "frequency", "capture", "view", "inference",
                   "signal", "run", "delegate_frame"],
        "root_grants": [{"holder": "self", "target": "T1", "right": "stop"}],
        "source": {"kind": "once", "at_ms": 12000},
        "limits": {"max_fires": 1},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions"},
        "input": {"blocks": [{"kind": "text", "text": "Stop the exclusive program when it is running."}]}
    });
    config["triggers"] = json!([exclusive, manager]);
    let path = config_path(&dir, &config);

    let host = Running::start(&path, &["--panel-port", "0"], &[]);
    let url = host.panel_url();
    let deadline = Instant::now() + Duration::from_secs(150);
    let saw_stop = loop {
        // The default panel view hides raw event data; the report text is read
        // through the explicit raw view.
        let (status, body) = get(&url, "/events?raw=1");
        assert_eq!(status, 200);
        let events: Value = serde_json::from_str(&body).expect("the event list is JSON");
        let list = events["events"].as_array().expect("an event array");
        if list.iter().any(|event| {
            event["kind"] == "program.finished"
                && event["data"]["report"]
                    .as_str()
                    .is_some_and(|report| report.starts_with("Terminated"))
        }) {
            break true;
        }
        assert!(
            Instant::now() < deadline,
            "the exclusive worker was not terminated with a report; stderr: {}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(saw_stop);
    let (status, _) = post_estop(&url, Some("X-HRt-Estop: 1"));
    assert_eq!(status, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);

    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let terminated = events
        .iter()
        .find(|event| {
            event["kind"] == "program.finished"
                && event["data"]["report"]
                    .as_str()
                    .is_some_and(|report| report.starts_with("Terminated"))
        })
        .unwrap_or_else(|| panic!("no Terminated report: {events:#?}"));
    let report = terminated["data"]["report"].as_str().unwrap();
    assert!(report.contains("exit_code: Some("), "the OS exit code is part of the report: {report}");
    assert!(!report.contains("exit_code: None"), "the OS exit code was observed: {report}");
    assert!(
        events.iter().any(|event| {
            event["kind"] == "program.cancelled"
                && event["data"]["report"]
                    .as_str()
                    .is_some_and(|report| report.contains("CallIsolated") && report.contains("Revoked"))
        }),
        "the revoked call was isolated before termination: {events:#?}"
    );
    assert!(
        events.iter().any(|event| {
            event["kind"] == "round.aborted"
                && event["data"]["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("Revoked"))
        }),
        "the revoked exclusive round ended as aborted: {events:#?}"
    );
    assert!(
        !events.iter().any(|event| event["kind"] == "round.finished"
            && event["data"]["outcome"] == "Continued"
            && terminated["round"] == event["round"]),
        "the terminated round was not also reported as continued"
    );
    assert_no_leftovers(&dir);
}

/// Formal process regression for the repeated-binding path: a periodic
/// exclusive Trigger must complete several rounds on its one dedicated worker
/// and still be terminated by the OS when its RUN is revoked. The existing
/// one-shot test above remains the single-call control; the shared-worker test
/// below remains the negative control that revocation must not kill them.
#[cfg(windows)]
#[test]
#[ignore = "compiles and launches a managed worker with rustc; run with --ignored"]
fn a_periodic_exclusive_managed_instance_completes_repeated_rounds_and_revocation_still_terminates_its_os_job() {
    let dir = TempDir::new("managed-exclusive-multiround");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", WORKER_TWO_THEN_PARK);
    config["programs"] = managed_config(&dir, &source);
    config["programs"]["call_timeout_ms"] = json!(30000);
    let mut exclusive = managed_trigger(true);
    exclusive["source"] = json!({"kind": "periodic", "first_ms": 100, "period_ms": 300});
    exclusive["limits"] = json!({"max_fires": 100});
    exclusive["schedule"] = json!({"max_inflight": 1});
    exclusive["target"]["exclusive_instance"] = json!(true);
    exclusive["target"]["policy"] = json!("exclusive");
    exclusive["target"]["program"]["function"] = json!("run");

    // The scripted model is a Ring 1 management command: stop T1 (the exclusive
    // Trigger) all rights, which revokes its RUN. It waits long enough for the
    // worker to compile, answer its first two calls and park on the third.
    let script = dir.write(
        "model.json",
        r#"{"scripts":[[{"type":"function_args_done","call_id":"stop-1","name":"tg","arguments":"{\"cmd\":\"stop T1 all\"}"},{"type":"completed"}]]}"#,
    );
    config["model"] = json!({"kind": "script", "path": text(&script)});
    let manager = json!({
        "ring": "supervisor",
        "owner": "host",
        "anchor": "self",
        "rights": ["fire", "hid", "tts", "hud", "virtual", "commit", "revoke", "renew",
                   "condition", "message", "frequency", "capture", "view", "inference",
                   "signal", "run", "delegate_frame"],
        "root_grants": [{"holder": "self", "target": "T1", "right": "stop"}],
        "source": {"kind": "once", "at_ms": 15000},
        "limits": {"max_fires": 1},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions"},
        "input": {"blocks": [{"kind": "text", "text": "Stop the multi-round exclusive program."}]}
    });
    config["triggers"] = json!([exclusive, manager]);
    let path = config_path(&dir, &config);

    let host = Running::start(&path, &["--panel-port", "0"], &[]);
    let url = host.panel_url();
    let deadline = Instant::now() + Duration::from_secs(150);
    let saw_stop = loop {
        // The default panel view hides raw event data; the report text is read
        // through the explicit raw view.
        let (status, body) = get(&url, "/events?raw=1");
        assert_eq!(status, 200);
        let events: Value = serde_json::from_str(&body).expect("the event list is JSON");
        let list = events["events"].as_array().expect("an event array");
        if list.iter().any(|event| {
            event["kind"] == "program.finished"
                && event["data"]["report"]
                    .as_str()
                    .is_some_and(|report| report.starts_with("Terminated"))
        }) {
            break true;
        }
        assert!(
            Instant::now() < deadline,
            "the repeated exclusive worker was never terminated with a report; stderr: {}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(saw_stop);
    let (status, _) = post_estop(&url, Some("X-HRt-Estop: 1"));
    assert_eq!(status, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);

    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let terminated_index = events
        .iter()
        .position(|event| {
            event["kind"] == "program.finished"
                && event["data"]["report"]
                    .as_str()
                    .is_some_and(|report| report.starts_with("Terminated"))
        })
        .unwrap_or_else(|| panic!("no Terminated report after repeated rounds: {events:#?}"));
    let report = events[terminated_index]["data"]["report"].as_str().unwrap();
    assert!(report.contains("exit_code: Some("), "the OS exit code is part of the report: {report}");
    assert!(!report.contains("exit_code: None"), "the OS exit code was observed: {report}");

    // The worker answers exactly two calls. Both must complete through the same
    // dedicated binding before the revocation terminates it.
    let completed: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| {
            event["kind"] == "program.finished"
                && event["data"]["report"]
                    .as_str()
                    .is_some_and(|report| report.starts_with("Completed"))
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(completed.len(), 2, "two exclusive rounds completed before revocation: {events:#?}");
    assert!(completed.iter().all(|&index| index < terminated_index), "both completions precede termination");
    let finished_rounds = events
        .iter()
        .filter(|event| event["kind"] == "round.finished" && event["trigger"]["slot"] == 0)
        .count();
    assert_eq!(finished_rounds, 2, "the periodic exclusive Trigger finished two rounds on its dedicated worker");

    // The repeated calls must not have been cancelled as an exclusive-binding
    // failure; the previous defect ended round two with PermissionDenied.
    assert!(
        !events.iter().any(|event| {
            event["data"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("exclusive instance unavailable"))
                || event["data"]["report"]
                    .as_str()
                    .is_some_and(|report| report.contains("exclusive instance unavailable"))
        }),
        "a repeated binding of the same dedicated owner is not an error: {events:#?}"
    );
    assert!(
        events.iter().any(|event| {
            event["kind"] == "program.cancelled"
                && event["data"]["report"]
                    .as_str()
                    .is_some_and(|report| report.contains("CallIsolated") && report.contains("Revoked"))
        }),
        "the revoked in-flight third call was isolated before termination: {events:#?}"
    );
    assert!(
        events.iter().any(|event| {
            event["kind"] == "round.aborted"
                && event["data"]["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("Revoked"))
        }),
        "the revoked exclusive round ended as aborted: {events:#?}"
    );
    assert_no_leftovers(&dir);
}

/// Formal process path for a shared managed worker: revoking one Trigger's
/// RUN isolates only its calls. The other Trigger keeps its rounds and the
/// shared worker is not terminated.
#[cfg(windows)]
#[test]
#[ignore = "compiles and launches a managed worker with rustc; run with --ignored"]
fn revoking_one_trigger_of_a_shared_managed_worker_does_not_kill_the_other_triggers_work() {
    let dir = TempDir::new("managed-shared-revoke");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", WORKER_PACED);
    config["programs"] = managed_config(&dir, &source);
    config["programs"]["call_timeout_ms"] = json!(15000);

    let mut victim = managed_trigger(true);
    victim["source"] = json!({"kind": "periodic", "first_ms": 100, "period_ms": 200});
    victim["limits"] = json!({"max_fires": 1000});
    victim["schedule"] = json!({"max_inflight": 2});
    victim["target"]["policy"] = json!("ordered");
    victim["target"]["program"]["function"] = json!("victim");

    let mut survivor = managed_trigger(true);
    survivor["source"] = json!({"kind": "periodic", "first_ms": 150, "period_ms": 250});
    survivor["limits"] = json!({"max_fires": 1000});
    survivor["schedule"] = json!({"max_inflight": 2});
    survivor["target"]["policy"] = json!("parallel");
    survivor["target"]["program"]["function"] = json!("survivor");

    let script = dir.write(
        "model.json",
        r#"{"scripts":[[{"type":"function_args_done","call_id":"stop-1","name":"tg","arguments":"{\"cmd\":\"stop T1 all\"}"},{"type":"completed"}]]}"#,
    );
    config["model"] = json!({"kind": "script", "path": text(&script)});
    let manager = json!({
        "ring": "supervisor",
        "owner": "host",
        "anchor": "self",
        "rights": ["fire", "hid", "tts", "hud", "virtual", "commit", "revoke", "renew",
                   "condition", "message", "frequency", "capture", "view", "inference",
                   "signal", "run", "delegate_frame"],
        "root_grants": [{"holder": "self", "target": "T1", "right": "stop"}],
        "source": {"kind": "once", "at_ms": 12000},
        "limits": {"max_fires": 1},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions"},
        "input": {"blocks": [{"kind": "text", "text": "Stop only T1."}]}
    });
    config["triggers"] = json!([victim, survivor, manager]);
    let path = config_path(&dir, &config);

    let host = Running::start(&path, &["--panel-port", "0"], &[]);
    let url = host.panel_url();
    let deadline = Instant::now() + Duration::from_secs(150);
    let (stopped_at, stop_seen) = loop {
        let (status, body) = get(&url, "/events?raw=1");
        assert_eq!(status, 200);
        let events: Value = serde_json::from_str(&body).expect("the event list is JSON");
        let list = events["events"].as_array().expect("an event array");
        if let Some(stop) = list.iter().find(|event| {
            event["kind"] == "trigger.finished"
                && event["data"]["status"] == "stopped"
                && event["trigger"]["slot"] == 0
        }) {
            break (stop["at_us"].as_u64().expect("a timestamp"), true);
        }
        assert!(
            Instant::now() < deadline,
            "T1 was not stopped through the management tool; stderr: {}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(stop_seen);
    // The other Trigger must still finish work after T1 was stopped.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, body) = get(&url, "/events?raw=1");
        assert_eq!(status, 200);
        let events: Value = serde_json::from_str(&body).expect("the event list is JSON");
        let list = events["events"].as_array().expect("an event array");
        if list.iter().any(|event| {
            event["kind"] == "round.finished"
                && event["trigger"]["slot"] == 1
                && event["at_us"].as_u64().is_some_and(|at| at > stopped_at)
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the other Trigger did not finish a round after T1 was revoked; stderr: {}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let (status, _) = post_estop(&url, Some("X-HRt-Estop: 1"));
    assert_eq!(status, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);

    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    assert!(
        events.iter().any(|event| {
            event["kind"] == "program.cancelled"
                && event["data"]["report"]
                    .as_str()
                    .is_some_and(|report| report.contains("CallIsolated") && report.contains("Revoked"))
        }),
        "the revoked caller was isolated: {events:#?}"
    );
    assert!(events.iter().any(|e| e["kind"] == "program.cancelled"
        && e["trigger"]["slot"] == 0 && e["round"].is_u64()
        && e["data"]["program"] == MANAGED_PROGRAM && e["data"]["call"].is_u64()
        && e["data"]["reason"] == "Revoked"));
    assert!(
        !events.iter().any(|event| {
            event["kind"] == "program.finished"
                && event["data"]["report"]
                    .as_str()
                    .is_some_and(|report| report.starts_with("Terminated"))
        }),
        "a shared worker is not terminated for one caller's revocation: {events:#?}"
    );
    assert!(
        events.iter().any(|event| {
            event["kind"] == "round.finished"
                && event["trigger"]["slot"] == 1
                && event["at_us"].as_u64().is_some_and(|at| at > stopped_at)
        }),
        "the other Trigger's round finished after T1 stopped"
    );
    assert!(
        events
            .iter()
            .any(|event| event["kind"] == "trigger.finished"
                && event["trigger"]["slot"] == 0
                && event["data"]["status"] == "stopped"),
        "T1 ended as stopped"
    );
    assert_no_leftovers(&dir);
}

#[cfg(windows)]
#[test]
fn a_real_ctrl_break_is_an_emergency_stop() {
    unsafe extern "system" {
        fn GenerateConsoleCtrlEvent(dwCtrlEvent: u32, dwProcessGroupId: u32) -> i32;
    }
    const CTRL_BREAK_EVENT: u32 = 1;
    let dir = TempDir::new("break");
    let path = config_path(&dir, &base_config(&dir));
    let host = Running::start_in_its_own_process_group(&path, &["--self-test", "--panel-port", "0"]);
    let url = host.panel_url();
    // The console handler is installed once the host exists. Wait until the
    // loop has started a round, so the event reaches the handler.
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let (_, body) = get(&url, "/events");
        let events: Value = serde_json::from_str(&body).expect("the event list is JSON");
        let started = events["events"]
            .as_array()
            .is_some_and(|events| events.iter().any(|event| event["kind"] == "round.started"));
        if started || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let pid = host.child.lock().unwrap_or_else(PoisonError::into_inner).id();
    // SAFETY: a plain call into the console API with the child's own group.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
    if sent == 0 {
        // No console is attached to this test run: nothing was delivered.
        eprintln!("skipped: this test run has no console to send Ctrl-Break from");
        return;
    }
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);
    assert_eq!(finished.summary()["outcome"], "estop");
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    assert!(events.iter().any(|event| event["kind"] == "estop"));
    assert_no_leftovers(&dir);
}

#[cfg(windows)]
#[test]
#[ignore = "compiles two reviewed workers and launches the real host"]
fn independent_managed_workers_finish_separate_rounds() {
    let dir = TempDir::new("independent-workers");
    let mut config = base_config(&dir);
    let first = dir.write("first.rs", WORKER_FAST);
    let second = dir.write("second.rs", WORKER_FAST);
    config["programs"] = managed_config(&dir, &first);
    config["programs"]["managed"]["max_workers"] = json!(2);
    config["programs"]["managed"]["submissions"].as_array_mut().unwrap().push(
        json!({"source":text(&second),"language":"rust","trust":"trusted"})
    );
    let mut other = managed_trigger(false);
    other["target"]["program"]["id"] = json!(MANAGED_PROGRAM + 1);
    other["target"]["exclusive_instance"] = json!(true);
    config["triggers"] = json!([managed_trigger(false),other]);
    let path = config_path(&dir, &config);
    let host = Running::start(&path, &["--panel-port", "0"], &[]);
    let url = host.panel_url();
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        let (_, body) = get(&url, "/events");
        let events: Value = serde_json::from_str(&body).unwrap();
        let list = events["events"].as_array().unwrap();
        if list.iter().filter(|event| event["kind"] == "round.finished").count() >= 2 {
            break;
        }
        assert!(Instant::now() < deadline, "{}", host.stderr());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(post_estop(&url, Some("X-HRt-Estop: 1")).0, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "{}", finished.stderr);
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    assert!(!kinds(&events).contains("round.aborted"));
    assert_managed_receipts(&events, "Completed", 2);
    for id in [MANAGED_PROGRAM, MANAGED_PROGRAM+1] {
        assert!(dir.path().join(format!("managed/v{id}/worker.exe")).is_file());
    }
    assert_no_leftovers(&dir);
}

#[cfg(windows)]
#[test]
#[ignore = "real CLI, local headless capture and two reviewed workers"]
fn managed_cli_relays_a_restricted_latest_frame() {
    cli_relay(true, false, false);
}

#[cfg(windows)]
#[test]
#[ignore = "real CLI without a relay grant"]
fn managed_cli_refuses_unlisted_relay() {
    cli_relay(false, false, false);
}

#[cfg(windows)]
#[test]
#[ignore = "real CLI with an overlapping ROI in another worker"]
fn managed_cli_partitions_across_worker_boundaries() {
    cli_relay(true, true, false);
}

#[cfg(windows)]
#[test]
#[ignore = "real CLI with CALL1 entries, ROI2 and terminal forwarding"]
fn managed_named_entries_tagged_roi_relay() {
    cli_relay(true, true, true);
}

#[cfg(windows)]
fn cli_relay(authorized: bool, tiled: bool, tagged: bool) {
    const WORKER: &str = r#"
use std::io::{self, BufRead};
use crate::hrt_roi::*;
fn main() {
    println!("ready");
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let line = if TAGGED {
            let mut fields = line.splitn(4, ' ');
            assert_eq!(fields.next(), Some("CALL1"));
            let number: u64 = fields.next().unwrap().parse().unwrap();
            let function = fields.next().unwrap();
            let payload = fields.next().unwrap();
            assert_eq!(function, if payload.starts_with("ROI2 ") { "predict" } else { "reset" });
            print!("CALL1 {number} ");
            payload
        } else {
            line.as_str()
        };
        if line.starts_with("ROI2 ") {
            let f:Vec<_> = line.splitn(19,' ').collect();
            assert_eq!(f[1],"2");
            assert_eq!(f[4..8], ["0","0","8","16"]);
            assert_eq!(f[12..16], ["8","0","8","16"]);
            for i in [3,11] {
                let h:usize = f[i].parse().unwrap();
                unsafe {
                    assert!(MapViewOfFile(h,2,0,0,4).is_null());
                    let p = MapViewOfFile(h,4,0,0,8*16*4);
                    assert!(!p.is_null());
                    assert_ne!(UnmapViewOfFile(p),0);
                    assert_ne!(CloseHandle(h),0);
                }
            }
            println!("ROI2 {} {} FWD1 {{\"to\":\"T2\",\"roi\":[0,0,8,16],\"args\":42}}", f[2], f[10]);
            continue;
        }
        let f:Vec<_> = line.splitn(10,' ').collect();
        assert_eq!(f[0],"ROI1");
        let h:usize = f[2].parse().unwrap();
        unsafe {
            assert!(MapViewOfFile(h,2,0,0,4).is_null());
            let p = MapViewOfFile(h,4,0,0,4);
            assert!(!p.is_null());
            assert_ne!(UnmapViewOfFile(p),0);
            assert_ne!(CloseHandle(h),0);
        }
        if f[3..7] == ["0","0","16","16"] {
            println!("ROI1 {} FWD1 {{\"to\":\"T2\",\"roi\":[2,2,1,1],\"args\":42}}",f[1]);
        } else {
            if TILED {
                assert_eq!(f[3..7],["0","0","8","16"]);
            } else {
                assert_eq!(f[3..7],["2","2","1","1"]);
            }
            assert_eq!(f[9],"42");
            println!("ROI1 {} true",f[1]);
        }
    }
}
"#;
    let dir = TempDir::new(if authorized { "cli-relay" } else { "cli-denied" });
    let mut config = base_config(&dir);
    let file = dir.write("worker.rs", &format!("const TILED: bool = {tiled}; const TAGGED: bool = {tagged};\n{WORKER}"));
    config["programs"] = managed_config(&dir, &file);
    let m = &mut config["programs"]["managed"];
    m["max_workers"] = json!(2);
    m["roi_protocol"] = json!(true);
    m["roi_relay"] = json!(true);
    m["roi_tiles"] = json!(tiled);
    m["roi_inputs"] = json!(["T1"]);
    if authorized {
        m["relay_grants"] = json!([{"from":"T1","to":"T2"}]);
    }
    let second = m["submissions"][0].clone();
    m["submissions"].as_array_mut().unwrap().push(second);
    let mut sender = managed_trigger(true);
    sender["source"]["first_ms"] = json!(3000);
    sender["rights"] = json!(["fire","renew","commit","run","view","signal","delegate_frame"]);
    sender["capture"] = json!({"feeds":[{"id":1,"roi":{"x":0,"y":0,"w":16,"h":16},
        "formats":["raw"],"window":{"latest":{"count":1,"max_age_ms":10000}}}]});
    let mut receiver = managed_trigger(true);
    receiver["target"]["program"]["id"] = json!(MANAGED_PROGRAM + 1);
    receiver["source"] = json!({"kind":"signal","signal":{"name":"*"}});
    if tiled {
        receiver["capture"] = sender["capture"].clone();
        receiver["capture"]["feeds"][0]["roi"]["w"] = json!(8);
    }
    if tagged {
        sender["target"]["program"]["function"] = json!("predict");
        receiver["target"]["program"]["function"] = json!("reset");
        receiver["target"]["policy"] = json!("ordered");
        m["submissions"][0]["entries"] = json!([{
            "name":"predict", "concurrency":2, "rights":sender["rights"]
        }]);
        m["submissions"][1]["entries"] = json!([{
            "name":"reset", "exclusive":true, "rights":receiver["rights"]
        }]);
    }
    config["triggers"] = json!([sender,receiver,capture_trigger()]);
    let path = config_path(&dir, &config);
    let host = Running::start(&path, &["--panel-port", "0"], &[]);
    let url = host.panel_url();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (_, body) = get(&url, "/events");
        let events: Value = serde_json::from_str(&body).unwrap();
        let list = events["events"].as_array().unwrap();
        let completed = |id: u64| list.iter().any(|queued| {
            queued["kind"] == "program.enqueued" && queued["data"]["program"] == id
                && queued["round"].is_number()
                && list.iter().any(|event| event["kind"] == "round.finished"
                    && event["round"] == queued["round"] && event["trigger"] == queued["trigger"])
        });
        if !authorized {
            assert!(!list.iter().any(|e| e["kind"] == "program.enqueued"
                && e["data"]["program"] == MANAGED_PROGRAM + 1));
            if list.iter().any(|e| e["kind"] == "round.aborted" && e["data"]["reason"] == "Cancelled") {
                break;
            }
        } else if completed(MANAGED_PROGRAM) && completed(MANAGED_PROGRAM + 1) {
            break;
        }
        assert!(Instant::now() < deadline, "{} {:?}", host.stderr(),
            list.iter().rev().take(16).map(|e| &e["kind"]).collect::<Vec<_>>());
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(post_estop(&url, Some("X-HRt-Estop: 1")).0, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "{}", finished.stderr);
    assert_no_leftovers(&dir);
}

#[cfg(windows)]
#[test]
#[ignore = "real host and reviewed slow worker with mixed policies"]
fn managed_latest_retires_replaced_rounds_without_dropping_ordered_events() {
    let dir = TempDir::new("managed-latest");
    let mut config = base_config(&dir);
    let source = dir.write("worker.rs", WORKER_PACED);
    config["programs"] = managed_config(&dir, &source);
    config["programs"]["call_timeout_ms"] = json!(15000);
    let mut latest = managed_trigger(true);
    latest["source"] = json!({"kind":"periodic","first_ms":100,"period_ms":100});
    latest["limits"] = json!({"max_fires":4});
    latest["schedule"] = json!({"max_inflight":4});
    latest["target"]["policy"] = json!("latest");
    latest["target"]["program"]["function"] = json!("screen");
    let mut ordered = latest.clone();
    ordered["target"]["policy"] = json!("ordered");
    ordered["target"]["program"]["function"] = json!("messages");
    ordered["limits"]["max_fires"] = json!(2);
    config["triggers"] = json!([latest,ordered]);
    let path = config_path(&dir, &config);
    let host = Running::start(&path, &["--panel-port", "0"], &[]);
    let url = host.panel_url();
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let (_, body) = get(&url, "/events");
        let events: Value = serde_json::from_str(&body).unwrap();
        let list = events["events"].as_array().unwrap();
        let ended = list.iter().filter(|e| e["kind"] == "round.finished"
            || e["kind"] == "round.aborted").count();
        if ended >= 6 { break; }
        assert!(Instant::now() < deadline, "ended={ended}: {}", host.stderr());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(post_estop(&url, Some("X-HRt-Estop: 1")).0, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "{}", finished.stderr);
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    let rounds = |name: &str| events.iter()
        .filter(|e| e["kind"] == "program.enqueued" && e["data"]["function"] == name)
        .map(|e| e["round"].as_u64().unwrap()).collect::<Vec<_>>();
    let screen = rounds("screen");
    let messages = rounds("messages");
    assert_eq!(screen.len(), 4);
    assert_eq!(messages.len(), 2);
    let count = |id: u64, kind: &str| events.iter()
        .filter(|e| e["round"] == id && e["kind"] == kind).count();
    for &id in screen.iter().chain(&messages) {
        let dropped = screen[1..3].contains(&id);
        assert_eq!(count(id, "program.started"), usize::from(!dropped), "round {id}");
        assert_eq!(count(id, "round.finished"), usize::from(!dropped), "round {id}");
        assert_eq!(count(id, "program.cancelled"), usize::from(dropped), "round {id}");
        assert_eq!(count(id, "round.aborted"), usize::from(dropped), "round {id}");
    }
    assert_no_leftovers(&dir);
}
