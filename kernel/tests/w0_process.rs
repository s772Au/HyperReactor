//! W0.1 and W0.3: the real hr-host process, a recording adapter and the
//! loopback panel.
//!
//! W0.1 starts the same configuration twice, checks the unique run id, the
//! manifest beside the log, and a third start with a recorded id.
//! W0.3 starts a resident host, reads the panel's summary and both event
//! views, compares them with the raw JSONL log and the device's own record,
//! then stops the host through POST /estop and checks the process tree.
//!
//! Both tests write their raw evidence under W0_EVIDENCE_DIR when it is set.
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
#[path = "fixtures/linux_group.rs"]
mod linux_group;

const ADAPTER: &str = include_str!("fixtures/w0/recording_adapter.mjs");
const EXIT_OK: i32 = 0;
const EXIT_ESTOP: i32 = 3;
const PATIENCE: Duration = Duration::from_secs(90);
// Expected default panel projection whitelist. Keep in sync with
// EVENT_DATA_FIELDS in kernel/src/obs/panel.rs when the projection changes.
const PANEL_FIELDS: [&str; 46] = [
    "action",
    "actor",
    "branch",
    "call_id",
    "captured_us",
    "cascaded",
    "changes",
    "config_version",
    "count",
    "deadline_us",
    "effect_id",
    "error",
    "feed",
    "frame_id",
    "frame_ids",
    "from",
    "function",
    "holder",
    "instance",
    "invocation",
    "level",
    "next_due_us",
    "op",
    "origin",
    "outcome",
    "parent_round",
    "path",
    "program",
    "reason",
    "root_round",
    "run_id",
    "scope",
    "source",
    "status",
    "step",
    "step_ticket",
    "stream",
    "target",
    "ticket",
    "to",
    "version",
    "verb",
    "via",
    "wait_us",
    "waited_ms",
    "waited_us",
];

fn evidence_root() -> Option<PathBuf> {
    std::env::var_os("W0_EVIDENCE_DIR").map(PathBuf::from)
}

fn save(dir: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(dir)
        .unwrap_or_else(|error| panic!("create {}: {error}", dir.display()));
    std::fs::write(dir.join(name), text).unwrap_or_else(|error| panic!("write {name}: {error}"));
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("hr-w0-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
    fn path(&self) -> &Path {
        &self.path
    }
    fn marker(&self) -> String {
        self.path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }
    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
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

fn host_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hr-host"))
}

fn fixture_config(
    dir: &TempDir,
    first_ms: u64,
    period_ms: u64,
    max_fires: u64,
    renew: &str,
) -> Value {
    let adapter = dir.write("recording_adapter.mjs", ADAPTER);
    let script = dir.write(
        "model-script.json",
        &serde_json::to_string_pretty(&json!({
            "repeat": true,
            "scripts": [[
                {"type": "function_args_done", "call_id": "w0-click", "name": "click", "arguments": "{\"x\":120,\"y\":80}"},
                {"type": "completed"}
            ]]
        })).unwrap(),
    );
    json!({
        "kernel": {"slots": 8, "admission": {"base_rpm": 600, "hard_rpm": 720, "concurrency": 4}},
        "device": {
            "kind": "browser",
            "node": "node",
            "adapter": text(&adapter),
            "url": "https://w0.test/",
            "headless": true
        },
        "model": {"kind": "script", "path": text(&script)},
        "programs": {"trusted": ["kernel", "any_click", "track_click"]},
        "triggers": [{
            "slot": 0,
            "ring": "reactor",
            "owner": "host",
            "anchor": "self",
            "rights": ["fire", "renew", "commit", "inference", "hid", "view"],
            "root_grants": [
                {"holder": "self", "target": "self", "right": "read"},
                {"holder": "self", "target": "self", "right": "renew"}
            ],
            "source": {"kind": "periodic", "first_ms": first_ms, "period_ms": period_ms},
            "schedule": {"priority": 1, "missed": "skip"},
            "limits": {"max_fires": max_fires, "budget": {"rpm_class": "reserved"}},
            "target": {"kind": "llm"},
            "inference": {"effort": "high", "protocol": "functions"},
            "input": {
                "blocks": [{"kind": "text", "text": "W0.3 sensitive prompt marker: do not show by default"}],
                "tools": {"tail": ["click"]}
            },
            "capture": {"feeds": []},
            "output": {"actions": ["click"]},
            "lifecycle": {"renew_mode": renew}
        }],
        "panel": {"port": 0},
        "obs": {"dir": text(&dir.path().join("obs")), "rotate_bytes": 8388608},
        "security": {"policy": {"rules": {
            "url_scheme": "off", "scene_not_foreground": "off", "target_identity": "off",
            "hit_test_missing": "off", "unidentified_target": "off"
        }}}
    })
}

fn config_path(dir: &TempDir, config: &Value) -> PathBuf {
    dir.write(
        "config.json",
        &serde_json::to_string_pretty(config).unwrap(),
    )
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("bad JSONL line: {error}: {line}"))
        })
        .collect()
}

struct Finished {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Finished {
    fn summary(&self) -> Value {
        let line = self
            .stdout
            .lines()
            .rfind(|line| line.starts_with('{'))
            .unwrap_or_else(|| {
                panic!(
                    "no summary (exit {}): stdout {:?} stderr {:?}",
                    self.code, self.stdout, self.stderr
                )
            });
        serde_json::from_str(line).unwrap_or_else(|error| panic!("bad summary: {error}: {line}"))
    }
}

struct Running {
    child: Arc<Mutex<Child>>,
    stdout: Receiver<String>,
    stdout_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    stderr: Arc<Mutex<String>>,
    stderr_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Running {
    fn start(config: &Path, extra: &[&str], env: &[(&str, &str)]) -> Self {
        let mut command = Command::new(host_bin());
        #[cfg(target_os = "linux")]
        linux_group::isolate(&mut command);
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
        let mut child = command.spawn().expect("start hr-host");
        let (tx, stdout) = channel();
        let out = child.stdout.take().unwrap();
        let stdout_thread = std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let err = child.stderr.take().unwrap();
        let collected = stderr.clone();
        let stderr_thread = std::thread::spawn(move || {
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
        self.stderr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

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
                Err(RecvTimeoutError::Disconnected) => panic!(
                    "host exited before announcing a panel; stderr: {}",
                    self.stderr()
                ),
            }
        }
        panic!("no panel announcement; stderr: {}", self.stderr());
    }

    fn wait(&self) -> Finished {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let status = self
                .child
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .try_wait()
                .unwrap();
            if let Some(status) = status {
                for slot in [&self.stdout_thread, &self.stderr_thread] {
                    if let Some(thread) = slot.lock().unwrap_or_else(PoisonError::into_inner).take()
                    {
                        join_bounded(thread, Duration::from_secs(20));
                    }
                }
                return Finished {
                    code: status.code().unwrap_or(-1),
                    stdout: self.stdout.try_iter().collect::<Vec<_>>().join("\n"),
                    stderr: self.stderr(),
                };
            }
            if Instant::now() >= deadline {
                self.kill_tree();
                panic!("host did not finish; stderr: {}", self.stderr());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn pid(&self) -> u32 {
        self.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .id()
    }

    fn is_running(&self) -> bool {
        self.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_wait()
            .expect("the host can be waited for")
            .is_none()
    }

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

fn http(url: &str, request: &str) -> (u16, String) {
    let rest = url.strip_prefix("http://").expect("a loopback URL");
    let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
    let mut stream = TcpStream::connect(authority)
        .unwrap_or_else(|error| panic!("connect {authority}: {error}"));
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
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

fn post_estop(url: &str, header: Option<&str>, reason: &str) -> (u16, String) {
    let authority = url.trim_start_matches("http://").trim_end_matches('/');
    let body = serde_json::to_string(&json!({"reason": reason})).unwrap();
    let extra = header.map_or(String::new(), |header| format!("{header}\r\n"));
    http(
        url,
        &format!(
            "POST /estop HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
}

#[cfg(windows)]
fn node_processes(_host_pid: u32, marker: &str) -> Vec<(u32, String, String)> {
    let filter = "Name='node.exe'";
    let script = format!(
        "Get-CimInstance Win32_Process -Filter \"{filter}\" | Where-Object {{ $_.CommandLine -like '*{marker}*' }} | ForEach-Object {{ \"$($_.ProcessId)\t$($_.Name)\t$($_.CommandLine)\" }}"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .expect("process lookup");
    assert!(
        output.status.success(),
        "process lookup failed: {}",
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

#[cfg(target_os = "linux")]
fn node_processes(host_pid: u32, marker: &str) -> Vec<(u32, String, String)> {
    linux_snapshot(host_pid)
        .into_iter()
        .filter(|p| p.name.contains("node") && p.command_line.contains(marker))
        .map(|p| (p.pid, p.name, p.command_line))
        .collect()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn node_processes(_host_pid: u32, _marker: &str) -> Vec<(u32, String, String)> {
    Vec::new()
}

fn leftover_processes(host_pid: u32, _marker: &str) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        #[cfg(target_os = "linux")]
        let found: Vec<String> = linux_group::members(host_pid).iter().map(u32::to_string).collect();
        #[cfg(not(target_os = "linux"))]
        let found: Vec<String> = node_processes(host_pid, _marker)
            .into_iter()
            .map(|(pid, name, _)| format!("{pid} {name}"))
            .collect();
        if found.is_empty() || Instant::now() >= deadline {
            return found;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn assert_port_free(url: &str) {
    let authority = url.trim_start_matches("http://").trim_end_matches('/');
    let listener = TcpListener::bind(authority)
        .unwrap_or_else(|error| panic!("panel port {authority} still bound: {error}"));
    drop(listener);
}

fn archive_run(dir: &Path, index: &str, url: &str) {
    let root = match evidence_root() {
        Some(root) => root,
        None => return,
    };
    let out = root.join("w0_1").join(index);
    let obs = dir.join("obs");
    for (name, target) in [
        ("events.jsonl", "events.jsonl"),
        ("events.jsonl.manifest.json", "manifest.json"),
    ] {
        if let Ok(body) = std::fs::read_to_string(obs.join(name)) {
            save(&out, target, &body);
        }
    }
    save(&out, "panel.txt", &format!("{url}\n"));
}

#[test]
fn w0_1_same_config_started_twice_gets_unique_run_ids_and_reproducible_manifests() {
    let dir = TempDir::new("w0-1");
    let config = fixture_config(&dir, 4000, 60_000, 100, "auto");
    let path = config_path(&dir, &config);
    let events_path = dir.path().join("obs/events.jsonl");
    let mut run_ids = Vec::new();
    let mut manifests = Vec::new();

    for index in 0..2 {
        if events_path.exists() {
            // The JSONL sink appends to its file. A run's records are archived
            // before the same configuration starts again.
            let obs = dir.path().join("obs");
            std::fs::rename(&events_path, obs.join(format!("archived-{index}.jsonl"))).unwrap();
            let manifest = obs.join("events.jsonl.manifest.json");
            if manifest.exists() {
                std::fs::rename(
                    &manifest,
                    obs.join(format!("archived-{index}.manifest.json")),
                )
                .unwrap();
            }
        }
        let device_record = text(&dir.path().join(format!("device-{index}.jsonl")));
        let host = Running::start(
            &path,
            &["--self-test"],
            &[
                ("HRT_SELF_TEST_SECONDS", "1"),
                ("W0_DEVICE_RECORD", &device_record),
            ],
        );
        let finished = host.wait();
        assert_eq!(
            finished.code, EXIT_OK,
            "start {index}: stderr {}",
            finished.stderr
        );
        let summary = finished.summary();
        let run_id = summary["run_id"]
            .as_str()
            .expect("the summary carries the run id")
            .to_owned();
        assert!(!run_id.is_empty());
        let events = read_jsonl(&events_path);
        let seqs: Vec<u64> = events
            .iter()
            .filter_map(|event| event["seq"].as_u64())
            .collect();
        assert_eq!(
            seqs,
            (1..=summary["events"]["emitted"].as_u64().unwrap()).collect::<Vec<_>>(),
            "every event is present in order"
        );
        let started = events
            .iter()
            .find(|event| event["kind"] == "host.started")
            .expect("host.started");
        assert_eq!(started["data"]["run_id"], run_id);
        let stopped = events.last().unwrap();
        assert_eq!(stopped["kind"], "host.stopped");
        assert_eq!(stopped["data"]["run_id"], run_id);
        assert_eq!(stopped["data"]["exit_code"], 0);
        assert_eq!(stopped["data"]["outcome"], "stopped");
        assert_eq!(
            summary["events"]["written"].as_u64(),
            Some(seqs.len() as u64),
            "exit flushes every event"
        );

        let manifest_path = PathBuf::from(
            summary["manifest"]
                .as_str()
                .expect("the summary names the manifest"),
        );
        assert_eq!(
            manifest_path,
            dir.path().join("obs/events.jsonl.manifest.json")
        );
        let manifest: Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest["run_id"], run_id);
        assert_eq!(manifest["clock"]["name"], "host_monotonic_us");
        assert_eq!(manifest["clock"]["unit"], "us");
        assert_eq!(manifest["clock"]["start_us"], 0);
        assert_eq!(manifest["config_path"], text(&path));
        assert_eq!(manifest["host_version"], env!("CARGO_PKG_VERSION"));
        assert!(
            manifest["argv"]
                .as_array()
                .unwrap()
                .iter()
                .any(|arg| arg == "--self-test")
        );
        assert!(
            manifest["jsonl"]
                .as_str()
                .is_some_and(|path| path.ends_with("events.jsonl"))
        );
        // Provenance never includes the environment or a key.
        assert!(manifest.get("env").is_none());
        run_ids.push(run_id);
        manifests.push(manifest);

        if evidence_root().is_some() {
            archive_run(
                dir.path(),
                &format!("start-{index}"),
                "panel: disabled in the configuration (port 0)",
            );
            let root = evidence_root()
                .unwrap()
                .join("w0_1")
                .join(format!("start-{index}"));
            save(&root, "stdout.txt", &finished.stdout);
            save(&root, "stderr.txt", &finished.stderr);
            save(&root, "exit_code.txt", &format!("{}\n", finished.code));
            save(
                &root,
                "summary.json",
                &serde_json::to_string_pretty(&summary).unwrap(),
            );
        }
    }
    assert_ne!(
        run_ids[0], run_ids[1],
        "two starts of the same configuration have distinct run ids"
    );
    assert_eq!(
        manifests[0]["config_fnv1a64"], manifests[1]["config_fnv1a64"],
        "the same configuration has the same fingerprint"
    );
    assert_eq!(manifests[0]["features"], manifests[1]["features"]);
    assert_eq!(manifests[0]["target_os"], manifests[1]["target_os"]);
    assert_eq!(manifests[0]["target_arch"], manifests[1]["target_arch"]);

    // A recorded run id can be supplied again: a replay is named by the record.
    let replay_id = format!("{}-replay", run_ids[0]);
    let obs = dir.path().join("obs");
    if events_path.exists() {
        std::fs::rename(&events_path, obs.join("archived-replay.jsonl")).unwrap();
        let manifest = obs.join("events.jsonl.manifest.json");
        if manifest.exists() {
            std::fs::rename(&manifest, obs.join("archived-replay.manifest.json")).unwrap();
        }
    }
    let host = Running::start(
        &path,
        &["--self-test", "--run-id", &replay_id],
        &[("HRT_SELF_TEST_SECONDS", "1")],
    );
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_OK, "replay stderr {}", finished.stderr);
    let summary = finished.summary();
    assert_eq!(summary["run_id"], replay_id);
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(obs.join("events.jsonl.manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["run_id"], replay_id);
    let events = read_jsonl(&events_path);
    assert_eq!(
        events
            .iter()
            .find(|event| event["kind"] == "host.started")
            .unwrap()["data"]["run_id"],
        replay_id
    );
    assert_eq!(events.last().unwrap()["data"]["run_id"], replay_id);
    if let Some(root) = evidence_root() {
        archive_run(
            dir.path(),
            "replay",
            "panel: disabled in the configuration (port 0)",
        );
        let out = root.join("w0_1").join("replay");
        save(&out, "stdout.txt", &finished.stdout);
        save(&out, "stderr.txt", &finished.stderr);
        save(&out, "exit_code.txt", &format!("{}\n", finished.code));
        save(
            &out,
            "summary.json",
            &serde_json::to_string_pretty(&summary).unwrap(),
        );
        save(
            &root.join("w0_1"),
            "run-ids.txt",
            &format!(
                "start-0: {}\nstart-1: {}\nreplay: {}\n",
                run_ids[0], run_ids[1], replay_id
            ),
        );
    }
}

#[test]
fn w0_3_panel_view_raw_events_and_device_record_agree_and_panel_stop_leaves_nothing() {
    let dir = TempDir::new("w0-3");
    let config = fixture_config(&dir, 4000, 60_000, 2, "auto");
    let path = config_path(&dir, &config);
    let device_record_path = dir.path().join("device-record.jsonl");
    let host = Running::start(
        &path,
        &["--panel-port", "0"],
        &[("W0_DEVICE_RECORD", &text(&device_record_path))],
    );
    let url = host.panel_url();

    // Wait for the first round to end and the event stream to be quiet.
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last_latest = 0u64;
    let mut quiet_since = Instant::now();
    let (raw_events, summary) = loop {
        let (status, body) = get(&url, "/events?raw=1");
        assert_eq!(status, 200, "panel events: {body}");
        let raw: Value = serde_json::from_str(&body).unwrap();
        let latest = raw["latest"].as_u64().unwrap_or(0);
        if latest != last_latest {
            last_latest = latest;
            quiet_since = Instant::now();
        }
        let ended = raw["events"].as_array().is_some_and(|events| {
            events
                .iter()
                .any(|event| event["kind"] == "round.finished" || event["kind"] == "round.aborted")
        });
        if ended && quiet_since.elapsed() >= Duration::from_millis(600) {
            let (status, body) = get(&url, "/summary");
            assert_eq!(status, 200, "panel summary: {body}");
            let summary: Value = serde_json::from_str(&body).unwrap();
            if summary["seq"].as_u64() == Some(latest) {
                break (raw, summary);
            }
        }
        assert!(
            Instant::now() < deadline,
            "host never produced a quiet finished round; stderr: {}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let (status, default_body) = get(&url, "/events");
    assert_eq!(status, 200);
    let default_events: Value = serde_json::from_str(&default_body).unwrap();
    assert_eq!(
        default_events["latest"], raw_events["latest"],
        "the default view is the same stream"
    );
    let latest = raw_events["latest"].as_u64().unwrap();
    let raw_list = raw_events["events"].as_array().unwrap();
    let default_list = default_events["events"].as_array().unwrap();
    assert_eq!(raw_list.len(), default_list.len());
    let raw_seqs: Vec<u64> = raw_list
        .iter()
        .map(|event| event["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(
        raw_seqs,
        (1..=latest).collect::<Vec<_>>(),
        "the panel holds the whole event stream in seq order"
    );

    // Default view: only whitelisted fields. The config path, the timeline
    // payload (which carries model transport timestamps) and config before/after
    // values are raw-only. Correlation ids are whitelisted and stay visible.
    for (raw, public) in raw_list.iter().zip(default_list) {
        assert_eq!(public["seq"], raw["seq"]);
        assert_eq!(public["at_us"], raw["at_us"]);
        assert_eq!(public["kind"], raw["kind"]);
        if let Some(data) = public["data"].as_object() {
            for key in data.keys() {
                assert!(
                    PANEL_FIELDS.contains(&key.as_str()),
                    "the default view exposes non-whitelisted field {key}"
                );
            }
        }
        if raw["kind"] == "host.started" {
            assert!(
                raw["data"]["file"].is_string(),
                "raw host.started names the configuration"
            );
            assert!(
                public["data"].get("file").is_none(),
                "the default view hides the configuration path"
            );
            assert_eq!(
                public["data"]["run_id"], raw["data"]["run_id"],
                "run_id is safe and visible by default"
            );
        }
        if raw["kind"] == "round.timeline" {
            assert!(
                raw["data"]["sent_us"].is_u64(),
                "raw timeline carries the transport stages"
            );
            assert!(
                public["data"]
                    .as_object()
                    .is_some_and(|data| data.is_empty()),
                "the default view hides raw timeline payload"
            );
        }
    }
    let raw_started = raw_list
        .iter()
        .find(|event| event["kind"] == "host.started")
        .expect("host.started");
    let run_id = raw_started["data"]["run_id"]
        .as_str()
        .expect("host.started carries the run id")
        .to_owned();
    let raw_timeline = raw_list
        .iter()
        .find(|event| event["kind"] == "round.timeline")
        .expect("round.timeline");
    assert!(raw_timeline["data"]["sent_us"].is_u64());
    assert!(
        raw_started["data"]["file"]
            .as_str()
            .is_some_and(|file| file.ends_with("config.json"))
    );

    // Panel summary against the same event stream.
    assert_eq!(
        summary["counts"]["events"].as_u64(),
        Some(latest),
        "summary counts every event in the stream"
    );
    let count_kind = |kind: &str| {
        raw_list
            .iter()
            .filter(|event| event["kind"] == kind)
            .count() as u64
    };
    assert_eq!(
        summary["counts"]["rounds"].as_u64(),
        Some(count_kind("round.started"))
    );
    assert_eq!(
        summary["counts"]["effects_queued"].as_u64(),
        Some(count_kind("effect.queued"))
    );
    assert_eq!(
        summary["counts"]["effects_dispatched"].as_u64(),
        Some(count_kind("effect.dispatched"))
    );
    assert_eq!(
        summary["counts"]["effects_applied"].as_u64(),
        Some(count_kind("effect.applied"))
    );
    assert_eq!(
        summary["counts"]["effects_rejected"].as_u64(),
        Some(count_kind("effect.rejected"))
    );
    assert_eq!(
        summary["counts"]["effects_uncertain"].as_u64(),
        Some(count_kind("effect.uncertain"))
    );
    assert_eq!(summary["counts"]["estops"].as_u64(), Some(0));
    assert!(
        count_kind("round.started") >= 1 && count_kind("effect.applied") >= 1,
        "raw events: {raw_events:#}\nsummary: {summary:#}\nstderr: {}",
        host.stderr()
    );
    let summary_rounds: BTreeSet<u64> = summary["rounds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|round| round["round"].as_u64())
        .collect();
    let raw_rounds: BTreeSet<u64> = raw_list
        .iter()
        .filter(|event| event["kind"] == "round.started")
        .filter_map(|event| event["round"].as_u64())
        .collect();
    assert_eq!(summary_rounds, raw_rounds);
    let summary_effects: BTreeMap<(u64, u64), String> = summary["effects"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|effect| {
            Some((
                (effect["round"].as_u64()?, effect["effect_id"].as_u64()?),
                effect["status"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let raw_effects: BTreeMap<(u64, u64), String> = raw_list
        .iter()
        .filter(|event| event["kind"] == "effect.applied")
        .filter_map(|event| {
            Some((
                (
                    event["round"].as_u64()?,
                    event["data"]["effect_id"].as_u64()?,
                ),
                "applied".to_owned(),
            ))
        })
        .collect();
    for (key, status) in &raw_effects {
        assert_eq!(
            summary_effects.get(key),
            Some(status),
            "summary effect {key:?} agrees with the event stream"
        );
    }
    let raw_dispatched: BTreeMap<u64, String> = raw_list
        .iter()
        .filter(|event| event["kind"] == "effect.dispatched")
        .filter_map(|event| {
            Some((
                event["data"]["ticket"].as_u64()?,
                event["data"]["op"].as_str()?.to_owned(),
            ))
        })
        .collect();
    assert_eq!(
        raw_dispatched.len(),
        raw_effects.len(),
        "each dispatched device act has a terminal applied event"
    );

    // The device's own record, keyed by the same adapter tickets.
    let devices = read_jsonl(&device_record_path);
    let device_acts: Vec<&Value> = devices
        .iter()
        .filter(|record| record["dir"] == "in" && record["msg"]["type"] == "act")
        .collect();
    let device_applied: Vec<&Value> = devices
        .iter()
        .filter(|record| {
            record["dir"] == "out"
                && record["msg"]["type"] == "act"
                && record["msg"]["status"] == "applied"
        })
        .collect();
    let device_tickets: BTreeSet<u64> = device_acts
        .iter()
        .filter_map(|record| record["msg"]["id"].as_u64())
        .collect();
    let event_tickets: BTreeSet<u64> = raw_dispatched.keys().copied().collect();
    assert_eq!(
        device_tickets, event_tickets,
        "device wire ids equal the effect.dispatched tickets"
    );
    assert_eq!(
        device_acts.len(),
        raw_dispatched.len(),
        "every dispatched effect reached the device once"
    );
    assert_eq!(
        device_applied.len(),
        raw_effects.len(),
        "every applied effect was acknowledged by the device"
    );
    assert_eq!(
        summary["counts"]["effects_applied"].as_u64(),
        Some(device_applied.len() as u64),
        "panel action count equals device acknowledgements"
    );
    for record in &device_acts {
        assert_eq!(record["msg"]["op"], "click");
        assert_eq!(record["msg"]["at"]["x"], 120.0);
        assert_eq!(record["msg"]["at"]["y"], 80.0);
    }
    assert_eq!(
        raw_dispatched.values().next().map(String::as_str),
        Some("click")
    );

    // Process tree before the stop: the adapter is running under the host.
    let before = node_processes(host.pid(), &dir.marker());
    assert!(
        !before.is_empty(),
        "the recording adapter is a running child process"
    );
    assert!(host.stderr().is_empty() || !host.stderr().contains("panicked"));

    // Without the header the panel refuses and nothing stops.
    let (status, _) = post_estop(&url, None, "w0.3 unauthorised");
    assert_eq!(status, 403);
    // Fetching summary again must still work: the host is alive.
    let (status, _) = get(&url, "/summary");
    assert_eq!(status, 200);

    let (status, body) = post_estop(&url, Some("X-HRt-Estop: 1"), "w0.3-panel-estop");
    assert_eq!(status, 200, "{body}");
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);
    let final_summary = finished.summary();
    assert_eq!(final_summary["outcome"], "estop");
    assert_eq!(
        final_summary["run_id"], run_id,
        "the final summary names the run the panel showed"
    );

    let final_events = read_jsonl(&dir.path().join("obs/events.jsonl"));
    // The panel snapshot is a prefix of the flushed log, event for event.
    assert!(final_events.len() >= raw_list.len());
    for (index, raw) in raw_list.iter().enumerate() {
        assert_eq!(
            &final_events[index], raw,
            "raw panel event {index} equals the JSONL log line"
        );
    }
    let stopped = final_events.last().unwrap();
    assert_eq!(stopped["kind"], "host.stopped");
    assert_eq!(stopped["data"]["outcome"], "estop");
    assert_eq!(stopped["data"]["exit_code"], 3);
    assert_eq!(stopped["data"]["run_id"], run_id);
    let estop_index = final_events
        .iter()
        .position(|event| event["kind"] == "estop")
        .expect("an estop event");
    assert_eq!(
        final_events[estop_index]["data"]["reason"],
        "panel: w0.3-panel-estop"
    );
    assert_eq!(final_events[estop_index]["data"]["source"], "host");
    for event in &final_events[estop_index + 1..] {
        assert_ne!(
            event["kind"], "round.started",
            "no round starts after the panel stop"
        );
        assert_ne!(
            event["kind"], "effect.dispatched",
            "no effect is dispatched after the panel stop"
        );
        assert_ne!(
            event["kind"], "effect.queued",
            "no effect is queued after the panel stop"
        );
    }
    let final_manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("obs/events.jsonl.manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(final_manifest["run_id"], run_id);
    assert_eq!(final_manifest["panel"], url);

    // The device saw estop after the last act and no act after estop.
    let final_devices = read_jsonl(&device_record_path);
    let estop_device = final_devices
        .iter()
        .position(|record| record["dir"] == "in" && record["msg"]["type"] == "estop")
        .expect("the device received estop");
    assert!(
        final_devices[estop_device + 1..]
            .iter()
            .all(|record| !(record["dir"] == "in" && record["msg"]["type"] == "act")),
        "the device received no act after estop"
    );
    assert_eq!(
        final_devices
            .iter()
            .filter(|record| record["dir"] == "in" && record["msg"]["type"] == "act")
            .count(),
        device_acts.len(),
        "the stop added no act"
    );

    // No host child remains and the panel port is free.
    let leftovers = leftover_processes(host.pid(), &dir.marker());
    assert!(leftovers.is_empty(), "processes left behind: {leftovers:?}");
    assert_port_free(&url);
    assert!(!raw_seqs.is_empty());

    if let Some(root) = evidence_root() {
        let out = root.join("w0_3");
        save(
            &out,
            "panel-summary-before-stop.json",
            &serde_json::to_string_pretty(&summary).unwrap(),
        );
        save(
            &out,
            "panel-events-raw-before-stop.json",
            &serde_json::to_string_pretty(&raw_events).unwrap(),
        );
        save(
            &out,
            "panel-events-default-before-stop.json",
            &serde_json::to_string_pretty(&default_events).unwrap(),
        );
        save(
            &out,
            "panel-summary-after-stop.json",
            &serde_json::to_string_pretty(&final_summary).unwrap(),
        );
        save(
            &out,
            "events.jsonl",
            &std::fs::read_to_string(dir.path().join("obs/events.jsonl")).unwrap(),
        );
        save(
            &out,
            "manifest.json",
            &std::fs::read_to_string(dir.path().join("obs/events.jsonl.manifest.json")).unwrap(),
        );
        save(
            &out,
            "device-record.jsonl",
            &std::fs::read_to_string(&device_record_path).unwrap(),
        );
        save(&out, "host.stdout.txt", &finished.stdout);
        save(&out, "host.stderr.txt", &finished.stderr);
        save(&out, "exit-code.txt", &format!("{}\n", finished.code));
        save(
            &out,
            "processes-before-stop.txt",
            &before
                .iter()
                .map(|(pid, name, cmd)| format!("{pid}\t{name}\t{cmd}\n"))
                .collect::<String>(),
        );
        save(
            &out,
            "processes-after-stop.txt",
            &format!(
                "leftover fixture processes: {:?}\npanel port free: true\n",
                leftovers
            ),
        );
        let evidence = json!({
            "run_id": run_id, "latest_seq_before_stop": latest, "raw_events_before_stop": raw_list.len(),
            "final_events": final_events.len(), "estop_seq": final_events[estop_index]["seq"],
            "device_acts": device_acts.len(), "device_applied": device_applied.len(),
            "device_tickets": device_tickets, "event_tickets": event_tickets,
            "summary_counts": summary["counts"], "final_exit_code": finished.code,
            "panel_vs_raw": "equal prefix", "panel_default_hides_raw": true,
            "no_round_or_dispatch_after_estop": true, "leftover_processes": leftovers,
            "device_record_count": final_devices.len(),
        });
        save(
            &out,
            "assertions.json",
            &serde_json::to_string_pretty(&evidence).unwrap(),
        );
        println!(
            "W0.3_EVIDENCE {}",
            serde_json::to_string(&evidence).unwrap()
        );
    }
    let _ = raw_started;
}

/// W0.3b: the panel stops a resident host while a model round has a click in
/// flight on a device that never acknowledges anything. The round and the
/// effect each still get exactly one terminal event, the device is asked to
/// stop once, nothing is replayed and no process is left behind.
#[test]
fn w0_3b_panel_estop_with_unacknowledged_effect_settles_round_and_effect_once() {
    let dir = TempDir::new("w0-3b");
    // The Trigger has no deadline for its effect. Its first fire is late
    // enough for the adapter to have answered the scene observation (a once
    // at 0 can race the adapter startup and be refused as scene_unknown).
    let config = fixture_config(&dir, 4000, 60_000, 1, "auto");
    let path = config_path(&dir, &config);
    let device_record_path = dir.path().join("device-record.jsonl");
    let host = Running::start(
        &path,
        &["--panel-port", "0"],
        &[
            ("W0_DEVICE_RECORD", &text(&device_record_path)),
            ("W0_DEVICE_NO_ACK_ACT", "1"),
        ],
    );
    let url = host.panel_url();

    // Wait until the click has reached the device and the host still waits:
    // there is no deadline on the effect and no receipt has arrived.
    let deadline = Instant::now() + Duration::from_secs(30);
    let raw_events: Value = loop {
        if device_record_path.exists() {
            let records = read_jsonl(&device_record_path);
            let reached = records
                .iter()
                .any(|record| record["dir"] == "in" && record["msg"]["type"] == "act");
            if reached {
                let (status, body) = get(&url, "/events?raw=1");
                assert_eq!(status, 200, "panel events: {body}");
                let raw: Value = serde_json::from_str(&body).unwrap();
                if raw["events"].as_array().is_some_and(|events| {
                    events
                        .iter()
                        .any(|event| event["kind"] == "effect.dispatched")
                }) {
                    break raw;
                }
            }
        }
        if Instant::now() >= deadline {
            let (_, body) = get(&url, "/events?raw=1");
            let (_, summary) = get(&url, "/summary");
            panic!(
                "the click never reached the device; stderr: {}\nevents: {body}\nsummary: {summary}",
                host.stderr()
            );
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        host.is_running(),
        "an unacknowledged effect without a deadline does not exit the host: {}",
        host.stderr()
    );
    let events_before: Vec<Value> = raw_events["events"].as_array().unwrap().clone();
    assert!(
        events_before
            .iter()
            .any(|event| event["kind"] == "round.cancelling" || event["kind"] == "round.started")
    );
    assert!(
        events_before
            .iter()
            .all(|event| event["kind"] != "round.aborted" && event["kind"] != "round.finished"),
        "the round is still in flight before the stop"
    );
    assert!(
        events_before
            .iter()
            .all(|event| event["kind"] != "effect.applied"
                && event["kind"] != "effect.uncertain"
                && event["kind"] != "effect.rejected"),
        "the effect is still in flight before the stop"
    );

    let started = Instant::now();
    let (status, body) = post_estop(&url, Some("X-HRt-Estop: 1"), "w0.3b-no-ack-estop");
    assert_eq!(status, 200, "{body}");
    let finished = host.wait();
    let elapsed = started.elapsed();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);
    let summary = finished.summary();
    assert_eq!(summary["outcome"], "estop");
    assert_eq!(summary["drained"], false);
    assert_eq!(summary["rounds"], 1);
    assert_eq!(
        summary["effects"]["applied"], 0,
        "an unacknowledged effect is never reported applied: {summary}"
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "the bounded stop settlement does not hang: {elapsed:?}"
    );

    let events = read_jsonl(&dir.path().join("obs/events.jsonl"));
    let count = |kind: &str| events.iter().filter(|event| event["kind"] == kind).count();
    assert_eq!(count("round.started"), 1);
    assert_eq!(
        count("round.aborted"),
        1,
        "the interrupted round has exactly one terminal explanation: {events:#?}"
    );
    assert_eq!(
        count("round.finished"),
        0,
        "the interrupted round did not finish normally"
    );
    assert_eq!(count("effect.queued"), 1);
    assert_eq!(count("effect.dispatched"), 1);
    assert_eq!(
        count("effect.uncertain"),
        1,
        "the unacknowledged effect is reported unknown exactly once: {events:#?}"
    );
    assert_eq!(count("effect.applied"), 0);
    assert_eq!(count("effect.rejected"), 0);
    let uncertain = events
        .iter()
        .find(|event| event["kind"] == "effect.uncertain")
        .unwrap();
    let dispatched = events
        .iter()
        .find(|event| event["kind"] == "effect.dispatched")
        .unwrap();
    assert_eq!(uncertain["round"], dispatched["round"]);
    assert_eq!(
        uncertain["data"]["effect_id"],
        dispatched["data"]["effect_id"]
    );
    assert_eq!(
        uncertain["data"]["ticket"], dispatched["data"]["ticket"],
        "the unknown effect carries the ticket it was dispatched under"
    );
    assert_eq!(
        uncertain["data"]["reason"],
        "no receipt before the emergency-stop deadline"
    );
    let aborted = events
        .iter()
        .find(|event| event["kind"] == "round.aborted")
        .unwrap();
    let estop = events
        .iter()
        .find(|event| event["kind"] == "estop")
        .unwrap();
    assert_eq!(estop["data"]["reason"], "panel: w0.3b-no-ack-estop");
    assert_eq!(aborted["round"], dispatched["round"]);
    let estop_seq = estop["seq"].as_u64().unwrap();
    for event in events
        .iter()
        .filter(|event| event["seq"].as_u64().unwrap() > estop_seq)
    {
        assert_ne!(event["kind"], "round.started");
        assert_ne!(event["kind"], "effect.queued");
        assert_ne!(event["kind"], "effect.dispatched");
    }
    let stopped = events.last().unwrap();
    assert_eq!(stopped["kind"], "host.stopped");
    assert_eq!(stopped["data"]["exit_code"], 3);
    assert_eq!(stopped["data"]["outcome"], "estop");

    // The device received the one act and one estop; the act was never
    // acknowledged as applied and nothing was sent after the stop.
    let records = read_jsonl(&device_record_path);
    let acts: Vec<&Value> = records
        .iter()
        .filter(|record| record["dir"] == "in" && record["msg"]["type"] == "act")
        .collect();
    let applied: Vec<&Value> = records
        .iter()
        .filter(|record| record["dir"] == "out" && record["msg"]["type"] == "act")
        .collect();
    let estops: Vec<&Value> = records
        .iter()
        .filter(|record| record["dir"] == "in" && record["msg"]["type"] == "estop")
        .collect();
    assert_eq!(
        acts.len(),
        1,
        "the device saw exactly one click before the stop"
    );
    assert_eq!(
        applied.len(),
        0,
        "the recording device never acknowledged the click"
    );
    assert_eq!(
        estops.len(),
        1,
        "the device received the emergency stop once"
    );
    assert_eq!(
        acts[0]["msg"]["id"],
        dispatched["data"]["ticket"].as_u64().unwrap()
    );
    let last_estop_record = records
        .iter()
        .rposition(|record| record["dir"] == "in" && record["msg"]["type"] == "estop")
        .unwrap();
    assert!(
        records[last_estop_record + 1..]
            .iter()
            .all(|record| !(record["dir"] == "in" && record["msg"]["type"] == "act")),
        "nothing was replayed after the stop"
    );

    let leftovers = leftover_processes(host.pid(), &dir.marker());
    assert!(leftovers.is_empty(), "processes left behind: {leftovers:?}");
    assert_port_free(&url);

    if let Some(root) = evidence_root() {
        let out = root.join("w0_3b");
        save(
            &out,
            "events.jsonl",
            &std::fs::read_to_string(dir.path().join("obs/events.jsonl")).unwrap(),
        );
        save(
            &out,
            "manifest.json",
            &std::fs::read_to_string(dir.path().join("obs/events.jsonl.manifest.json")).unwrap(),
        );
        save(
            &out,
            "device-record.jsonl",
            &std::fs::read_to_string(&device_record_path).unwrap(),
        );
        save(&out, "host.stdout.txt", &finished.stdout);
        save(&out, "host.stderr.txt", &finished.stderr);
        save(&out, "exit-code.txt", &format!("{}\n", finished.code));
        let evidence = json!({
            "run_id": summary["run_id"],
            "exit_code": finished.code,
            "stop_to_exit_ms": elapsed.as_millis(),
            "rounds_started": count("round.started"),
            "round_aborted": count("round.aborted"),
            "round_finished": count("round.finished"),
            "effect_dispatched": count("effect.dispatched"),
            "effect_uncertain": count("effect.uncertain"),
            "effect_applied": count("effect.applied"),
            "effect_rejected": count("effect.rejected"),
            "ticket": dispatched["data"]["ticket"],
            "abort_reason": aborted["data"]["reason"],
            "uncertain_reason": uncertain["data"]["reason"],
            "device_act_received": acts.len(),
            "device_act_acknowledged": applied.len(),
            "device_estop_received": estops.len(),
            "leftover_processes": leftovers,
        });
        save(
            &out,
            "assertions.json",
            &serde_json::to_string_pretty(&evidence).unwrap(),
        );
        println!(
            "W0.3b_EVIDENCE {}",
            serde_json::to_string(&evidence).unwrap()
        );
    }
}

/// W0.3c process-level check of the W9.2 revocation case: a scripted model
/// clicks, revokes its own HID while the click is still held by the device,
/// and tries a second click. The kernel denies the waiting second click
/// before the bridge sees it. The JSONL log must hold one applied terminal
/// for the first click and one rejected terminal with a reason for the
/// second, both under the same round, and the device must see only one act.
#[test]
fn w0_3c_process_revocation_while_click_waits_leaves_no_queued_orphan_effect() {
    let dir = TempDir::new("w0-3c");
    let mut config = fixture_config(&dir, 4000, 60_000, 1, "auto");
    config["triggers"][0]["ring"] = json!("system");
    config["triggers"][0]["rights"] = json!([
        "fire",
        "renew",
        "commit",
        "inference",
        "hid",
        "view",
        "revoke"
    ]);
    config["triggers"][0]["root_grants"] = json!([
        {"holder": "self", "target": "self", "right": "read"},
        {"holder": "self", "target": "self", "right": "renew"},
        {"holder": "self", "target": "self", "right": "revoke"},
        {"holder": "self", "target": "self", "right": "hid"}
    ]);
    dir.write(
        "model-script.json",
        &serde_json::to_string_pretty(&json!({
            "repeat": false,
            "scripts": [[
                {"type": "function_args_done", "call_id": "w0-c1", "name": "click", "arguments": "{\"x\":12,\"y\":14}"},
                {"type": "function_args_done", "call_id": "w0-tg", "name": "tg", "arguments": "{\"cmd\":\"revoke T1 hid\"}"},
                {"type": "function_args_done", "call_id": "w0-c2", "name": "click", "arguments": "{\"x\":30,\"y\":40}"},
                {"type": "completed"}
            ]]
        })).unwrap(),
    );
    let path = config_path(&dir, &config);
    let device_record_path = dir.path().join("device-record.jsonl");
    let host = Running::start(
        &path,
        &["--panel-port", "0"],
        &[
            ("W0_DEVICE_RECORD", &text(&device_record_path)),
            ("W0_DEVICE_HOLD_ACT_MS", "600"),
        ],
    );
    let url = host.panel_url();

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last_latest = 0u64;
    let mut quiet_since = Instant::now();
    let raw_events: Value = loop {
        let (status, body) = get(&url, "/events?raw=1");
        assert_eq!(status, 200, "panel events: {body}");
        let raw: Value = serde_json::from_str(&body).unwrap();
        let latest = raw["latest"].as_u64().unwrap_or(0);
        if latest != last_latest {
            last_latest = latest;
            quiet_since = Instant::now();
        }
        let ended = raw["events"].as_array().is_some_and(|events| {
            events
                .iter()
                .any(|event| event["kind"] == "round.finished" || event["kind"] == "round.aborted")
        });
        if ended && quiet_since.elapsed() >= Duration::from_millis(400) {
            break raw;
        }
        assert!(
            Instant::now() < deadline,
            "the revocation round never ended; stderr: {}\nevents: {raw:#}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(40));
    };
    let (status, body) = get(&url, "/summary");
    assert_eq!(status, 200);
    let summary: Value = serde_json::from_str(&body).unwrap();

    let events = raw_events["events"].as_array().unwrap();
    let count = |kind: &str| events.iter().filter(|event| event["kind"] == kind).count();
    assert_eq!(count("round.started"), 1, "one round: {raw_events:#}");
    assert_eq!(
        count("round.finished"),
        1,
        "the round finishes after the held click: {raw_events:#}"
    );
    assert_eq!(count("round.aborted"), 0);
    assert_eq!(
        count("effect.queued"),
        2,
        "both clicks were queued: {raw_events:#}"
    );
    assert_eq!(
        count("effect.dispatched"),
        1,
        "only the first click reached the device bridge: {raw_events:#}"
    );
    assert_eq!(
        count("effect.applied"),
        1,
        "only the first click was applied: {raw_events:#}"
    );
    assert_eq!(
        count("effect.rejected"),
        1,
        "the denied waiting click has one terminal rejection: {raw_events:#}"
    );
    let rejected = events
        .iter()
        .find(|event| event["kind"] == "effect.rejected")
        .expect("the rejection event");
    let applied = events
        .iter()
        .find(|event| event["kind"] == "effect.applied")
        .expect("the applied event");
    let round = applied["round"].as_u64().unwrap();
    assert_eq!(
        rejected["round"], round,
        "the rejection belongs to the same round"
    );
    assert_ne!(rejected["data"]["effect_id"], applied["data"]["effect_id"]);
    assert_eq!(rejected["data"]["op"], "click");
    let reason = rejected["data"]["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("denied before dispatch"),
        "the rejection says why: {reason}"
    );
    assert!(
        rejected["data"].get("ticket").is_none(),
        "a never-dispatched effect has no device ticket"
    );
    assert_eq!(applied["data"]["effect_id"], 1);
    assert!(
        rejected["data"]["effect_id"].as_u64().unwrap()
            > applied["data"]["effect_id"].as_u64().unwrap()
    );
    for effect_id in [1, 2] {
        let terminals = events
            .iter()
            .filter(|event| {
                event["round"] == round
                    && event["data"]["effect_id"] == effect_id
                    && matches!(
                        event["kind"].as_str(),
                        Some("effect.applied" | "effect.rejected" | "effect.uncertain")
                    )
            })
            .count();
        assert_eq!(terminals, 1, "effect {effect_id} has exactly one terminal");
    }
    let rejected_seq = rejected["seq"].as_u64().unwrap();
    let committed = events
        .iter()
        .find(|event| event["kind"] == "round.committed")
        .unwrap();
    assert!(
        rejected_seq < committed["seq"].as_u64().unwrap(),
        "the rejection is reported before the commit"
    );
    assert_eq!(summary["counts"]["effects_applied"].as_u64(), Some(1));
    assert_eq!(summary["counts"]["effects_rejected"].as_u64(), Some(1));
    assert_eq!(summary["counts"]["effects_queued"].as_u64(), Some(2));
    let t1 = summary["triggers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|trigger| trigger["label"] == "T1")
        .expect("T1 is in the panel summary");
    assert!(
        matches!(
            t1["status"].as_str(),
            Some("revoked" | "exhausted" | "finished")
        ),
        "T1 ended after its HID right was revoked: {t1}"
    );

    let records = read_jsonl(&device_record_path);
    let acts: Vec<&Value> = records
        .iter()
        .filter(|record| record["dir"] == "in" && record["msg"]["type"] == "act")
        .collect();
    assert_eq!(acts.len(), 1, "the device saw only the first click");
    assert_eq!(
        acts[0]["msg"]["id"],
        applied["data"]["ticket"].as_u64().unwrap()
    );

    let (status, body) = post_estop(&url, Some("X-HRt-Estop: 1"), "w0.3c-done");
    assert_eq!(status, 200, "{body}");
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);
    let final_events = read_jsonl(&dir.path().join("obs/events.jsonl"));
    let final_count = |kind: &str| {
        final_events
            .iter()
            .filter(|event| event["kind"] == kind)
            .count()
    };
    assert_eq!(
        final_count("effect.applied"),
        1,
        "no replay or extra terminal after the stop"
    );
    assert_eq!(final_count("effect.rejected"), 1);
    assert_eq!(final_count("round.finished"), 1);
    assert_eq!(final_count("round.aborted"), 0);
    let leftovers = leftover_processes(host.pid(), &dir.marker());
    assert!(leftovers.is_empty(), "processes left behind: {leftovers:?}");
    assert_port_free(&url);

    if let Some(root) = evidence_root() {
        let out = root.join("w0_3c");
        save(
            &out,
            "events.jsonl",
            &std::fs::read_to_string(dir.path().join("obs/events.jsonl")).unwrap(),
        );
        save(
            &out,
            "panel-events-before-stop.json",
            &serde_json::to_string_pretty(&raw_events).unwrap(),
        );
        save(
            &out,
            "panel-summary-before-stop.json",
            &serde_json::to_string_pretty(&summary).unwrap(),
        );
        save(
            &out,
            "device-record.jsonl",
            &std::fs::read_to_string(&device_record_path).unwrap(),
        );
        save(
            &out,
            "manifest.json",
            &std::fs::read_to_string(dir.path().join("obs/events.jsonl.manifest.json")).unwrap(),
        );
        save(&out, "host.stdout.txt", &finished.stdout);
        save(&out, "host.stderr.txt", &finished.stderr);
        let evidence = json!({
            "run_id": finished.summary()["run_id"],
            "round": round,
            "effects_queued": count("effect.queued"), "effects_dispatched": count("effect.dispatched"),
            "effects_applied": count("effect.applied"), "effects_rejected": count("effect.rejected"),
            "rejection": {"effect_id": rejected["data"]["effect_id"], "op": rejected["data"]["op"], "reason": reason, "ticket": rejected["data"].get("ticket")},
            "applied": {"effect_id": applied["data"]["effect_id"], "ticket": applied["data"]["ticket"]},
            "round_terminals": ["round.committed", "round.finished"], "device_acts": acts.len(),
            "leftover_processes": leftovers,
        });
        save(
            &out,
            "assertions.json",
            &serde_json::to_string_pretty(&evidence).unwrap(),
        );
        println!(
            "W0.3c_EVIDENCE {}",
            serde_json::to_string(&evidence).unwrap()
        );
    }
}

/// W0.3d (review W0-r1 S3): a configuration the host refuses prints nothing
/// on stdout; the run id is announced only after validation and registration
/// succeed. The refused process exits 2 and never spawns the adapter.
#[test]
fn w0_3d_refused_configuration_prints_no_run_line_on_stdout() {
    let dir = TempDir::new("w0-3d");
    let mut config = fixture_config(&dir, 4000, 60_000, 1, "auto");
    config["triggers"][0]["limits"]["budget"]["rpm_class"] = json!("not-a-class");
    let path = config_path(&dir, &config);
    let host = Running::start(&path, &[], &[]);
    let finished = host.wait();
    assert_eq!(
        finished.code, 2,
        "a refused configuration exits 2; stderr: {}",
        finished.stderr
    );
    assert!(
        finished.stdout.is_empty(),
        "a refused configuration prints nothing on stdout (no run id before validation): {:?}",
        finished.stdout
    );
    assert!(
        finished.stderr.contains("config error"),
        "the refusal is explained: {}",
        finished.stderr
    );
    assert!(
        finished.stderr.contains("rpm_class"),
        "the bad field is named: {}",
        finished.stderr
    );
    assert!(
        !dir.path().join("obs/events.jsonl").exists(),
        "nothing was started"
    );
    assert!(
        !dir.path().join("device-record.jsonl").exists(),
        "no adapter process ran"
    );
    let leftovers = leftover_processes(host.pid(), &dir.marker());
    assert!(leftovers.is_empty(), "processes left behind: {leftovers:?}");
    if let Some(root) = evidence_root() {
        let out = root.join("w0_3d");
        save(&out, "stdout.txt", &finished.stdout);
        save(&out, "stderr.txt", &finished.stderr);
        save(&out, "exit-code.txt", &format!("{}\n", finished.code));
        let evidence = json!({"exit_code": finished.code, "stdout": finished.stdout, "stdout_empty": finished.stdout.is_empty(), "stderr": finished.stderr, "events_created": false, "leftover_processes": leftovers});
        save(
            &out,
            "assertions.json",
            &serde_json::to_string_pretty(&evidence).unwrap(),
        );
    }
}


/// OS snapshots independent of the host under test.
#[cfg(windows)]
fn os_process_table(_host_pid: u32) -> Value {
    let script = "Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name,CommandLine | ConvertTo-Json -Compress -Depth 2";
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .expect("external process table query");
    assert!(
        output.status.success(),
        "process table query failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if text.is_empty() {
        return json!([]);
    }
    match serde_json::from_str::<Value>(&text).expect("process table JSON") {
        Value::Array(items) => Value::Array(items),
        other => Value::Array(vec![other]),
    }
}

#[cfg(target_os = "linux")]
struct LinuxProcess {
    pid: u32,
    parent: u32,
    group: u32,
    name: String,
    command_line: String,
}

#[cfg(target_os = "linux")]
fn linux_member(host_pid: u32, pid: u32) -> std::io::Result<Option<LinuxProcess>> {
    let dir = PathBuf::from(format!("/proc/{pid}"));
    let status = std::fs::read_to_string(dir.join("status"))?;
    let field = |key: &str| {
        status.lines().find_map(|s| s.strip_prefix(key)).expect("process status field").trim()
    };
    let group = field("NSpgid:").split_whitespace().next().unwrap().parse::<u32>().unwrap();
    let _ = host_pid; // membership is resolved against the whole table below
    // Node 24 can set the task name to MainThread. Use the executable,
    // retaining an exited but unreaped child in the snapshot as well.
    let name = match std::fs::read_link(dir.join("exe")) {
        Ok(exe) => exe.file_name().unwrap().to_string_lossy().into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => field("Name:").to_owned(),
        Err(error) => return Err(error),
    };
    let args = std::fs::read(dir.join("cmdline"))?;
    Ok(Some(LinuxProcess {
        pid,
        parent: field("PPid:").parse().unwrap(),
        group,
        name,
        command_line: String::from_utf8_lossy(&args).trim_end_matches('\0').replace('\0', " "),
    }))
}

#[cfg(target_os = "linux")]
fn linux_snapshot(host_pid: u32) -> Vec<LinuxProcess> {
    // The device now leads its own process group (adapter/stdio/unix.rs), so
    // members of the host's group alone no longer describe its process tree.
    // Seed with the host and its same-group members (which covers an already
    // reaped leader in the group-membership test), then follow PPid through
    // the whole /proc table. A parallel run with another group and parent is
    // still excluded.
    let mut table: BTreeMap<u32, LinuxProcess> = BTreeMap::new();
    let mut reachable: BTreeSet<u32> = BTreeSet::new();
    reachable.insert(host_pid);
    let entries = std::fs::read_dir("/proc").expect("the procfs table is readable");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        match linux_member(host_pid, pid) {
            Ok(Some(process)) => {
                if process.group == host_pid || process.pid == host_pid {
                    reachable.insert(pid);
                }
                table.insert(pid, process);
            }
            Ok(None) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {} // exited during snapshot
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {} // another user's child
            Err(error) => panic!("reading fixture process {pid}: {error}"),
        }
    }
    loop {
        let mut grew = false;
        for process in table.values() {
            if !reachable.contains(&process.pid) && reachable.contains(&process.parent) {
                reachable.insert(process.pid);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    table
        .into_values()
        .filter(|process| reachable.contains(&process.pid))
        .collect()
}

#[cfg(target_os = "linux")]
fn os_process_table(host_pid: u32) -> Value {
    Value::Array(
        linux_snapshot(host_pid)
            .into_iter()
            .map(|p| json!({
                "ProcessId": p.pid, "ParentProcessId": p.parent, "Name": p.name, "CommandLine": p.command_line,
            }))
            .collect(),
    )
}

#[cfg(target_os = "linux")]
#[test]
fn linux_snapshot_tracks_a_surviving_group_member_without_counting_a_parallel_run() {
    use std::os::unix::process::CommandExt;

    // Keep all three children ours to reap. Waiting closes the stdin pipe,
    // so they exit without a timer, a signal or an orphaned process.
    let spawn = |group| {
        Command::new("node")
            .args(["-e", "process.stdin.resume()", "w0-group-fixture"])
            .stdin(Stdio::piped())
            .process_group(group)
            .spawn()
            .expect("start the Node process group fixture")
    };
    let mut leader = spawn(0);
    let mut member = spawn(i32::try_from(leader.id()).expect("Linux process group id"));
    let mut parallel = spawn(0);
    assert!(leader.wait().unwrap().success());
    let survivors = node_processes(leader.id(), "w0-group-fixture");
    assert!(member.wait().unwrap().success());
    let stopped = linux_group::members(leader.id());
    assert!(parallel.wait().unwrap().success());
    assert_eq!(survivors.len(), 1, "only the member of the original group remains");
    assert_eq!(survivors[0].0, member.id());
    assert!(stopped.is_empty());
}

#[cfg(not(any(windows, target_os = "linux")))]
fn os_process_table(_host_pid: u32) -> Value {
    json!([])
}

fn os_live_processes(table: &Value) -> Vec<Value> {
    table
        .as_array()
        .map(|items| items.iter().filter(|p| p["ProcessId"].as_u64().is_some()).cloned().collect())
        .unwrap_or_default()
}

fn os_process_view(process: &Value) -> Value {
    json!({
        "pid": process["ProcessId"],
        "parent_pid": process["ParentProcessId"],
        "name": process["Name"],
        "command_line": process["CommandLine"],
    })
}

fn os_processes_with_marker(table: &Value, marker: &str) -> Vec<Value> {
    os_live_processes(table)
        .into_iter()
        .filter(|process| {
            process["CommandLine"]
                .as_str()
                .is_some_and(|command| command.contains(marker))
        })
        .map(|process| os_process_view(&process))
        .collect()
}

/// Every process whose ancestor chain reaches root, breadth first.
fn os_descendants(table: &Value, root: u64) -> Vec<Value> {
    let all = os_live_processes(table);
    let mut known: BTreeSet<u64> = BTreeSet::new();
    known.insert(root);
    let mut found: Vec<Value> = Vec::new();
    loop {
        let mut grew = false;
        for process in &all {
            let Some(pid) = process["ProcessId"].as_u64() else { continue };
            if known.contains(&pid) {
                continue;
            }
            if let Some(parent) = process["ParentProcessId"].as_u64()
                && known.contains(&parent)
            {
                known.insert(pid);
                found.push(os_process_view(process));
                grew = true;
            }
        }
        if !grew {
            return found;
        }
    }
}

/// Is one of the recorded process identities still present in a fresh table?
fn os_still_alive(table: &Value, recorded: &[Value]) -> Vec<Value> {
    let all = os_live_processes(table);
    recorded
        .iter()
        .filter_map(|old| {
            let pid = old["pid"].as_u64()?;
            all.iter()
                .find(|p| p["ProcessId"].as_u64() == Some(pid))
                .map(|now| {
                    json!({"recorded": old, "now": os_process_view(now)})
                })
        })
        .collect()
}

/// A TCP connection attempt from outside the host: after exit it must be
/// refused, and the listener address must be bindable again.
fn port_probe(url: &str) -> Value {
    let authority = url.trim_start_matches("http://").trim_end_matches('/');
    let addr: std::net::SocketAddr = authority.parse().expect("loopback panel address");
    let connect = TcpStream::connect_timeout(&addr, Duration::from_millis(700));
    let (connected, connect_error) = match &connect {
        Ok(_) => (true, None),
        Err(error) => (false, Some(format!("{error:?}: {error}"))),
    };
    drop(connect);
    let bind = TcpListener::bind(addr);
    let (bind_ok, bind_error) = match &bind {
        Ok(_listener) => (true, None),
        Err(error) => (false, Some(format!("{error:?}: {error}"))),
    };
    json!({
        "address": addr.to_string(),
        "tcp_connect_succeeded": connected,
        "tcp_connect_error": connect_error,
        "rebind_succeeded": bind_ok,
        "rebind_error": bind_error,
    })
}


/// W0-final W0.3e (audit HRt-Review-2234 W0.3): scan every raw field against
/// the default panel wire and prove raw-only content (configuration path,
/// timeline payload, config before/after values and an environment secret)
/// never appears by default. A real configuration change carries private
/// sentinel text only in the raw before/after images.
#[test]
fn w0_3e_default_panel_hides_every_nonwhitelisted_field_and_raw_values() {
    let dir = TempDir::new("w0-3e");
    let before_sentinel = "W0.3e-private-before-9f4d";
    let after_sentinel = "W0.3e-private-after-7b22";
    let env_secret = concat!("W0.3e-env-", "secret-3c19");
    let before_text = format!("{before_sentinel} prompt text only for the model");
    let after_text = format!("{after_sentinel} changed prompt text only for the model");
    let mut config = fixture_config(&dir, 4000, 1500, 2, "auto");
    config["triggers"][0]["input"]["blocks"][0]["text"] = json!(before_text);
    config["triggers"][0]["ring"] = json!("system");
    config["triggers"][0]["rights"] = json!(["fire", "renew", "commit", "inference", "hid", "view"]);
    config["triggers"][0]["root_grants"] = json!([
        {"holder": "self", "target": "self", "right": "read"},
        {"holder": "self", "target": "self", "right": "renew"},
        {"holder": "self", "target": "self", "right": "write:input"}
    ]);
    let set_cmd = format!(
        "set T1 {{\"input\":{{\"blocks\":[{{\"kind\":\"text\",\"text\":\"{after_text}\"}}]}}}}"
    );
    let set_args = json!({"cmd": set_cmd}).to_string();
    let script = json!({
        "repeat": false,
        "scripts": [
            [
                {"type": "function_args_done", "call_id": "w0-secret-set", "name": "tg", "arguments": set_args},
                {"type": "completed"}
            ],
            [
                {"type": "function_args_done", "call_id": "w0-click", "name": "click", "arguments": "{\"x\":120,\"y\":80}"},
                {"type": "completed"}
            ]
        ]
    });
    dir.write("model-script.json", &serde_json::to_string_pretty(&script).unwrap());
    let path = config_path(&dir, &config);
    let host = Running::start(&path, &["--panel-port", "0"], &[("W0_MODEL_SECRET", env_secret)]);
    let url = host.panel_url();

    // Wait for both rounds (the set, then the click) to end and the stream to
    // become quiet. The change must be present as a raw event with before/after.
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last_latest = 0u64;
    let mut quiet_since = Instant::now();
    let (raw_body, raw_events) = loop {
        let (status, body) = get(&url, "/events?raw=1");
        assert_eq!(status, 200, "panel raw events: {body}");
        let raw: Value = serde_json::from_str(&body).unwrap();
        let latest = raw["latest"].as_u64().unwrap_or(0);
        if latest != last_latest {
            last_latest = latest;
            quiet_since = Instant::now();
        }
        let events = raw["events"].as_array().cloned().unwrap_or_default();
        let changed = events.iter().any(|event| {
            event["kind"] == "trigger.config_changed" && event["data"]["changes"].is_array()
        });
        let finished = events
            .iter()
            .filter(|event| event["kind"] == "round.finished")
            .count();
        if changed && finished >= 2 && quiet_since.elapsed() >= Duration::from_millis(500) {
            break (body, raw);
        }
        assert!(
            Instant::now() < deadline,
            "no config change and two finished rounds in 45s; stderr: {}\nevents: {raw:#}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let (status, default_body) = get(&url, "/events");
    assert_eq!(status, 200);
    let default_events: Value = serde_json::from_str(&default_body).unwrap();
    assert_eq!(default_events["latest"], raw_events["latest"]);
    let (status, summary_raw_body) = get(&url, "/summary?raw=1");
    assert_eq!(status, 200);
    let (status, summary_default_body) = get(&url, "/summary");
    assert_eq!(status, 200);
    let summary_raw: Value = serde_json::from_str(&summary_raw_body).unwrap();
    let summary_default: Value = serde_json::from_str(&summary_default_body).unwrap();
    assert_eq!(summary_default["seq"], summary_raw["seq"]);

    let raw_list = raw_events["events"].as_array().unwrap();
    let default_list = default_events["events"].as_array().unwrap();
    assert_eq!(raw_list.len(), default_list.len());

    // The raw carriers of the private values must really be present: otherwise
    // the scan would be vacuous.
    let config_path_text = path.to_string_lossy().into_owned();
    let dir_path_text = dir.path().to_string_lossy().into_owned();
    assert!(
        raw_list.iter().any(|event| {
            event["kind"] == "host.started"
                && event["data"]["file"].as_str() == Some(config_path_text.as_str())
        }),
        "raw host.started carries the configuration path"
    );
    assert!(raw_body.contains(&dir.marker()), "raw events carry the temp marker");
    assert!(
        raw_body.contains(before_sentinel) && raw_body.contains(after_sentinel),
        "raw config change carries the prompt text before and after"
    );
    assert!(
        summary_raw_body.contains(before_sentinel) || summary_raw_body.contains(after_sentinel),
        "raw summary config diff carries a before/after value"
    );


    // Every field of every default event is the whitelist image of the raw one.
    let mut census: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (raw, public) in raw_list.iter().zip(default_list) {
        let kind = raw["kind"].as_str().unwrap_or("?");
        for wrapper in ["seq", "at_us", "kind", "trigger", "round"] {
            assert_eq!(public[wrapper], raw[wrapper], "{kind}: {wrapper} differs");
        }
        let raw_data = raw["data"].as_object().expect("raw data object");
        let public_data = public["data"].as_object().expect("default data object");
        let mut expected = serde_json::Map::new();
        for (key, value) in raw_data {
            census.entry(key.clone()).or_default().insert(kind.to_owned());
            if !PANEL_FIELDS.contains(&key.as_str()) {
                assert!(
                    public_data.get(key).is_none(),
                    "{kind}: default view exposes raw-only field {key}"
                );
                continue;
            }
            if key == "changes" {
                let paths: Vec<Value> = value
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.get("path").map(|path| json!({"path": path})))
                            .collect()
                    })
                    .unwrap_or_default();
                assert!(
                    value.as_array().is_some_and(|items| {
                        items.iter().any(|item| item.get("before").is_some())
                    }),
                    "{kind}: raw changes carry before/after values"
                );
                expected.insert(key.clone(), Value::Array(paths));
            } else {
                expected.insert(key.clone(), value.clone());
            }
        }
        assert_eq!(
            public_data, &expected,
            "{kind}: default view is exactly the whitelist projection of the raw data"
        );
    }
    let kinds = |kind: &str| {
        raw_list
            .iter()
            .filter(|event| event["kind"] == kind)
            .count()
    };
    assert!(kinds("trigger.config_changed") >= 1, "one real config change");
    assert!(kinds("round.timeline") >= 1, "raw timeline events exist");
    assert!(kinds("host.started") >= 1);
    assert!(
        census.keys().any(|key| !PANEL_FIELDS.contains(&key.as_str())),
        "raw-only fields were seen"
    );
    assert!(
        census.contains_key("file") && census["file"].contains("host.started"),
        "the file field was scanned"
    );

    // Private values in the raw carriers must not appear on the default wire.
    let default_wire = format!("{default_body}\n{summary_default_body}");
    // JSON escapes the Windows backslashes in a path, so scan for the encoded
    // spelling too: a leak would serialize exactly like this.
    let dir_json = serde_json::to_string(&dir_path_text).unwrap();
    let dir_json_inner = dir_json.trim_matches('"').to_owned();
    for (name, needle) in [
        ("configuration temp directory", dir_json_inner.clone()),
        ("configuration path spelling", dir_path_text.clone()),
        ("private prompt before", before_sentinel.to_owned()),
        ("private prompt after", after_sentinel.to_owned()),
        ("environment secret", env_secret.to_owned()),
    ] {
        assert!(
            !default_wire.contains(&needle),
            "default panel wire leaks {name}: {needle}"
        );
    }
    assert!(raw_body.contains(&dir_json_inner), "the raw wire serializes that path too");
    // Default summary config changes keep only their paths.
    let default_changes = summary_default["config_changes"].as_array().cloned().unwrap_or_default();
    let mut change_paths = 0;
    for change in &default_changes {
        for field in change["changes"].as_array().cloned().unwrap_or_default() {
            change_paths += 1;
            assert!(field.get("before").is_none() && field.get("after").is_none());
            assert!(field["path"].is_string());
        }
    }
    assert!(change_paths >= 1, "summary has at least one config change path");
    let raw_changes = summary_raw["config_changes"].as_array().cloned().unwrap_or_default();
    assert!(
        raw_changes.iter().any(|change| change["changes"]
            .as_array()
            .is_some_and(|fields| fields.iter().any(|field| {
                field["before"].as_str().unwrap_or("").contains(before_sentinel)
                    || field["after"].as_str().unwrap_or("").contains(after_sentinel)
                    || field["before"].to_string().contains(before_sentinel)
                    || field["after"].to_string().contains(after_sentinel)
            }))),
        "raw summary config change has a before or after value with the sentinel"
    );

    // Stop through the panel, so the test leaves no process behind.
    let (status, _) = post_estop(&url, Some("X-HRt-Estop: 1"), "w0.3e-scan-done");
    assert_eq!(status, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);
    let leftovers = leftover_processes(host.pid(), &dir.marker());
    assert!(leftovers.is_empty(), "processes left behind: {leftovers:?}");
    assert_port_free(&url);

    if let Some(root) = evidence_root() {
        let out = root.join("w0_3e");
        save(&out, "panel-events-raw.json", &raw_body);
        save(&out, "panel-events-default.json", &default_body);
        save(&out, "panel-summary-raw.json", &summary_raw_body);
        save(&out, "panel-summary-default.json", &summary_default_body);
        save(
            &out,
            "events.jsonl",
            &std::fs::read_to_string(dir.path().join("obs/events.jsonl")).unwrap(),
        );
        let field_census: serde_json::Map<String, Value> = census
            .iter()
            .map(|(field, kinds)| {
                (
                    field.clone(),
                    json!({"whitelisted": PANEL_FIELDS.contains(&field.as_str()), "kinds": kinds}),
                )
            })
            .collect();
        let scan = json!({
            "events": raw_list.len(),
            "raw_fields": census.len(),
            "raw_fields_not_whitelisted": census.keys().filter(|key| !PANEL_FIELDS.contains(&key.as_str())).collect::<Vec<_>>(),
            "census": field_census,
            "whitelist": PANEL_FIELDS.to_vec(),
            "default_exactly_projects_each_event": true,
            "raw_only_fields_never_in_default": true,
            "private_markers": [dir.path().to_string_lossy().to_string(), before_sentinel, after_sentinel, env_secret],
            "default_wire_contains_no_private_marker": true,
            "raw_config_changed_events": kinds("trigger.config_changed"),
            "raw_timeline_events": kinds("round.timeline"),
            "summary_before_after_removed_by_default": true,
            "summary_raw_carries_before_after": true,
            "final_exit_code": finished.code,
            "leftover_processes": leftovers,
        });
        save(&out, "redaction-scan.json", &serde_json::to_string_pretty(&scan).unwrap());
        save(
            &out,
            "assertions.json",
            &serde_json::to_string_pretty(&json!({
                "raw_events": raw_list.len(),
                "default_events": default_list.len(),
                "raw_fields_scanned": census.len(),
                "raw_only_fields": census.keys().filter(|key| !PANEL_FIELDS.contains(&key.as_str())).collect::<Vec<_>>(),
                "exit_code": finished.code,
                "leftover_processes": leftovers,
                "default_leaks": [],
            }))
            .unwrap(),
        );
        println!("W0.3e_REDACTION_SCAN {}", serde_json::to_string(&scan).unwrap());
    }
}


/// W0-final W0.3f (audit HRt-Review-2234 W0.3): after the panel stop the host,
/// every process in its descendant tree (including the real Node recording
/// adapter it spawned) and the listening panel socket are gone. The evidence
/// is an external OS process snapshot and a real TCP attempt,
/// not the host's own accounting.
#[test]
fn w0_3f_exit_refuses_panel_port_and_leaves_no_host_or_adapter_process() {
    let dir = TempDir::new("w0-3f");
    let config = fixture_config(&dir, 4000, 60_000, 2, "auto");
    let path = config_path(&dir, &config);
    let device_record_path = dir.path().join("device-record.jsonl");
    let host = Running::start(
        &path,
        &["--panel-port", "0"],
        &[("W0_DEVICE_RECORD", &text(&device_record_path))],
    );
    let url = host.panel_url();
    let host_pid = u64::from(host.pid());
    let marker = dir.marker();

    // One round has finished; the host is resident and the adapter is live.
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last_latest = 0u64;
    let mut quiet_since = Instant::now();
    let mut last_raw = json!({});
    loop {
        let (status, body) = get(&url, "/events?raw=1");
        assert_eq!(status, 200, "panel raw events: {body}");
        let raw: Value = serde_json::from_str(&body).unwrap();
        let latest = raw["latest"].as_u64().unwrap_or(0);
        if latest != last_latest {
            last_latest = latest;
            quiet_since = Instant::now();
        }
        let ended = raw["events"].as_array().is_some_and(|events| {
            events
                .iter()
                .any(|event| event["kind"] == "round.finished" || event["kind"] == "round.aborted")
        });
        last_raw = raw;
        if ended && quiet_since.elapsed() >= Duration::from_millis(500) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no finished, quiet round in 45s; stderr: {}\nevents: {last_raw:#}",
            host.stderr()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let rounds_before = last_raw["events"]
        .as_array()
        .map(|events| events.iter().filter(|event| event["kind"] == "round.started").count())
        .unwrap_or(0);
    assert!(rounds_before >= 1, "the host ran a round before the stop");
    assert!(host.is_running(), "the host is resident before the stop");

    // Take an external snapshot of the host and recording adapter.
    let before_table = os_process_table(host.pid());
    let before_marker = os_processes_with_marker(&before_table, &marker);
    let before_tree = os_descendants(&before_table, host_pid);
    let host_row = before_marker
        .iter()
        .find(|process| process["pid"].as_u64() == Some(host_pid))
        .expect("the host process is in the external snapshot")
        .clone();
    assert!(
        host_row["command_line"]
            .as_str()
            .is_some_and(|line| line.contains("hr-host")),
        "the host row names hr-host: {host_row}"
    );
    assert!(
        before_tree.iter().all(|process| process["pid"].as_u64() != Some(host_pid)),
        "the host is the root, not its own descendant"
    );
    let adapter_processes: Vec<Value> = before_tree
        .iter()
        .filter(|process| {
            process["name"]
                .as_str()
                .is_some_and(|name| name.to_ascii_lowercase().contains("node"))
                && process["command_line"]
                    .as_str()
                    .is_some_and(|line| line.contains("recording_adapter.mjs"))
        })
        .cloned()
        .collect();
    assert!(
        !adapter_processes.is_empty(),
        "the real Node recording adapter is a descendant of hr-host; tree={before_tree:#?}"
    );
    let adapter = adapter_processes[0].clone();
    assert_eq!(
        adapter["parent_pid"].as_u64(),
        Some(host_pid),
        "the adapter is a direct child of this hr-host: {adapter}"
    );
    let mut observed: Vec<Value> = before_tree.clone();
    observed.push(host_row.clone());
    assert!(observed.len() >= 2, "host and adapter are both observed");

    // Panel stop with the required header; the normal exit path.
    let (status, _) = post_estop(&url, Some("X-HRt-Estop: 1"), "w0.3f-external-exit-check");
    assert_eq!(status, 200);
    let finished = host.wait();
    assert_eq!(finished.code, EXIT_ESTOP, "stderr: {}", finished.stderr);

    // The host has exited. Poll the OS briefly: none of the recorded identities
    // may still exist, and no process may still carry the run marker.
    let deadline = Instant::now() + Duration::from_secs(20);
    let (after_table, after_marker, after_tree, still_alive) = loop {
        let table = os_process_table(host.pid());
        let marked = os_processes_with_marker(&table, &marker);
        let descendants = os_descendants(&table, host_pid);
        let live = os_still_alive(&table, &observed);
        let group_empty = !cfg!(target_os = "linux") || table.as_array().unwrap().is_empty();
        let done = group_empty && marked.is_empty() && descendants.is_empty() && live.is_empty();
        if done || Instant::now() >= deadline {
            break (table, marked, descendants, live);
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(
        after_marker.is_empty(),
        "processes with the run marker after exit: {after_marker:#?}"
    );
    assert!(
        after_tree.is_empty(),
        "descendants of the exited host: {after_tree:#?}"
    );
    assert!(
        still_alive.is_empty(),
        "recorded host/adapter/descendant identities still alive: {still_alive:#?}"
    );
    #[cfg(target_os = "linux")]
    assert!(after_table.as_array().unwrap().is_empty(), "fixture group still live: {after_table}");
    let adapter_after: Vec<Value> = after_table
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|process| process["ProcessId"].as_u64() == adapter["pid"].as_u64())
                .map(|process| os_process_view(process))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        adapter_after.is_empty(),
        "the actual adapter pid is gone: {adapter_after:#?}"
    );

    // External socket check: no listener; a connect must be refused and the
    // address must bind again.
    let probe = port_probe(&url);
    assert_eq!(
        probe["tcp_connect_succeeded"],
        json!(false),
        "the panel accepts a connection after exit: {probe}"
    );
    assert_eq!(probe["rebind_succeeded"], json!(true), "{probe}");
    assert_port_free(&url);

    // The device record shows the stop reached the adapter and nothing followed.
    let device_records = read_jsonl(&device_record_path);
    let estop_index = device_records
        .iter()
        .position(|record| record["dir"] == "in" && record["msg"]["type"] == "estop")
        .expect("the adapter received estop before it went away");
    assert!(
        device_records[estop_index + 1..]
            .iter()
            .all(|record| !(record["dir"] == "in" && record["msg"]["type"] == "act")),
        "no act arrived after the stop"
    );
    let final_events = read_jsonl(&dir.path().join("obs/events.jsonl"));
    assert_eq!(final_events.last().map(|event| event["kind"].clone()), Some(json!("host.stopped")));

    if let Some(root) = evidence_root() {
        let out = root.join("w0_3f");
        save(
            &out,
            "processes-before.json",
            &serde_json::to_string_pretty(&json!({
                "host_pid": host_pid,
                "host": host_row,
                "marker_processes": before_marker,
                "descendants": before_tree,
                "adapter_processes": adapter_processes,
            }))
            .unwrap(),
        );
        save(
            &out,
            "processes-after.json",
            &serde_json::to_string_pretty(&json!({
                "marker_processes": after_marker,
                "descendants_of_host_pid": after_tree,
                "recorded_still_alive": still_alive,
                "adapter_pid_after": adapter_after,
                "recorded_process_count": observed.len(),
            }))
            .unwrap(),
        );
        save(&out, "port-probe.json", &serde_json::to_string_pretty(&probe).unwrap());
        save(
            &out,
            "events.jsonl",
            &std::fs::read_to_string(dir.path().join("obs/events.jsonl")).unwrap(),
        );
        save(
            &out,
            "device-record.jsonl",
            &std::fs::read_to_string(&device_record_path).unwrap(),
        );
        save(&out, "stdout.txt", &finished.stdout);
        save(&out, "stderr.txt", &finished.stderr);
        save(&out, "exit-code.txt", &format!("{}\n", finished.code));
        let verification = json!({
            "run_id": final_events.iter().find(|e| e["kind"] == "host.started").map(|e| e["data"]["run_id"].clone()),
            "host_pid": host_pid,
            "adapter_pid": adapter["pid"],
            "adapter_process": adapter,
            "observed_descendants_before": before_tree.len(),
            "observed_processes_before": observed.len(),
            "marker_processes_before": before_marker.len(),
            "marker_processes_after": after_marker.len(),
            "descendants_after": after_tree.len(),
            "recorded_identities_still_alive_after": still_alive.len(),
            "port": probe,
            "exit_code": finished.code,
            "estop_device_received": true,
            "no_act_after_estop": true,
            "external_observer": if cfg!(target_os = "linux") {
                "pgrep process group + procfs + TcpStream::connect_timeout + TcpListener::bind"
            } else {
                "PowerShell Get-CimInstance Win32_Process + TcpStream::connect_timeout + TcpListener::bind"
            },
        });
        save(
            &out,
            "external-verification.json",
            &serde_json::to_string_pretty(&verification).unwrap(),
        );
        println!("W0.3f_EXTERNAL_EXIT {}", serde_json::to_string(&verification).unwrap());
    }
}
