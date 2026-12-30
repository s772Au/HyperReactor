//! Reproducible local performance pilot harness (measure only; no product optimization).
//!
//! Usage:
//!   cargo run --example bench_gperf -- --config T1 --count 100 --warmup 16 --verify \
//!       --raw gperf-T1.jsonl --summary gperf-T1.summary.json --meta gperf-T1.meta.json
//!   cargo run --example bench_gperf -- --summarize gperf-T1.jsonl gperf-T1-b.jsonl
//!
//! The harness drives the public Host::deliver -> Host::step -> HttpTransport
//! -> recording HttpBackend path, reuses perf::prepared_images for the fixed
//! eight-image input, and never classifies a request by its body length.
//! Classes are assigned from the trigger handle and from a unique text marker
//! placed in that trigger's prompt; the body's class is only a cross-check.
//!
//! T_local_finish = real monotonic time when the synchronous obs::EventObserver
//! sees that round's round.finished / round.aborted event, minus the real
//! monotonic time just before that leg's Host::deliver call. T_ser =
//! Recorder.open's real time (body fully materialized and handed to backend)
//! minus the same start. T_quiescent = first observed time after the terminal
//! event when Host rounds are empty, the device bridge has no outstanding
//! request, the transport has no admitted worker and no busy lane, and the
//! archive has made every write visible, minus the same start. One deadline
//! (--timeout-ms, shared with the terminal wait) bounds all waiting. After a
//! host step, quiescence calls HttpTransport::wait_quiescent(remaining) and
//! ArchiveHost::await_writes(remaining) directly, then rechecks the full
//! predicate; only residual Host/device state uses StopHandle::wait. No fixed
//! sleep or 100 ms polling bound is used. A timeout is recorded as
//! quiescent=false and quiescence_timeout=true, keeps the sample, and makes
//! the process exit 1. Wait durations/types are recorded in quiescence_waits
//! and are never substituted for T_ser/T_local_finish.
//!
//! Observer modes: --observer-mode auto (default) resolves to lean for timing
//! runs and full when --events or --stage-probe is requested. Lean is a
//! reduced synchronous EventObserver, NOT observer-off: the callback still
//! runs for every event and does a kind match; irrelevant events do no clock
//! read, allocation, lock or atomic, but round start/commit, first-token,
//! first-action, round.timeline and terminal events still read the Probe
//! clock and lock a small state map. That work is inside T_local_finish. Lean
//! has no per-event event counter, so meta observed_events is null (full
//! reports the EventLog count). Full records every event for diagnostics;
//! never mix or pool modes. Sample v4 adds per-row backend_mode and requires
//! explicit observer_mode, cache/transport delta scopes, leg facts, pair owner
//! and run completeness fields; v1/v2/v3 raw still load, but only known
//! schemas v1-v4 are accepted (anything else is schema_unknown). Sample v2/v3
//! additions (prep/cycle timing, T5 pair timing, first-token/action/ttfa,
//! cache_expectation, verify_required and delta scopes) remain. Pair metrics
//! are stored only on the primary/heavy row (v4 owner primary|light|none);
//! cache_*_delta is per leg (light rows zero), requests/completed/failed/
//! cancelled_delta stay whole-iteration totals. --backend-mode done is the
//! default completion-only local SSE; text, action and fail are scripted local
//! diagnostic paths for first_token, first_action/ttfa and a real aborted
//! round (never Provider measurements); a run/pool may not mix backend modes.
//! A row fails on an unknown schema, a non-completed outcome (aborted,
//! deliver_refused, timeout, unfinished, or a round.finished whose kernel
//! outcome was not Continued), missing required metric, fail-closed
//! verify/cache signals, or a missing raw file member; raw rows remain in the
//! denominator. T_local_finish is the primary local completion proxy, not
//! first action or Provider TTFA.
//!
//! This is a pilot/diagnostic tool, not proof of G-Perf-1/2 acceptance. It does
//! not use a GPU, cloud, network or real model, and it does not claim P99<1ms.
#![recursion_limit = "256"]
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::config::Protocol,
    host::{
        Clock, Host, HostDeps, StopHandle,
        assembly::PreparedImage,
        config::HostConfig,
        testing::perf::{self, Probe, TimedDevice},
    },
    obs::{EventBus, EventKind, ObsEvent, TriggerRef, bus::EventObserver},
    transport::{
        HttpBackend, HttpFailure, HttpRequest, HttpTransport, ModelCapabilities, ModelRoute,
        ModelRouter, ModelTransport, ProviderConfig,
    },
    triggers::Event,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    fs::File,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DONE_SSE: &[u8] = b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n";
const TEXT_SSE: &[u8] = include_bytes!("../tests/fixtures/sse/text.sse");
const FAIL_SSE: &[u8] = include_bytes!("../tests/fixtures/sse/failed.sse");
const ACTION_SSE: &[u8] = br#"event: response.output_item.added
data: {"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"move_1","name":"move","arguments":""}}

event: response.function_call_arguments.delta
data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"{\"x\":10,\"y\":20}"}

event: response.function_call_arguments.done
data: {"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":0,"name":"move","arguments":"{\"x\":10,\"y\":20}"}

event: response.output_item.done
data: {"type":"response.output_item.done","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"move_1","name":"move","arguments":"{\"x\":10,\"y\":20}"}}

event: response.completed
data: {"type":"response.completed","response":{"status":"completed","output":[{"id":"fc_1","type":"function_call","call_id":"move_1","name":"move","arguments":"{\"x\":10,\"y\":20}"}],"usage":{"input_tokens":90,"output_tokens":8}}}

"#;
const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const SAMPLE_SCHEMA_V1: &str = "gperf-sample-v1";
const SAMPLE_SCHEMA_V2: &str = "gperf-sample-v2";
const SAMPLE_SCHEMA_V3: &str = "gperf-sample-v3";
const SAMPLE_SCHEMA: &str = "gperf-sample-v4";
const SUMMARY_SCHEMA: &str = "gperf-summary-v4";
const OFFLINE_SUMMARY_SCHEMA: &str = "gperf-offline-summary-v4";
const META_SCHEMA: &str = "gperf-run-meta-v4";
const MAX_PAIR_ARRIVAL_OFFSET_US: u64 = 1_000_000;

fn known_schema(schema: &str) -> bool {
    [
        SAMPLE_SCHEMA_V1,
        SAMPLE_SCHEMA_V2,
        SAMPLE_SCHEMA_V3,
        SAMPLE_SCHEMA,
    ]
    .contains(&schema)
}

/// v3 and v4 rows carry the fail-closed verify signal and run-completeness
/// fields. v1/v2 are the historical schemas without them.
fn completeness_schema(schema: &str) -> bool {
    schema == SAMPLE_SCHEMA_V3 || schema == SAMPLE_SCHEMA
}

struct Timer(Arc<Probe>);
impl Clock for Timer {
    fn now_us(&self) -> u64 {
        self.0.now_us()
    }
}

#[cfg(test)]
mod quiescence_wait_tests {
    use super::QuiescenceWaits;

    #[test]
    fn records_wait_kinds_totals_and_order() {
        let mut waits = QuiescenceWaits::default();
        waits.record_transport(12, true);
        waits.record_archive(3, false);
        waits.record_host_stop(5);
        assert_eq!(waits.total_us, 20);
        assert_eq!(waits.transport_idle_us, 12);
        assert_eq!(waits.archive_visible_us, 3);
        assert_eq!(waits.host_stop_us, 5);
        assert_eq!(
            (
                waits.transport_calls,
                waits.archive_calls,
                waits.host_stop_calls
            ),
            (1, 1, 1)
        );
        assert_eq!(waits.transport_last_returned, Some(true));
        assert_eq!(waits.archive_last_returned, Some(false));
        assert_eq!(
            waits.sequence,
            vec!["transport_idle", "archive_visible", "host_stop"]
        );
    }

    #[test]
    fn default_ledger_is_empty_for_old_raw_json() {
        let waits: QuiescenceWaits = serde_json::from_str("{}").unwrap();
        assert_eq!(waits.total_us, 0);
        assert_eq!(waits.transport_calls, 0);
        assert!(waits.sequence.is_empty());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigId {
    T0,
    T1,
    T2,
    T3,
    T5Hit,
    T5Miss,
}

impl ConfigId {
    fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_uppercase().replace(['-', '_'], "").as_str() {
            "T0" => Some(Self::T0),
            "T1" => Some(Self::T1),
            "T2" => Some(Self::T2),
            "T3" => Some(Self::T3),
            "T5" | "T5HIT" => Some(Self::T5Hit),
            "T5MISS" => Some(Self::T5Miss),
            _ => None,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::T0 => "T0",
            Self::T1 => "T1",
            Self::T2 => "T2",
            Self::T3 => "T3",
            Self::T5Hit => "T5-hit",
            Self::T5Miss => "T5-miss",
        }
    }
    fn images(self) -> usize {
        match self {
            Self::T0 => 0,
            _ => 8,
        }
    }
    fn paired(self) -> bool {
        matches!(self, Self::T5Hit | Self::T5Miss)
    }
    fn force_miss(self) -> bool {
        matches!(self, Self::T2 | Self::T5Miss)
    }
    fn default_warmup(self) -> usize {
        match self {
            Self::T1 | Self::T5Hit => 16,
            _ => 0,
        }
    }
    fn primary_class(self) -> &'static str {
        if self.images() == 0 { "light" } else { "heavy" }
    }
    fn cache_eligible(self) -> bool {
        self.images() > 0
    }
    fn expects_hit(self) -> bool {
        matches!(self, Self::T1 | Self::T5Hit)
    }
    fn expects_miss(self) -> bool {
        matches!(self, Self::T2 | Self::T5Miss)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObserverMode {
    Auto,
    Full,
    Lean,
}

impl ObserverMode {
    fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "full" => Some(Self::Full),
            "lean" => Some(Self::Lean),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Full => "full",
            Self::Lean => "lean",
        }
    }

    fn resolved(self, diagnostic_output: bool) -> Self {
        match self {
            Self::Auto if diagnostic_output => Self::Full,
            Self::Auto => Self::Lean,
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackendMode {
    Done,
    Text,
    Action,
    Fail,
}

impl BackendMode {
    fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "done" => Some(Self::Done),
            "text" => Some(Self::Text),
            "action" => Some(Self::Action),
            "fail" => Some(Self::Fail),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Text => "text",
            Self::Action => "action",
            Self::Fail => "fail",
        }
    }

    /// Local scripted SSE bytes. None of these call a Provider. Done is the
    /// original completion-only backend; text emits tokens; action emits a
    /// non-element-bound move pointer tool call then completion (click is
    /// element-bound and this fixture has no scene element); fail emits
    /// response.failed for a real kernel-aborted path.
    fn sse(self) -> &'static [u8] {
        match self {
            Self::Done => DONE_SSE,
            Self::Text => TEXT_SSE,
            Self::Action => ACTION_SSE,
            Self::Fail => FAIL_SSE,
        }
    }
}

#[derive(Debug)]
struct Options {
    config: ConfigId,
    count: usize,
    warmup: Option<usize>,
    router: bool,
    verify: bool,
    raw: PathBuf,
    summary: Option<PathBuf>,
    meta: Option<PathBuf>,
    events: Option<PathBuf>,
    run_id: Option<String>,
    timeout_ms: u64,
    bus_capacity: Option<usize>,
    freeze_host_clock: bool,
    observer_mode: ObserverMode,
    stage_probe: Option<PathBuf>,
    pair_arrival_offset_us: Option<u64>,
    backend_mode: BackendMode,
}

impl Options {
    fn resolved_observer_mode(&self) -> ObserverMode {
        self.observer_mode
            .resolved(self.events.is_some() || self.stage_probe.is_some())
    }
}

fn usage() -> &'static str {
    "bench_gperf --config T0|T1|T2|T3|T5-hit|T5-miss --raw PATH [--count N] [--warmup N]\n\
     \x20 [--router] [--verify] [--summary PATH] [--meta PATH] [--events PATH]\n\
     \x20 [--observer-mode auto|full|lean] [--lean-observer] [--stage-probe PATH]\n\
     \x20 [--pair-arrival-offset-us N] [--run-id ID] [--timeout-ms N] [--bus-capacity N]\n\
     \x20 [--backend-mode done|text|action|fail]\n\
     bench_gperf --summarize RAW.jsonl [RAW2.jsonl ...] [--out PATH]\n\
     Configs: T0 light control; T1 hot 8-image cache hit; T2 forced 8-image miss;\n\
     T3 cold process (no warmup, first sample miss); T5-hit/T5-miss paired\n\
     immediate light ping after heavy deliver. --verify parses bodies in a\n\
     separate process; timing runs must not pass --verify. --observer-mode auto\n\
     resolves to lean for timing runs and full when --events/--stage-probe is\n\
     requested; --events and --stage-probe require full. --lean-observer is an\n\
     alias for --observer-mode lean. --pair-arrival-offset-us N waits until\n\
     heavy.started + N before delivering light in T5 arms (planned minimum\n\
     offset, not a promise of simultaneous execution). --backend-mode is a\n\
     local scripted SSE choice (default done); text/action/fail are diagnostic\n\
     arms for token/action/aborted paths, never Provider measurements."
}

#[derive(PartialEq, Eq)]
enum FileKey {
    Path(PathBuf),
    #[cfg(unix)]
    Inode(u64, u64),
}

// Compare destinations before warmup or opening any output. An existing
// Unix file can have multiple hard links. For a new file, resolve the
// parent (including symlinks and "..") and keep the proposed name.
fn file_key(path: &Path) -> std::io::Result<FileKey> {
    use std::io::{Error, ErrorKind};
    let mut path = std::path::absolute(path)?;
    loop {
        match path.metadata() {
            Ok(meta) if meta.is_dir() => return Err(Error::from(ErrorKind::IsADirectory)),
            #[cfg(unix)]
            Ok(meta) => {
                use std::os::unix::fs::MetadataExt;
                return Ok(FileKey::Inode(meta.dev(), meta.ino()));
            }
            #[cfg(not(unix))]
            Ok(_) => return path.canonicalize().map(FileKey::Path),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
                // The last component can itself link to a new file.
                if let Ok(target) = path.read_link() {
                    path = parent.join(target);
                    continue;
                }
                let name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
                return Ok(FileKey::Path(parent.canonicalize()?.join(name)));
            }
            Err(error) => return Err(error),
        }
    }
}

fn check_destinations(outputs: &[(&str, Option<&Path>)], inputs: &[PathBuf]) -> Result<(), String> {
    let key = |path: &Path| file_key(path).map_err(|e| format!("cannot resolve {}: {e}", path.display()));
    let mut seen = Vec::new();
    for &(flag, path) in outputs {
        let Some(path) = path else { continue };
        let destination = key(path)?;
        if let Some((other, _)) = seen.iter().find(|(_, previous)| *previous == destination) {
            return Err(format!("{flag} and {other} must name different files"));
        }
        for input in inputs {
            if key(input)? == destination {
                return Err(format!("{flag} would overwrite raw input {}", input.display()));
            }
        }
        seen.push((flag, destination));
    }
    Ok(())
}

fn parse_run(args: &[impl AsRef<OsStr>]) -> Result<Options, String> {
    let mut config = None;
    let mut count = 100usize;
    let mut warmup = None;
    let mut router = false;
    let mut verify = false;
    let mut raw = None;
    let mut summary = None;
    let mut meta = None;
    let mut events = None;
    let mut run_id = None;
    let mut timeout_ms = DEFAULT_TIMEOUT_MS;
    let mut bus_capacity = None;
    let mut freeze_host_clock = false;
    let mut observer_mode = ObserverMode::Auto;
    let mut stage_probe = None;
    let mut pair_arrival_offset_us = None;
    let mut backend_mode = BackendMode::Done;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_ref().to_str().ok_or("option name must be UTF-8")?;
        let take_os = |i: &mut usize, name: &str| {
            *i += 1;
            args.get(*i)
                .map(AsRef::as_ref)
                .ok_or_else(|| format!("missing value for {name}"))
        };
        let take = |i: &mut usize, name: &str| {
            take_os(i, name)?
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{name} must be UTF-8"))
        };
        match arg {
            "--config" => config = Some(take(&mut i, arg)?),
            "--count" => {
                count = take(&mut i, arg)?
                    .parse()
                    .map_err(|_| "--count must be a positive integer".to_owned())?;
                if count == 0 {
                    return Err("--count must be positive".into());
                }
            }
            "--warmup" => {
                warmup = Some(
                    take(&mut i, arg)?
                        .parse()
                        .map_err(|_| "--warmup must be a non-negative integer".to_owned())?,
                );
            }
            "--router" => router = true,
            "--verify" => verify = true,
            "--freeze-host-clock" => freeze_host_clock = true,
            "--raw" => raw = Some(PathBuf::from(take_os(&mut i, arg)?)),
            "--summary" => summary = Some(PathBuf::from(take_os(&mut i, arg)?)),
            "--meta" => meta = Some(PathBuf::from(take_os(&mut i, arg)?)),
            "--events" => events = Some(PathBuf::from(take_os(&mut i, arg)?)),
            "--observer-mode" => {
                let value = take(&mut i, arg)?;
                let mode = ObserverMode::parse(&value).ok_or_else(|| {
                    format!("unknown --observer-mode {value} (expected auto, full or lean)")
                })?;
                if observer_mode != ObserverMode::Auto && observer_mode != mode {
                    return Err("conflicting --observer-mode/--lean-observer options".into());
                }
                observer_mode = mode;
            }
            "--lean-observer" => {
                if observer_mode == ObserverMode::Full {
                    return Err("--lean-observer conflicts with --observer-mode full".into());
                }
                observer_mode = ObserverMode::Lean;
            }
            "--stage-probe" => stage_probe = Some(PathBuf::from(take_os(&mut i, arg)?)),
            "--pair-arrival-offset-us" => {
                pair_arrival_offset_us = Some(take(&mut i, arg)?.parse().map_err(|_| {
                    "--pair-arrival-offset-us must be a non-negative integer".to_owned()
                })?);
            }
            "--backend-mode" => {
                let value = take(&mut i, arg)?;
                backend_mode = BackendMode::parse(&value).ok_or_else(|| {
                    format!("unknown --backend-mode {value} (expected done, text, action or fail)")
                })?;
            }
            "--run-id" => run_id = Some(take(&mut i, arg)?),
            "--timeout-ms" => {
                timeout_ms = take(&mut i, arg)?
                    .parse()
                    .map_err(|_| "--timeout-ms must be a positive integer".to_owned())?;
            }
            "--bus-capacity" => {
                bus_capacity = Some(
                    take(&mut i, arg)?
                        .parse()
                        .map_err(|_| "--bus-capacity must be a positive integer".to_owned())?,
                );
            }
            "-h" | "--help" => return Err("__HELP__".into()),
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    let config = config.ok_or_else(|| "--config is required".to_owned())?;
    let config = ConfigId::parse(&config).ok_or_else(|| format!("unknown --config {config}"))?;
    let raw = raw.ok_or_else(|| "--raw is required".to_owned())?;
    if timeout_ms == 0 {
        return Err("--timeout-ms must be positive".into());
    }
    let diagnostic_output = events.is_some() || stage_probe.is_some();
    let resolved_mode = observer_mode.resolved(diagnostic_output);
    if resolved_mode == ObserverMode::Lean && events.is_some() {
        return Err("--events requires --observer-mode full".into());
    }
    if resolved_mode == ObserverMode::Lean && stage_probe.is_some() {
        return Err("--stage-probe requires --observer-mode full".into());
    }
    if pair_arrival_offset_us.is_some() && !config.paired() {
        return Err("--pair-arrival-offset-us requires a paired config (T5-hit or T5-miss)".into());
    }
    if let Some(offset) = pair_arrival_offset_us {
        if offset > MAX_PAIR_ARRIVAL_OFFSET_US || offset > timeout_ms.saturating_mul(1000) {
            return Err(format!(
                "--pair-arrival-offset-us must be <= {MAX_PAIR_ARRIVAL_OFFSET_US} and <= --timeout-ms"
            ));
        }
    }
    check_destinations(
        &[
            ("--raw", Some(&raw)),
            ("--summary", summary.as_deref()),
            ("--meta", meta.as_deref()),
            ("--events", events.as_deref()),
            ("--stage-probe", stage_probe.as_deref()),
        ],
        &[],
    )?;
    Ok(Options {
        config,
        count,
        warmup,
        router,
        verify,
        raw,
        summary,
        meta,
        events,
        run_id,
        timeout_ms,
        bus_capacity,
        freeze_host_clock,
        observer_mode,
        stage_probe,
        pair_arrival_offset_us,
        backend_mode,
    })
}

#[derive(Clone, Debug)]
struct OpenRecord {
    class: String,
    at_us: u64,
    body_bytes: u64,
    images: Option<usize>,
    verify_ok: Option<bool>,
    verify_error: Option<String>,
}

struct RecorderSpec {
    probe: Arc<Probe>,
    primary_marker: String,
    primary_class: &'static str,
    light_marker: Option<String>,
    expected_urls: Arc<Vec<String>>,
    expected_min_body: usize,
    verify: bool,
    opens: Mutex<Vec<OpenRecord>>,
    fallback_scans: AtomicU64,
    dump_dir: Option<PathBuf>,
    response: &'static [u8],
}

impl RecorderSpec {
    fn classify(&self, body: &str) -> String {
        let end = prefix_end(body, 512);
        let head = &body[..end];
        if head.contains(&self.primary_marker) {
            return self.primary_class.to_owned();
        }
        if let Some(marker) = &self.light_marker
            && head.contains(marker)
        {
            return "light".to_owned();
        }
        // The marker is normally in the first 512 bytes (the prompt leads the
        // last user content). If a build moves it, scan the whole body and
        // count that slower classification so the report does not hide it.
        self.fallback_scans.fetch_add(1, Ordering::Relaxed);
        if body.contains(&self.primary_marker) {
            return self.primary_class.to_owned();
        }
        if let Some(marker) = &self.light_marker
            && body.contains(marker)
        {
            return "light".to_owned();
        }
        "unknown".to_owned()
    }

    fn verify_body(&self, body: &str, class: &str) -> (Option<usize>, bool, Option<String>) {
        let parsed: Value = match serde_json::from_str(body) {
            Ok(value) => value,
            Err(error) => return (None, false, Some(format!("body is not JSON: {error}"))),
        };
        let content = parsed
            .get("input")
            .and_then(Value::as_array)
            .and_then(|items| items.last())
            .and_then(|item| item.get("content"))
            .and_then(Value::as_array);
        let Some(content) = content else {
            return (
                None,
                false,
                Some("last input item has no content array".into()),
            );
        };
        let urls: Vec<&str> = content
            .iter()
            .filter_map(|part| part.get("image_url").and_then(Value::as_str))
            .collect();
        let count = urls.len();
        let (expected, expected_min_body): (Vec<&str>, usize) = if class == "light" {
            (Vec::new(), 0)
        } else {
            (
                self.expected_urls.iter().map(String::as_str).collect(),
                self.expected_min_body,
            )
        };
        if urls != expected {
            return (
                Some(count),
                false,
                Some(format!(
                    "image URL order/identity mismatch: got {count} URLs, expected {}",
                    expected.len()
                )),
            );
        }
        if body.len() < expected_min_body {
            return (
                Some(count),
                false,
                Some(format!(
                    "body {} bytes is below the expected URL floor {}",
                    body.len(),
                    expected_min_body
                )),
            );
        }
        (Some(count), true, None)
    }
}

fn prefix_end(text: &str, max: usize) -> usize {
    let mut end = max.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

struct Recorder {
    spec: Arc<RecorderSpec>,
}

impl HttpBackend for Recorder {
    fn open(&self, req: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        let at_us = self.spec.probe.now_us();
        let body = req.body.as_str();
        let class = self.spec.classify(body);
        if let Some(dir) = &self.spec.dump_dir {
            let _ = std::fs::write(dir.join(format!("body-{at_us}.json")), body);
        }
        let (images, verify_ok, verify_error) = if self.spec.verify {
            let (images, ok, error) = self.spec.verify_body(body, &class);
            (images, Some(ok), error)
        } else {
            (None, None, None)
        };
        self.spec
            .opens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(OpenRecord {
                class,
                at_us,
                body_bytes: body.len() as u64,
                images,
                verify_ok,
                verify_error,
            });
        Ok(Box::new(std::io::Cursor::new(self.spec.response)))
    }
    fn interrupt(&self) {}
}

#[derive(Clone, Debug)]
struct Terminal {
    round: u64,
    kind: String,
    real_us: u64,
    kernel_outcome: Option<String>,
    reason: Option<String>,
    committed_us: Option<u64>,
}

/// A round.finished event is only "completed" when the kernel says the turn
/// actually continued. Stale / Stopped / ScheduleGrace / missing / unknown
/// outcomes get their own non-completed outcome names; round.aborted stays
/// aborted. Missing stamps are never inferred.
fn classify_terminal(terminal: &Terminal) -> (String, Option<String>, Option<String>) {
    if terminal.kind != "round.finished" {
        return ("aborted".to_owned(), terminal.reason.clone(), None);
    }
    match terminal.kernel_outcome.as_deref() {
        Some("Continued") => ("completed".to_owned(), None, Some("Continued".to_owned())),
        Some("Stale") => (
            "kernel_stale".to_owned(),
            Some("round.finished carried kernel outcome Stale, not Continued".to_owned()),
            Some("Stale".to_owned()),
        ),
        Some("Stopped") => (
            "kernel_stopped".to_owned(),
            Some("round.finished carried kernel outcome Stopped, not Continued".to_owned()),
            Some("Stopped".to_owned()),
        ),
        Some("ScheduleGrace") => (
            "kernel_schedule_grace".to_owned(),
            Some("round.finished carried kernel outcome ScheduleGrace, not Continued".to_owned()),
            Some("ScheduleGrace".to_owned()),
        ),
        Some(other) => (
            "kernel_not_continued".to_owned(),
            Some(format!(
                "round.finished carried kernel outcome {other}, not Continued"
            )),
            Some(other.to_owned()),
        ),
        None => (
            "kernel_outcome_missing".to_owned(),
            Some("round.finished carried no kernel outcome".to_owned()),
            None,
        ),
    }
}

#[derive(Clone, Debug, Serialize)]
struct EventLog {
    seq: u64,
    at_us: u64,
    real_us: u64,
    kind: String,
    trigger: Option<String>,
    round: Option<u64>,
    outcome: Option<String>,
    reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
struct RoundStages {
    first_token_real_us: Option<u64>,
    first_action_real_us: Option<u64>,
    sent_kernel_us: Option<u64>,
    first_action_kernel_us: Option<u64>,
    opportunity_kernel_us: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StageMetrics {
    first_token_us: Option<u64>,
    first_action_us: Option<u64>,
    ttfa_us: Option<u64>,
    opportunity_ttfa_us: Option<u64>,
}

/// Turn recorded observer/kernel anchors into row fields. Observer real times
/// are relative to this leg's start. Kernel host-clock anchors are only used
/// when the host clock is real (not frozen) and both anchors plus an action
/// exist; an action that was never observed stays None.
fn observer_stage_metrics(
    started_us: u64,
    stages: RoundStages,
    frozen_host_clock: bool,
) -> StageMetrics {
    let first_token_us = stages
        .first_token_real_us
        .map(|at| at.saturating_sub(started_us));
    let first_action_us = stages
        .first_action_real_us
        .map(|at| at.saturating_sub(started_us));
    let (ttfa_us, opportunity_ttfa_us) = if frozen_host_clock {
        (None, None)
    } else {
        (
            stages
                .first_action_kernel_us
                .zip(stages.sent_kernel_us)
                .and_then(|(action, sent)| action.checked_sub(sent)),
            stages
                .first_action_kernel_us
                .zip(stages.opportunity_kernel_us)
                .and_then(|(action, opportunity)| action.checked_sub(opportunity)),
        )
    };
    StageMetrics {
        first_token_us,
        first_action_us,
        ttfa_us,
        opportunity_ttfa_us,
    }
}

#[derive(Default)]
struct ObserverInner {
    events: Vec<EventLog>,
    round_started: HashMap<u64, u64>,
    committed: HashMap<u64, u64>,
    terminal: HashMap<Handle, Terminal>,
    terminal_counts: HashMap<Handle, u64>,
    round_stages: HashMap<u64, RoundStages>,
}

impl ObserverInner {
    /// Record only the timestamps that can answer first_token/first_action/ttfa.
    /// `round.first_action` and `round.first_token` carry the observer arrival
    /// instant; `round.timeline` carries kernel host-clock anchors (sent,
    /// opportunity, first_action). A missing stamp stays None; it is never
    /// inferred from a neighbour.
    fn note_stage(&mut self, event: &ObsEvent, real_us: u64) {
        match &event.kind {
            EventKind::RoundFirstToken => {
                if let Some(round) = event.round {
                    self.round_stages
                        .entry(round)
                        .or_default()
                        .first_token_real_us
                        .get_or_insert(real_us);
                }
            }
            EventKind::RoundFirstAction => {
                if let Some(round) = event.round {
                    self.round_stages
                        .entry(round)
                        .or_default()
                        .first_action_real_us
                        .get_or_insert(real_us);
                }
            }
            EventKind::Other(name) if name == "round.timeline" => {
                if let Some(round) = event.round {
                    let stages = self.round_stages.entry(round).or_default();
                    if stages.sent_kernel_us.is_none() {
                        stages.sent_kernel_us = event.data.get("sent_us").and_then(Value::as_u64);
                    }
                    if stages.first_action_kernel_us.is_none() {
                        stages.first_action_kernel_us =
                            event.data.get("first_action_us").and_then(Value::as_u64);
                    }
                    if stages.opportunity_kernel_us.is_none() {
                        stages.opportunity_kernel_us =
                            event.data.get("opportunity_us").and_then(Value::as_u64);
                    }
                }
            }
            _ => {}
        }
    }
}

struct Observer {
    probe: Arc<Probe>,
    stop: StopHandle,
    mode: ObserverMode,
    inner: Mutex<ObserverInner>,
}

impl Observer {
    fn new(probe: Arc<Probe>, stop: StopHandle, mode: ObserverMode) -> Self {
        debug_assert!(mode != ObserverMode::Auto, "observer mode must be resolved");
        Self {
            probe,
            stop,
            mode,
            inner: Mutex::new(ObserverInner::default()),
        }
    }

    fn on_event(&self, event: &ObsEvent) {
        match self.mode {
            ObserverMode::Full => {
                let real_us = self.probe.now_us();
                self.on_event_full(event, real_us);
            }
            _ => self.on_event_lean(event),
        }
    }

    /// Diagnostic observer: keeps an EventLog row for every event and the full
    /// per-round bookkeeping. This is the only mode that can write --events or
    /// --stage-probe. Its per-event allocations and clock reads are inside the
    /// timed interval, so full-mode numbers must not be mixed with lean ones.
    fn on_event_full(&self, event: &ObsEvent, real_us: u64) {
        let kind = event.kind.as_str().to_owned();
        let is_terminal = matches!(
            &event.kind,
            EventKind::RoundFinished | EventKind::RoundAborted
        );
        let outcome = event
            .data
            .get("outcome")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let reason = event
            .data
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.events.push(EventLog {
                seq: event.seq,
                at_us: event.at_us,
                real_us,
                kind: kind.clone(),
                trigger: event
                    .trigger
                    .map(|handle| TriggerRef::from_handle(handle).label()),
                round: event.round,
                outcome: outcome.clone(),
                reason: reason.clone(),
            });
            match &event.kind {
                EventKind::RoundStarted => {
                    if let Some(round) = event.round {
                        inner.round_started.insert(round, real_us);
                    }
                }
                EventKind::RoundCommitted => {
                    if let Some(round) = event.round {
                        inner.committed.insert(round, real_us);
                    }
                }
                EventKind::RoundFinished | EventKind::RoundAborted => {
                    if let Some(handle) = event.trigger {
                        let round = event.round.unwrap_or(0);
                        let committed_us = inner.committed.get(&round).copied();
                        let terminal_reason = if matches!(&event.kind, EventKind::RoundAborted) {
                            reason
                                .clone()
                                .or_else(|| Some("round.aborted without reason".into()))
                        } else {
                            None
                        };
                        inner.terminal.insert(
                            handle,
                            Terminal {
                                round,
                                kind: kind.clone(),
                                real_us,
                                kernel_outcome: outcome.clone(),
                                reason: terminal_reason,
                                committed_us,
                            },
                        );
                        *inner.terminal_counts.entry(handle).or_insert(0) += 1;
                    }
                }
                _ => {}
            }
            inner.note_stage(event, real_us);
        }
        if is_terminal {
            // Wake the host driver: its StopHandle wait returns and the next
            // pump step runs immediately rather than sleeping a fixed 1 ms.
            self.stop.wake();
        } else if matches!(
            &event.kind,
            EventKind::EffectApplied | EventKind::EffectUncertain | EventKind::EffectRejected
        ) {
            // A scripted action round needs further host steps to commit and
            // finish after the bridge settles its effect; wake it immediately.
            self.stop.wake();
        }
    }

    /// Reduced timing observer, NOT observer-off. It has no per-event atomic
    /// counter, no EventLog Vec and no allocation/clock read/mutex for events
    /// that do not feed raw fields: those only execute a kind match inside the
    /// synchronous EventBus callback. Relevant events (round start/commit,
    /// first token, first action, round.timeline and terminal) still read the
    /// Probe clock and lock a small state map. That work stays inside the
    /// timed interval and is part of T_local_finish; never call this arm
    /// observer-free or treat it as product-only latency.
    fn on_event_lean(&self, event: &ObsEvent) {
        let is_terminal = matches!(
            &event.kind,
            EventKind::RoundFinished | EventKind::RoundAborted
        );
        let is_timeline = matches!(&event.kind, EventKind::Other(name) if name == "round.timeline");
        if matches!(
            &event.kind,
            EventKind::EffectApplied | EventKind::EffectUncertain | EventKind::EffectRejected
        ) {
            // Progress wake only: no clock read, no lock, no retained row.
            self.stop.wake();
            return;
        }
        if !(is_terminal
            || is_timeline
            || matches!(
                &event.kind,
                EventKind::RoundStarted
                    | EventKind::RoundCommitted
                    | EventKind::RoundFirstToken
                    | EventKind::RoundFirstAction
            ))
        {
            return;
        }
        let real_us = self.probe.now_us();
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &event.kind {
                EventKind::RoundStarted => {
                    if let Some(round) = event.round {
                        inner.round_started.insert(round, real_us);
                    }
                }
                EventKind::RoundCommitted => {
                    if let Some(round) = event.round {
                        inner.committed.insert(round, real_us);
                    }
                }
                EventKind::RoundFinished | EventKind::RoundAborted => {
                    if let Some(handle) = event.trigger {
                        let round = event.round.unwrap_or(0);
                        let committed_us = inner.committed.get(&round).copied();
                        let outcome = event
                            .data
                            .get("outcome")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let reason = event
                            .data
                            .get("reason")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let terminal_reason = if matches!(&event.kind, EventKind::RoundAborted) {
                            reason.or_else(|| Some("round.aborted without reason".into()))
                        } else {
                            None
                        };
                        inner.terminal.insert(
                            handle,
                            Terminal {
                                round,
                                kind: event.kind.as_str().to_owned(),
                                real_us,
                                kernel_outcome: outcome,
                                reason: terminal_reason,
                                committed_us,
                            },
                        );
                        *inner.terminal_counts.entry(handle).or_insert(0) += 1;
                    }
                }
                _ => inner.note_stage(event, real_us),
            }
        }
        if is_terminal {
            self.stop.wake();
        }
    }

    fn terminal_count(&self, handle: Handle) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .terminal_counts
            .get(&handle)
            .copied()
            .unwrap_or(0)
    }

    fn last_terminal(&self, handle: Handle) -> Option<Terminal> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .terminal
            .get(&handle)
            .cloned()
    }

    fn round_started_us(&self, round: u64) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .round_started
            .get(&round)
            .copied()
    }

    fn round_stages(&self, round: u64) -> Option<RoundStages> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .round_stages
            .get(&round)
            .copied()
    }

    fn event_log_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .events
            .len()
    }

    fn events_since(&self, cursor: usize) -> Vec<EventLog> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner
            .events
            .get(cursor..)
            .map(|events| events.to_vec())
            .unwrap_or_default()
    }

    fn all_events(&self) -> Vec<EventLog> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .events
            .clone()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct QuiescenceWaits {
    total_us: u64,
    transport_idle_us: u64,
    archive_visible_us: u64,
    host_stop_us: u64,
    transport_calls: u32,
    archive_calls: u32,
    host_stop_calls: u32,
    transport_last_returned: Option<bool>,
    archive_last_returned: Option<bool>,
    sequence: Vec<String>,
}

impl QuiescenceWaits {
    fn record_transport(&mut self, elapsed_us: u64, returned: bool) {
        self.total_us = self.total_us.saturating_add(elapsed_us);
        self.transport_idle_us = self.transport_idle_us.saturating_add(elapsed_us);
        self.transport_calls = self.transport_calls.saturating_add(1);
        self.transport_last_returned = Some(returned);
        self.sequence.push("transport_idle".into());
    }

    fn record_archive(&mut self, elapsed_us: u64, returned: bool) {
        self.total_us = self.total_us.saturating_add(elapsed_us);
        self.archive_visible_us = self.archive_visible_us.saturating_add(elapsed_us);
        self.archive_calls = self.archive_calls.saturating_add(1);
        self.archive_last_returned = Some(returned);
        self.sequence.push("archive_visible".into());
    }

    fn record_host_stop(&mut self, elapsed_us: u64) {
        self.total_us = self.total_us.saturating_add(elapsed_us);
        self.host_stop_us = self.host_stop_us.saturating_add(elapsed_us);
        self.host_stop_calls = self.host_stop_calls.saturating_add(1);
        self.sequence.push("host_stop".into());
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct Sample {
    schema: String,
    run_id: String,
    config: String,
    phase: String,
    iteration: usize,
    task_id: String,
    class: String,
    expected_images: usize,
    cache_eligible: bool,
    outcome: String,
    reason: Option<String>,
    kernel_outcome: Option<String>,
    started_us: u64,
    deliver_return_us: Option<u64>,
    round_started_us: Option<u64>,
    committed_us: Option<u64>,
    finished_us: Option<u64>,
    local_finish_us: Option<u64>,
    ser_us: Option<u64>,
    quiescent_us: Option<u64>,
    quiescent_at_us: Option<u64>,
    quiescent: bool,
    harness_wait_us: u64,
    #[serde(default)]
    terminal_wait_us: u64,
    #[serde(default)]
    quiescence_timeout: bool,
    #[serde(default)]
    quiescence_waits: QuiescenceWaits,
    body_bytes: Option<u64>,
    images: Option<usize>,
    verify_ok: Option<bool>,
    verify_error: Option<String>,
    open_count: u64,
    cache_hits_delta: u64,
    cache_misses_delta: u64,
    cache_inserts_delta: u64,
    cache_evictions_delta: u64,
    cache_hit: Option<bool>,
    cache_expected_ok: Option<bool>,
    requests_delta: u64,
    completed_delta: u64,
    failed_delta: u64,
    cancelled_delta: u64,
    in_flight_after: u64,
    lanes_busy_after: u64,
    lanes_created_total: u64,
    lanes_reused_total: u64,
    lanes_discarded_total: u64,
    bridge_outstanding_after: usize,
    archive_caught_up: Option<bool>,
    archive_queued: Option<u64>,
    archive_done: Option<u64>,
    bus_dropped: u64,
    bus_latest_seq: u64,
    bus_emitted: u64,
    // ---- gperf-sample-v2 additive fields (all optional so v1 raw still loads) ----
    /// Resolved observer mode for this row: "lean" or "full".
    #[serde(default)]
    observer_mode: Option<String>,
    /// Real Probe time at the start of this iteration's preparation, before
    /// force_miss staging, open-counter reset and stat snapshots.
    #[serde(default)]
    prep_started_us: Option<u64>,
    /// prep_started_us -> started_us (staging + reset + counter reads).
    #[serde(default)]
    prep_us: Option<u64>,
    /// finished_us - prep_started_us: terminal latency including per-iteration
    /// preparation. Not the primary T_local_finish series.
    #[serde(default)]
    prep_inclusive_finish_us: Option<u64>,
    /// quiescent_at_us - prep_started_us: full iteration cycle from prep start
    /// to observed quiescence; None when quiescence timed out.
    #[serde(default)]
    iteration_cycle_us: Option<u64>,
    /// light.started_us - heavy.started_us in a paired T5 iteration (None for
    /// unpaired configs and when light/primary was not started).
    #[serde(default)]
    pair_arrival_offset_us: Option<u64>,
    /// max(heavy.finished, light.finished) - heavy.started_us in a paired
    /// iteration; None unless both legs reached a terminal event.
    #[serde(default)]
    pair_complete_us: Option<u64>,
    /// Requested minimum offset for the paired arm (None = immediate after
    /// heavy deliver returned). The actual offset is pair_arrival_offset_us.
    #[serde(default)]
    pair_arrival_planned_offset_us: Option<u64>,
    /// Observer real time of round.first_token minus this leg's start; None
    /// when no such event was observed (the DONE_SSE backend has no tokens).
    #[serde(default)]
    first_token_us: Option<u64>,
    /// Observer real time of round.first_action minus this leg's start; None
    /// when no action was observed (the DONE_SSE backend has no action).
    #[serde(default)]
    first_action_us: Option<u64>,
    /// Kernel host-clock sent_us -> first_action_us from the round.timeline
    /// event. Only populated for real (non-frozen) host clocks and when both
    /// anchors and a first_action exist; never inferred from local_finish_us.
    #[serde(default)]
    ttfa_us: Option<u64>,
    /// Kernel host-clock opportunity_us -> first_action_us; same availability
    /// rule as ttfa_us. This is a local harness metric, not Provider TTFA.
    #[serde(default)]
    opportunity_ttfa_us: Option<u64>,
    /// Explicit cache expectation: ineligible | dynamic | observed |
    /// hit_required | miss_required. Only hit_required/miss_required rows
    /// make cache_expected_ok a hard pass/fail check.
    #[serde(default)]
    cache_expectation: Option<String>,
    // ---- gperf-sample-v3 additive fields; v1/v2 raw still deserialize ----
    /// Whether this run passed --verify. v3/v4 require Some(false) on timed runs
    /// and Some(true) with verify_ok==Some(true) on verify runs. Absent on v1/v2.
    #[serde(default)]
    verify_required: Option<bool>,
    /// "leg": cache_*_delta fields are cut per leg (light/ineligible rows are
    /// zero). v2 raw lacked this and carried iteration totals on both rows.
    #[serde(default)]
    cache_delta_scope: Option<String>,
    /// "iteration": requests_delta/completed_delta/failed_delta/cancelled_delta
    /// are whole-iteration transport totals; do not sum them across paired rows.
    #[serde(default)]
    transport_delta_scope: Option<String>,
    /// Per-leg Recorder.open count (same as open_count; explicit leg scope).
    #[serde(default)]
    leg_requests: Option<u64>,
    /// Per-leg terminal finished flag; true only for round.finished (any kernel
    /// outcome); false for aborted/timeout/unfinished.
    #[serde(default)]
    leg_finished: Option<bool>,
    /// "primary": pair_* fields are stored once on the primary row of a T5
    /// pair; light rows leave them null so n counts unique pairs, not rows.
    #[serde(default)]
    pair_metrics_owner: Option<String>,
    /// Total measured raw rows this run announced it would write
    /// (count * legs). v3/v4 offline checks this against the rows it actually saw.
    #[serde(default)]
    run_rows_expected: Option<u64>,
    /// Zero-based ordinal of this row in the run's measured stream. v3/v4
    /// offline requires the ordinals to cover 0..rows.len() exactly once.
    #[serde(default)]
    run_row_ordinal: Option<u64>,
    // ---- gperf-sample-v4 additive field; v1/v2/v3 raw still deserialize ----
    /// Scripted local backend that produced this row: done | text | action | fail.
    /// v4 requires this and offline rejects mixing different values in a run/pool.
    #[serde(default)]
    backend_mode: Option<String>,
}

struct IterResult {
    samples: Vec<Sample>,
    stop_run: bool,
    error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct StageStamp {
    seq: u64,
    kind: String,
    real_us: u64,
    rel_heavy_us: i64,
    rel_light_us: Option<i64>,
    trigger: Option<String>,
    round: Option<u64>,
    outcome: Option<String>,
}

/// One measured iteration of harness-observable stage timestamps. These are
/// EventObserver receipt times for existing kernel events (trigger/round/
/// effect/terminal), not internal kernel-function probe points.
#[derive(Clone, Debug, Serialize)]
struct StageProbeRow {
    schema: String,
    run_id: String,
    config: String,
    iteration: usize,
    phase: String,
    prep_started_us: Option<u64>,
    started_heavy_us: u64,
    started_light_us: Option<u64>,
    quiescent_at_us: Option<u64>,
    stages: Vec<StageStamp>,
}

#[cfg(feature = "sqlite")]
fn archive_ready(host: &Host) -> bool {
    !host.archive().is_wired() || host.archive().writes_ready()
}

#[cfg(not(feature = "sqlite"))]
fn archive_ready(_host: &Host) -> bool {
    true
}

#[cfg(feature = "sqlite")]
fn archive_state(host: &Host) -> (Option<bool>, Option<u64>, Option<u64>) {
    let archive = host.archive();
    let (queued, done) = archive.writer_watermark();
    (Some(archive.caught_up()), Some(queued), Some(done))
}

#[cfg(not(feature = "sqlite"))]
fn archive_state(_host: &Host) -> (Option<bool>, Option<u64>, Option<u64>) {
    (None, None, None)
}

/// Wait for the archive writer to make every accepted point visible. Uses the
/// existing archive Condvar/helper wait; only valid while this single harness
/// thread submits no new archive points. Returns true when there is no wired
/// writer or the writer reports visibility.
#[cfg(feature = "sqlite")]
fn wait_archive_visible(host: &Host, remaining: Duration) -> bool {
    let archive = host.archive();
    !archive.is_wired() || archive.await_writes(remaining)
}

#[cfg(not(feature = "sqlite"))]
fn wait_archive_visible(_host: &Host, _remaining: Duration) -> bool {
    true
}

fn bench_quiescent(host: &Host, http: &HttpTransport) -> bool {
    let stats = http.stats();
    host.rounds().is_empty()
        && host.llm_rounds().is_empty()
        && host.bridge().outstanding() == 0
        && stats.in_flight == 0
        && stats.lanes_busy == 0
        && archive_ready(host)
}

/// Step the host until done is true or the real deadline passes. This is the
/// terminal-event wait (not the post-terminal quiescence wait): it sleeps on
/// the host StopHandle notification and never polls on a fixed interval; the
/// deadline is the single safety bound. Returns (done, accumulated_wait_us).
fn pump_until(
    host: &mut Host,
    probe: &Probe,
    stop: &StopHandle,
    deadline: Instant,
    frozen_now_us: Option<u64>,
    mut done: impl FnMut(&Host) -> bool,
) -> (bool, u64) {
    let mut waited_us = 0u64;
    loop {
        let seen = stop.generation();
        host.step(frozen_now_us.unwrap_or_else(|| probe.now_us()));
        if done(host) {
            return (true, waited_us);
        }
        // An action/tool round can advance through a few internal host states
        // after the EffectApplied wake (receipt -> turn -> collect -> commit)
        // without emitting another bus event to wake the StopHandle. Give it
        // up to four immediate synchronous host steps while an LLM round is
        // still live; these are not sleeps, not a sampling interval and not
        // wall-clock polling. The plain completion backend returns above on
        // its first step and never enters this loop.
        let mut immediate = 0usize;
        while immediate < 4 && !host.llm_rounds().is_empty() {
            host.step(frozen_now_us.unwrap_or_else(|| probe.now_us()));
            immediate += 1;
            if done(host) {
                return (true, waited_us);
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return (false, waited_us);
        }
        let budget = deadline.saturating_duration_since(now);
        let wait_start = Instant::now();
        stop.wait(Some(budget), seen);
        waited_us = waited_us.saturating_add(wait_start.elapsed().as_micros() as u64);
    }
}

struct Bench {
    h: Host,
    p: Arc<Probe>,
    stop: StopHandle,
    observer: Arc<Observer>,
    recorder: Arc<RecorderSpec>,
    http: HttpTransport,
    bus: EventBus,
    heavy: Handle,
    light: Option<Handle>,
    config: ConfigId,
    prepared: Vec<PreparedImage>,
    run_id: String,
    timeout: Duration,
    frozen_now_us: Option<u64>,
    observer_mode: ObserverMode,
    backend_mode: BackendMode,
    pair_arrival_offset_us: Option<u64>,
}

impl Bench {
    fn execute_iteration(&mut self, iteration: usize, phase: &str) -> IterResult {
        // Preparation starts here. force_miss staging, recorder reset, stat
        // snapshots and any planned pair wait are all visible in prep_us or
        // the paired arrival offset; none of them is silently dropped.
        let prep_started_at = self.p.now_us();
        if self.config.force_miss() && !self.prepared.is_empty() {
            let block = perf::staged_block(self.prepared.clone(), self.p.now_us());
            self.h.stage_for_live(block);
        }
        self.recorder
            .opens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let stats_before = self.http.stats();
        let heavy_base = self.observer.terminal_count(self.heavy);
        let heavy = self.heavy;
        let light_handle = self.light;
        let light_base = light_handle
            .map(|handle| self.observer.terminal_count(handle))
            .unwrap_or(0);
        let timeout = self.timeout;
        let host_now = self.frozen_now_us.unwrap_or_else(|| self.p.now_us());

        let started_heavy = self.p.now_us();
        let prep_us = started_heavy.saturating_sub(prep_started_at);
        let delivered_heavy = self.h.deliver(
            Event::ExternalChannel {
                channel: "bench".into(),
            },
            host_now,
        );
        let return_heavy = self.p.now_us();

        let mut started_light = None;
        let mut delivered_light = 0usize;
        let mut return_light = None;
        if light_handle.is_some() {
            if let Some(offset) = self.pair_arrival_offset_us {
                // Planned minimum heavy->light offset. This is still a
                // synchronous host: when heavy's deliver already ran longer
                // than the plan, actual >= planned and the raw row records
                // both values. It never claims simultaneous execution.
                let target = started_heavy.saturating_add(offset);
                while self.p.now_us() < target {
                    std::hint::spin_loop();
                }
            }
            let started = self.p.now_us();
            started_light = Some(started);
            delivered_light = self.h.deliver(
                Event::ExternalChannel {
                    channel: "light".into(),
                },
                host_now,
            );
            return_light = Some(self.p.now_us());
        }
        let heavy_launched = delivered_heavy == 1;
        let light_launched = light_handle.is_some() && delivered_light == 1;

        let observer = self.observer.clone();
        // One safety deadline is shared by the terminal wait and the whole
        // post-terminal quiescence wait for this iteration. It is never reset
        // by a sub-wait and is not a sampling cadence.
        let wait_deadline = Instant::now() + timeout;
        let mut terminal_wait_us = 0u64;
        let mut terminal_ok = true;
        if heavy_launched || light_launched {
            let (ok, waited) = pump_until(
                &mut self.h,
                &self.p,
                &self.stop,
                wait_deadline,
                self.frozen_now_us,
                |_host| {
                    let heavy_done = !heavy_launched || observer.terminal_count(heavy) > heavy_base;
                    let light_done = match light_handle {
                        Some(handle) if light_launched => {
                            observer.terminal_count(handle) > light_base
                        }
                        _ => true,
                    };
                    heavy_done && light_done
                },
            );
            terminal_ok = ok;
            terminal_wait_us = waited;
        }

        // Post-terminal quiescence uses subsystem conditions directly: after a
        // host step/predicate check it calls HttpTransport::wait_quiescent and
        // archive.await_writes with the remaining shared budget, then rechecks
        // the full predicate with another host step. Only residual Host/device
        // state can then wait on the StopHandle (event-driven, same deadline).
        // A false result is recorded as quiescence_timeout; it is never turned
        // into a completed quiescence and never discards the sample.
        let mut quiescence_waits = QuiescenceWaits::default();
        let mut quiescent = false;
        loop {
            if Instant::now() >= wait_deadline {
                break;
            }
            let step_now = self.frozen_now_us.unwrap_or_else(|| self.p.now_us());
            self.h.step(step_now);
            if bench_quiescent(&self.h, &self.http) {
                quiescent = true;
                break;
            }
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait_start = Instant::now();
            let transport_ok = self.http.wait_quiescent(remaining);
            let transport_elapsed = wait_start.elapsed().as_micros() as u64;
            quiescence_waits.record_transport(transport_elapsed, transport_ok);
            if Instant::now() >= wait_deadline {
                break;
            }
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            let wait_start = Instant::now();
            let archive_ok = wait_archive_visible(&self.h, remaining);
            let archive_elapsed = wait_start.elapsed().as_micros() as u64;
            quiescence_waits.record_archive(archive_elapsed, archive_ok);
            if Instant::now() >= wait_deadline {
                break;
            }
            // Recheck after the direct waits with a fresh host step and a
            // fresh generation read before that step so a wake is not lost.
            let seen_after_waits = self.stop.generation();
            let step_now = self.frozen_now_us.unwrap_or_else(|| self.p.now_us());
            self.h.step(step_now);
            if bench_quiescent(&self.h, &self.http) {
                quiescent = true;
                break;
            }
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            // Transport and archive have just reported idle/visible; any
            // remaining condition is Host/device state advanced by host events.
            let wait_start = Instant::now();
            self.stop.wait(Some(remaining), seen_after_waits);
            quiescence_waits.record_host_stop(wait_start.elapsed().as_micros() as u64);
        }
        let quiescence_timeout = !quiescent;
        let harness_wait_us = terminal_wait_us.saturating_add(quiescence_waits.total_us);
        let quiescent_at = quiescent.then(|| self.p.now_us());

        let stats_after = self.http.stats();
        let opens = std::mem::take(
            &mut *self
                .recorder
                .opens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let bridge_outstanding = self.h.bridge().outstanding();
        let (archive_caught_up, archive_queued, archive_done) = archive_state(&self.h);
        let bus = self.bus.stats();
        let timeout_us = timeout.as_micros() as u64;

        // Resolve each leg's terminal once, outside the row closure, so the
        // paired fields use exactly the same terminal instants as the rows.
        let heavy_terminal_row =
            if delivered_heavy == 1 && observer.terminal_count(heavy) > heavy_base {
                observer.last_terminal(heavy)
            } else {
                None
            };
        let light_terminal_row = match light_handle {
            Some(handle)
                if delivered_light == 1 && observer.terminal_count(handle) > light_base =>
            {
                observer.last_terminal(handle)
            }
            _ => None,
        };
        let pair_complete_us = if light_handle.is_some() {
            match (&heavy_terminal_row, &light_terminal_row) {
                (Some(heavy_terminal), Some(light_terminal)) => Some(
                    heavy_terminal
                        .real_us
                        .max(light_terminal.real_us)
                        .saturating_sub(started_heavy),
                ),
                _ => None,
            }
        } else {
            None
        };
        let pair_arrival_offset_us =
            started_light.map(|started| started.saturating_sub(started_heavy));

        let mut samples = Vec::new();
        let primary_class = self.config.primary_class();
        let make_row = |class: &str,
                        started: u64,
                        deliver_return: Option<u64>,
                        delivered: usize,
                        is_primary: bool|
         -> Sample {
            let class_opens: Vec<&OpenRecord> =
                opens.iter().filter(|open| open.class == class).collect();
            let open = class_opens.first().copied();
            let open_count = class_opens.len() as u64;
            let terminal = if delivered == 1 {
                if is_primary {
                    heavy_terminal_row.clone()
                } else {
                    light_terminal_row.clone()
                }
            } else {
                None
            };
            let (outcome, reason, kernel_outcome) = if delivered != 1 {
                (
                    "deliver_refused".to_owned(),
                    Some(format!("deliver returned {delivered}")),
                    None,
                )
            } else if let Some(terminal) = &terminal {
                classify_terminal(terminal)
            } else if !terminal_ok {
                (
                    "timeout".to_owned(),
                    Some(format!("no terminal round event within {timeout_us} us")),
                    None,
                )
            } else {
                (
                    "unfinished".to_owned(),
                    Some("terminal event did not advance".into()),
                    None,
                )
            };
            let finished_us = terminal.as_ref().map(|terminal| terminal.real_us);
            let local_finish_us = finished_us.map(|finished| finished.saturating_sub(started));
            let ser_us = open.map(|open| open.at_us.saturating_sub(started));
            let prep_inclusive_finish_us =
                finished_us.map(|finished| finished.saturating_sub(prep_started_at));
            let iteration_cycle_us = quiescent_at.map(|at| at.saturating_sub(prep_started_at));
            let stages = terminal
                .as_ref()
                .and_then(|terminal| observer.round_stages(terminal.round))
                .unwrap_or_default();
            // Kernel host-clock anchors only make sense on a real host clock;
            // the frozen diagnostic clocks every anchor to the same value.
            let stage_metrics =
                observer_stage_metrics(started, stages, self.frozen_now_us.is_some());
            let round_started_us = terminal
                .as_ref()
                .and_then(|terminal| observer.round_started_us(terminal.round));
            let committed_us = terminal.as_ref().and_then(|terminal| terminal.committed_us);
            let cache_eligible = is_primary && self.config.cache_eligible();
            let hits = stats_after
                .cache_hits
                .saturating_sub(stats_before.cache_hits);
            let misses = stats_after
                .cache_misses
                .saturating_sub(stats_before.cache_misses);
            let cache_hit = cache_eligible.then_some(hits > 0);
            let cache_expectation = if !cache_eligible {
                "ineligible"
            } else {
                match self.config {
                    ConfigId::T1 | ConfigId::T5Hit if self.frozen_now_us.is_some() => {
                        "hit_required"
                    }
                    ConfigId::T1 | ConfigId::T5Hit => "dynamic",
                    ConfigId::T2 | ConfigId::T5Miss => "miss_required",
                    _ => "observed",
                }
            };
            let cache_expected_ok = match cache_expectation {
                "hit_required" if delivered == 1 => Some(hits == 1 && misses == 0),
                "miss_required" if delivered == 1 => Some(hits == 0 && misses == 1),
                "hit_required" | "miss_required" => Some(false),
                _ => None,
            };
            // Cache deltas are per leg for v3/v4: only the cache-eligible primary
            // row owns them; paired light rows are zero because they never
            // look up the body cache. Transport deltas stay iteration totals
            // and are marked transport_delta_scope="iteration".
            let cache_hits_delta = if cache_eligible { hits } else { 0 };
            let cache_misses_delta = if cache_eligible { misses } else { 0 };
            let cache_inserts_delta = if cache_eligible {
                stats_after
                    .cache_inserts
                    .saturating_sub(stats_before.cache_inserts)
            } else {
                0
            };
            let cache_evictions_delta = if cache_eligible {
                stats_after
                    .cache_evictions
                    .saturating_sub(stats_before.cache_evictions)
            } else {
                0
            };
            let leg_finished = terminal
                .as_ref()
                .is_some_and(|terminal| terminal.kind == "round.finished");
            // v4 owner is always explicit: primary | light | none. "none" marks
            // an unpaired row (or a pair whose metrics are absent because no
            // terminal was reached); light rows may never carry pair values.
            let pair_metrics_owner = Some(if self.config.paired() {
                if is_primary { "primary" } else { "light" }.to_owned()
            } else {
                "none".to_owned()
            });
            let (images, verify_ok, verify_error) = match open {
                Some(open) => (open.images, open.verify_ok, open.verify_error.clone()),
                None => (None, None, None),
            };
            Sample {
                schema: SAMPLE_SCHEMA.into(),
                run_id: self.run_id.clone(),
                config: self.config.label().into(),
                phase: phase.into(),
                iteration,
                task_id: format!("{}-{:06}-{}", self.config.label(), iteration, class),
                class: class.into(),
                expected_images: if class == "light" {
                    0
                } else {
                    self.config.images()
                },
                cache_eligible,
                outcome,
                reason,
                kernel_outcome,
                started_us: started,
                deliver_return_us: deliver_return,
                round_started_us,
                committed_us,
                finished_us,
                local_finish_us,
                ser_us,
                quiescent_us: quiescent_at.map(|at| at.saturating_sub(started)),
                quiescent_at_us: quiescent_at,
                quiescent,
                harness_wait_us,
                terminal_wait_us,
                quiescence_timeout,
                quiescence_waits: quiescence_waits.clone(),
                body_bytes: open.map(|open| open.body_bytes),
                images,
                verify_ok,
                verify_error,
                open_count,
                cache_hits_delta,
                cache_misses_delta,
                cache_inserts_delta,
                cache_evictions_delta,
                cache_hit,
                cache_expected_ok,
                requests_delta: stats_after.requests.saturating_sub(stats_before.requests),
                completed_delta: stats_after.completed.saturating_sub(stats_before.completed),
                failed_delta: stats_after.failed.saturating_sub(stats_before.failed),
                cancelled_delta: stats_after.cancelled.saturating_sub(stats_before.cancelled),
                in_flight_after: stats_after.in_flight,
                lanes_busy_after: stats_after.lanes_busy,
                lanes_created_total: stats_after.lanes_created,
                lanes_reused_total: stats_after.lanes_reused,
                lanes_discarded_total: stats_after.lanes_discarded,
                bridge_outstanding_after: bridge_outstanding,
                archive_caught_up,
                archive_queued,
                archive_done,
                bus_dropped: bus.dropped,
                bus_latest_seq: bus.latest_seq,
                bus_emitted: bus.emitted,
                observer_mode: Some(self.observer_mode.as_str().to_owned()),
                prep_started_us: Some(prep_started_at),
                prep_us: Some(prep_us),
                prep_inclusive_finish_us,
                iteration_cycle_us,
                pair_arrival_offset_us: is_primary.then_some(pair_arrival_offset_us).flatten(),
                pair_complete_us: is_primary.then_some(pair_complete_us).flatten(),
                pair_arrival_planned_offset_us: is_primary
                    .then_some(self.pair_arrival_offset_us)
                    .flatten(),
                first_token_us: stage_metrics.first_token_us,
                first_action_us: stage_metrics.first_action_us,
                ttfa_us: stage_metrics.ttfa_us,
                opportunity_ttfa_us: stage_metrics.opportunity_ttfa_us,
                cache_expectation: Some(cache_expectation.to_owned()),
                verify_required: Some(self.recorder.verify),
                cache_delta_scope: Some("leg".into()),
                transport_delta_scope: Some("iteration".into()),
                leg_requests: Some(open_count),
                leg_finished: Some(leg_finished),
                pair_metrics_owner,
                // Filled by the run loop when this row is written to measured
                // raw; warmup rows never carry offline completeness metadata.
                run_rows_expected: None,
                run_row_ordinal: None,
                backend_mode: Some(self.backend_mode.as_str().to_owned()),
            }
        };

        samples.push(make_row(
            primary_class,
            started_heavy,
            Some(return_heavy),
            delivered_heavy,
            true,
        ));
        if light_handle.is_some() {
            samples.push(make_row(
                "light",
                started_light.unwrap_or(started_heavy),
                return_light,
                delivered_light,
                false,
            ));
        }
        let stop_run = (!terminal_ok && (heavy_launched || light_launched)) || !quiescent;
        let error = if stop_run {
            Some(if !terminal_ok && (heavy_launched || light_launched) {
                "iteration did not reach a terminal round event before the timeout".to_owned()
            } else {
                "iteration did not reach host/transport/archive/device quiescence before the timeout".to_owned()
            })
        } else {
            None
        };
        IterResult {
            samples,
            stop_run,
            error,
        }
    }
}

// ---- process CPU / memory sampling (outer monitor, never on the timed path) ----

#[derive(Clone, Debug, Default, Serialize)]
struct ProcSample {
    user_us: Option<u64>,
    system_us: Option<u64>,
    rss_bytes: Option<u64>,
    peak_rss_bytes: Option<u64>,
    private_bytes: Option<u64>,
}

#[cfg(windows)]
fn proc_sample() -> ProcSample {
    use std::ffi::c_void;
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct MemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(
            handle: *mut c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(
            handle: *mut c_void,
            counters: *mut MemoryCountersEx,
            cb: u32,
        ) -> i32;
    }
    let mut out = ProcSample::default();
    unsafe {
        let handle = GetCurrentProcess();
        let mut creation = FileTime { low: 0, high: 0 };
        let mut exit = FileTime { low: 0, high: 0 };
        let mut kernel = FileTime { low: 0, high: 0 };
        let mut user = FileTime { low: 0, high: 0 };
        if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
            let ticks = |time: &FileTime| ((time.high as u64) << 32 | time.low as u64) / 10;
            out.system_us = Some(ticks(&kernel));
            out.user_us = Some(ticks(&user));
        }
        let mut counters = MemoryCountersEx {
            cb: 0,
            page_fault_count: 0,
            peak_working_set_size: 0,
            working_set_size: 0,
            quota_peak_paged_pool_usage: 0,
            quota_paged_pool_usage: 0,
            quota_peak_non_paged_pool_usage: 0,
            quota_non_paged_pool_usage: 0,
            pagefile_usage: 0,
            peak_pagefile_usage: 0,
            private_usage: 0,
        };
        counters.cb = std::mem::size_of::<MemoryCountersEx>() as u32;
        if GetProcessMemoryInfo(handle, &mut counters, counters.cb) != 0 {
            out.rss_bytes = Some(counters.working_set_size as u64);
            out.peak_rss_bytes = Some(counters.peak_working_set_size as u64);
            out.private_bytes = Some(counters.private_usage as u64);
        }
    }
    out
}

#[cfg(not(windows))]
fn proc_sample() -> ProcSample {
    // This pilot was exercised on Windows; no other platform CPU/memory is
    // inferred. Missing values stay null in the report.
    ProcSample::default()
}

fn proc_delta_json(start: &ProcSample, end: &ProcSample) -> Value {
    let delta = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a)),
        _ => None,
    };
    let user = delta(start.user_us, end.user_us);
    let system = delta(start.system_us, end.system_us);
    let total = match (user, system) {
        (Some(u), Some(s)) => Some(u.saturating_add(s)),
        _ => None,
    };
    json!({
        "cpu_user_ms": user.map(|us| us as f64 / 1000.0),
        "cpu_system_ms": system.map(|us| us as f64 / 1000.0),
        "cpu_total_ms": total.map(|us| us as f64 / 1000.0),
        "rss_start_bytes": start.rss_bytes,
        "rss_end_bytes": end.rss_bytes,
        "private_end_bytes": end.private_bytes,
        "peak_rss_bytes": end.peak_rss_bytes,
        "peak_private_bytes": end.private_bytes,
    })
}

// ---- statistics (nearest rank; no winsorizing / filtering) ----

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Quantiles {
    n: usize,
    p50: Option<u64>,
    p95: Option<u64>,
    p99: Option<u64>,
    p99_9: Option<u64>,
    min: Option<u64>,
    max: Option<u64>,
    mean_us: Option<f64>,
    ge_1ms: u64,
    ge_5ms: u64,
    ge_10ms: u64,
    slowest: Vec<Slowest>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Slowest {
    task_id: String,
    value_us: u64,
}

fn nearest_rank(sorted: &[u64], numerator: usize, denominator: usize) -> Option<u64> {
    let n = sorted.len();
    if n == 0 {
        return None;
    }
    let rank = (n.saturating_mul(numerator)).div_ceil(denominator).max(1);
    sorted.get(rank - 1).copied()
}

fn quantiles(values: &[(u64, String)]) -> Quantiles {
    let mut sorted: Vec<u64> = values.iter().map(|(value, _)| *value).collect();
    sorted.sort_unstable();
    let n = sorted.len();
    if n == 0 {
        return Quantiles::default();
    }
    let mean = sorted.iter().map(|value| *value as f64).sum::<f64>() / n as f64;
    let mut slowest: Vec<Slowest> = values
        .iter()
        .map(|(value, task_id)| Slowest {
            task_id: task_id.clone(),
            value_us: *value,
        })
        .collect();
    slowest.sort_by(|a, b| {
        b.value_us
            .cmp(&a.value_us)
            .then_with(|| a.task_id.cmp(&b.task_id))
    });
    slowest.truncate(10);
    Quantiles {
        n,
        p50: nearest_rank(&sorted, 50, 100),
        p95: nearest_rank(&sorted, 95, 100),
        p99: nearest_rank(&sorted, 99, 100),
        p99_9: nearest_rank(&sorted, 999, 1000),
        min: sorted.first().copied(),
        max: sorted.last().copied(),
        mean_us: Some((mean * 1000.0).round() / 1000.0),
        ge_1ms: sorted.iter().filter(|value| **value >= 1000).count() as u64,
        ge_5ms: sorted.iter().filter(|value| **value >= 5000).count() as u64,
        ge_10ms: sorted.iter().filter(|value| **value >= 10000).count() as u64,
        slowest,
    }
}

fn value_pairs<F: Fn(&Sample) -> Option<u64>>(rows: &[&Sample], get: F) -> Vec<(u64, String)> {
    rows.iter()
        .filter_map(|row| get(row).map(|value| (value, row.task_id.clone())))
        .collect()
}

/// How many rows of a class actually contributed to one metric's quantiles.
/// Defined for any value of `tasks`; never changes the nearest-rank denominator.
#[derive(Clone, Debug, Default, Serialize)]
struct MetricCoverage {
    present: usize,
    missing: usize,
}

fn metric_coverage(tasks: usize, quantiles: &Quantiles) -> MetricCoverage {
    MetricCoverage {
        present: quantiles.n,
        missing: tasks.saturating_sub(quantiles.n),
    }
}

/// Only the four known schemas are accepted. Anything else is a hard
/// schema_unknown row failure, never a silent legacy fallback for verify or
/// run-completeness checks (cache already required an expectation for non-v1).
fn schema_problem(row: &Sample) -> Option<&'static str> {
    (!known_schema(&row.schema)).then_some("schema_unknown")
}

fn strict_cache_expectation(row: &Sample) -> bool {
    matches!(
        row.cache_expectation.as_deref(),
        Some("hit_required") | Some("miss_required")
    )
}

/// None means the verify signal is acceptable for this row. v3/v4 carry
/// verify_required on every row: it must exist, verify_required=true requires
/// verify_ok=Some(true), and verify_required=false must not claim a result.
/// v1/v2 had no verify_required; they keep the old explicit verify_ok=false
/// check only, so old raw is not reclassified without evidence. Unknown
/// schemas are rejected separately by schema_problem (they never reach a
/// legacy verify exemption).
fn verify_problem(row: &Sample) -> Option<&'static str> {
    if row.verify_ok == Some(false) {
        return Some("verify_failed");
    }
    if completeness_schema(&row.schema) {
        match row.verify_required {
            None => return Some("verify_required_missing"),
            Some(true) if row.verify_ok != Some(true) => return Some("verify_missing_required"),
            Some(false) if row.verify_ok.is_some() => return Some("verify_unexpected_result"),
            _ => {}
        }
    }
    None
}

/// None means the cache signal is acceptable. v2/v3/v4 require an explicit
/// cache_expectation on every row; only v1 may omit it as legacy_unknown.
/// hit_required/miss_required require cache_expected_ok=Some(true): a missing
/// signal is a failure, not a pass. Strict expectations on ineligible rows and
/// unknown enum values are invalid. dynamic/observed/ineligible are exempt
/// from the strict pass/fail bit and are counted separately in the summary.
fn cache_signal_problem(row: &Sample) -> Option<&'static str> {
    let expectation = match row.cache_expectation.as_deref() {
        Some(value) => value,
        None if row.schema == SAMPLE_SCHEMA_V1 => return None,
        None => return Some("cache_expectation_missing"),
    };
    let strict = matches!(expectation, "hit_required" | "miss_required");
    if strict {
        if !row.cache_eligible {
            return Some("cache_expected_for_ineligible");
        }
        return match row.cache_expected_ok {
            Some(true) => None,
            Some(false) => Some("cache_expected_mismatch"),
            None => Some("cache_expected_missing"),
        };
    }
    match expectation {
        "ineligible" if row.cache_eligible => Some("cache_expectation_inconsistent"),
        "ineligible" | "dynamic" | "observed" => None,
        _ => Some("cache_expectation_unknown"),
    }
}

/// One row is a harness failure unless it has a known schema, is a completed,
/// quiescent row with its local_finish and ser timings present, a valid verify
/// signal, and a satisfied cache signal where one is required. Non-completed
/// outcomes (aborted, deliver_refused, timeout, unfinished, kernel_stale, ...)
/// fail.
fn row_is_failure(row: &Sample) -> bool {
    row.outcome != "completed"
        || schema_problem(row).is_some()
        || verify_problem(row).is_some()
        || cache_signal_problem(row).is_some()
        || row.quiescence_timeout
        || !row.quiescent
        || row.local_finish_us.is_none()
        || (row.outcome == "completed" && row.ser_us.is_none())
}

#[derive(Clone, Debug, Default, Serialize)]
struct ClassSummary {
    tasks: usize,
    completed: usize,
    non_completed: usize,
    outcomes: BTreeMap<String, usize>,
    coverage: BTreeMap<String, MetricCoverage>,
    local_finish_us: Quantiles,
    ser_us: Quantiles,
    quiescent_us: Quantiles,
    prep_us: Quantiles,
    prep_inclusive_finish_us: Quantiles,
    iteration_cycle_us: Quantiles,
    first_token_us: Quantiles,
    first_action_us: Quantiles,
    ttfa_us: Quantiles,
    opportunity_ttfa_us: Quantiles,
    pair_complete_us: Quantiles,
    pair_arrival_offset_us: Quantiles,
    cache_hits: u64,
    cache_misses: u64,
    cache_inserts: u64,
    cache_evictions: u64,
    cache_hit_rate: Option<f64>,
    cache_expected_mismatches: usize,
    cache_expected_checked: usize,
    cache_expected_missing: usize,
    cache_expectation_missing: usize,
    cache_signal_invalid: usize,
    cache_expectation_counts: BTreeMap<String, usize>,
    verify_required_rows: usize,
    verify_failures: usize,
    verify_missing_required: usize,
    verify_signal_invalid: usize,
    unknown_schema_rows: usize,
    quiescent_timeouts: usize,
    completed_missing_ser: usize,
    failed: bool,
    failure_reasons: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct RunSummary {
    schema: String,
    run_id: String,
    config: String,
    samples: usize,
    iterations: usize,
    observer_modes: Vec<String>,
    backend_modes: Vec<String>,
    classes: BTreeMap<String, ClassSummary>,
    failed: bool,
    failure_reasons: Vec<String>,
}

fn summarize_run(rows: &[Sample], run_id: &str, config: &str) -> RunSummary {
    let mut classes = BTreeMap::new();
    let names: Vec<String> = {
        let mut set = std::collections::BTreeSet::new();
        for row in rows {
            set.insert(row.class.clone());
        }
        set.into_iter().collect()
    };
    for name in names {
        let class_rows: Vec<&Sample> = rows.iter().filter(|row| row.class == name).collect();
        let tasks = class_rows.len();
        let mut outcomes = BTreeMap::new();
        let mut completed = 0usize;
        for row in &class_rows {
            *outcomes.entry(row.outcome.clone()).or_insert(0) += 1;
            if row.outcome == "completed" {
                completed += 1;
            }
        }
        let non_completed = tasks.saturating_sub(completed);
        let local = value_pairs(&class_rows, |row| row.local_finish_us);
        let serialization = value_pairs(&class_rows, |row| row.ser_us);
        let quiet = value_pairs(&class_rows, |row| row.quiescent_us);
        let prep = value_pairs(&class_rows, |row| row.prep_us);
        let prep_inclusive = value_pairs(&class_rows, |row| row.prep_inclusive_finish_us);
        let cycle = value_pairs(&class_rows, |row| row.iteration_cycle_us);
        let first_token = value_pairs(&class_rows, |row| row.first_token_us);
        let first_action = value_pairs(&class_rows, |row| row.first_action_us);
        let ttfa = value_pairs(&class_rows, |row| row.ttfa_us);
        let opportunity_ttfa = value_pairs(&class_rows, |row| row.opportunity_ttfa_us);
        // Pair metrics belong to the primary/heavy row only. v3/v4 already
        // leave light rows null; legacy v2 raw duplicated the same pair on
        // both rows, so ignore light-class copies here as well. That makes the
        // summary's unique-pair n correct even for old v2 while raw v2 remains
        // documented as duplicated.
        let pair_complete = value_pairs(&class_rows, |row| {
            if row.class == "light" {
                None
            } else {
                row.pair_complete_us
            }
        });
        let pair_arrival = value_pairs(&class_rows, |row| {
            if row.class == "light" {
                None
            } else {
                row.pair_arrival_offset_us
            }
        });
        let local_finish_us = quantiles(&local);
        let ser_us = quantiles(&serialization);
        let quiescent_us = quantiles(&quiet);
        let prep_us = quantiles(&prep);
        let prep_inclusive_finish_us = quantiles(&prep_inclusive);
        let iteration_cycle_us = quantiles(&cycle);
        let first_token_us = quantiles(&first_token);
        let first_action_us = quantiles(&first_action);
        let ttfa_us = quantiles(&ttfa);
        let opportunity_ttfa_us = quantiles(&opportunity_ttfa);
        let pair_complete_us = quantiles(&pair_complete);
        let pair_arrival_offset_us = quantiles(&pair_arrival);
        let coverage: BTreeMap<String, MetricCoverage> = BTreeMap::from([
            (
                "local_finish_us".into(),
                metric_coverage(tasks, &local_finish_us),
            ),
            ("ser_us".into(), metric_coverage(tasks, &ser_us)),
            ("quiescent_us".into(), metric_coverage(tasks, &quiescent_us)),
            ("prep_us".into(), metric_coverage(tasks, &prep_us)),
            (
                "prep_inclusive_finish_us".into(),
                metric_coverage(tasks, &prep_inclusive_finish_us),
            ),
            (
                "iteration_cycle_us".into(),
                metric_coverage(tasks, &iteration_cycle_us),
            ),
            (
                "first_token_us".into(),
                metric_coverage(tasks, &first_token_us),
            ),
            (
                "first_action_us".into(),
                metric_coverage(tasks, &first_action_us),
            ),
            ("ttfa_us".into(), metric_coverage(tasks, &ttfa_us)),
            (
                "opportunity_ttfa_us".into(),
                metric_coverage(tasks, &opportunity_ttfa_us),
            ),
            (
                "pair_complete_us".into(),
                metric_coverage(tasks, &pair_complete_us),
            ),
            (
                "pair_arrival_offset_us".into(),
                metric_coverage(tasks, &pair_arrival_offset_us),
            ),
        ]);
        let eligible: Vec<&&Sample> = class_rows.iter().filter(|row| row.cache_eligible).collect();
        let cache_hits: u64 = eligible.iter().map(|row| row.cache_hits_delta).sum();
        let cache_misses: u64 = eligible.iter().map(|row| row.cache_misses_delta).sum();
        let cache_inserts: u64 = eligible.iter().map(|row| row.cache_inserts_delta).sum();
        let cache_evictions: u64 = eligible.iter().map(|row| row.cache_evictions_delta).sum();
        // hit_required / miss_required are strict: the summary requires
        // cache_expected_ok=Some(true), so missing/null is a failure too.
        // ineligible / dynamic / observed keep separate descriptive counts;
        // legacy v1 rows without cache_expectation are counted as
        // legacy_unknown and are exempt from the missing-expectation check.
        let mut cache_expectation_counts: BTreeMap<String, usize> = BTreeMap::new();
        for row in &class_rows {
            let key = row.cache_expectation.as_deref().unwrap_or("legacy_unknown");
            *cache_expectation_counts.entry(key.to_owned()).or_insert(0) += 1;
        }
        let cache_expected_checked = class_rows
            .iter()
            .filter(|row| strict_cache_expectation(row))
            .count();
        let mut cache_expected_mismatches = 0usize;
        let mut cache_expected_missing = 0usize;
        let mut cache_expectation_missing = 0usize;
        let mut cache_signal_invalid = 0usize;
        for row in &class_rows {
            match cache_signal_problem(row) {
                Some("cache_expected_mismatch") => cache_expected_mismatches += 1,
                Some("cache_expected_missing") => cache_expected_missing += 1,
                Some("cache_expectation_missing") => cache_expectation_missing += 1,
                Some(_) => cache_signal_invalid += 1,
                None => {}
            }
        }
        let verify_required_rows = class_rows
            .iter()
            .filter(|row| row.verify_required == Some(true))
            .count();
        let mut verify_failures = 0usize;
        let mut verify_missing_required = 0usize;
        let mut verify_signal_invalid = 0usize;
        for row in &class_rows {
            match verify_problem(row) {
                Some("verify_failed") => verify_failures += 1,
                Some("verify_missing_required") => verify_missing_required += 1,
                Some("verify_required_missing" | "verify_unexpected_result") => {
                    verify_signal_invalid += 1
                }
                _ => {}
            }
        }
        let unknown_schema_rows = class_rows
            .iter()
            .filter(|row| schema_problem(row).is_some())
            .count();
        let quiescent_timeouts: usize = class_rows
            .iter()
            .filter(|row| row.quiescence_timeout || !row.quiescent)
            .count();
        let completed_missing_ser: usize = class_rows
            .iter()
            .filter(|row| row.outcome == "completed" && row.ser_us.is_none())
            .count();
        let mut failure_reasons: Vec<String> = Vec::new();
        if tasks == 0 {
            failure_reasons.push("no_samples".into());
        }
        for (outcome, count) in &outcomes {
            if outcome != "completed" {
                failure_reasons.push(format!("outcome:{outcome}={count}"));
            }
        }
        if verify_failures > 0 {
            failure_reasons.push(format!("verify_failures={verify_failures}"));
        }
        if verify_missing_required > 0 {
            failure_reasons.push(format!("verify_missing_required={verify_missing_required}"));
        }
        if verify_signal_invalid > 0 {
            failure_reasons.push(format!("verify_signal_invalid={verify_signal_invalid}"));
        }
        if unknown_schema_rows > 0 {
            failure_reasons.push(format!("schema_unknown={unknown_schema_rows}"));
        }
        if quiescent_timeouts > 0 {
            failure_reasons.push(format!("quiescent_timeouts={quiescent_timeouts}"));
        }
        if cache_expected_mismatches > 0 {
            failure_reasons.push(format!(
                "cache_expected_mismatches={cache_expected_mismatches}"
            ));
        }
        if cache_expected_missing > 0 {
            failure_reasons.push(format!("cache_expected_missing={cache_expected_missing}"));
        }
        if cache_expectation_missing > 0 {
            failure_reasons.push(format!(
                "cache_expectation_missing={cache_expectation_missing}"
            ));
        }
        if cache_signal_invalid > 0 {
            failure_reasons.push(format!("cache_signal_invalid={cache_signal_invalid}"));
        }
        if local_finish_us.n < tasks {
            failure_reasons.push(format!(
                "missing_local_finish={}",
                tasks - local_finish_us.n
            ));
        }
        if completed_missing_ser > 0 {
            failure_reasons.push(format!("completed_missing_ser={completed_missing_ser}"));
        }
        let failed = !failure_reasons.is_empty();
        let total_lookups = cache_hits.saturating_add(cache_misses);
        classes.insert(
            name,
            ClassSummary {
                tasks,
                completed,
                non_completed,
                outcomes,
                coverage,
                local_finish_us,
                ser_us,
                quiescent_us,
                prep_us,
                prep_inclusive_finish_us,
                iteration_cycle_us,
                first_token_us,
                first_action_us,
                ttfa_us,
                opportunity_ttfa_us,
                pair_complete_us,
                pair_arrival_offset_us,
                cache_hits,
                cache_misses,
                cache_inserts,
                cache_evictions,
                cache_hit_rate: (total_lookups > 0)
                    .then(|| cache_hits as f64 / total_lookups as f64),
                cache_expected_mismatches,
                cache_expected_checked,
                cache_expected_missing,
                cache_expectation_missing,
                cache_signal_invalid,
                cache_expectation_counts,
                verify_required_rows,
                verify_failures,
                verify_missing_required,
                verify_signal_invalid,
                unknown_schema_rows,
                quiescent_timeouts,
                completed_missing_ser,
                failed,
                failure_reasons,
            },
        );
    }
    let mut iterations: Vec<usize> = rows.iter().map(|row| row.iteration).collect();
    iterations.sort_unstable();
    iterations.dedup();
    let mut run_failure_reasons: Vec<String> = Vec::new();
    if rows.is_empty() {
        run_failure_reasons.push("no_samples".into());
    }
    let configs: std::collections::BTreeSet<&str> =
        rows.iter().map(|row| row.config.as_str()).collect();
    if configs.len() > 1 {
        run_failure_reasons.push(format!("mixed_configs={}", configs.len()));
    }
    let observer_modes: Vec<String> = rows
        .iter()
        .map(|row| {
            row.observer_mode
                .clone()
                .unwrap_or_else(|| "legacy_unknown".into())
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if observer_modes.len() > 1 {
        run_failure_reasons.push(format!("mixed_observer_modes={}", observer_modes.len()));
    }
    let backend_modes: Vec<String> = rows
        .iter()
        .map(|row| {
            row.backend_mode
                .clone()
                .unwrap_or_else(|| "legacy_unknown".into())
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if backend_modes.len() > 1 {
        run_failure_reasons.push(format!("mixed_backend_modes={}", backend_modes.len()));
    }
    let schemas: std::collections::BTreeSet<&str> =
        rows.iter().map(|row| row.schema.as_str()).collect();
    if schemas.len() > 1 {
        run_failure_reasons.push(format!("mixed_sample_schemas={}", schemas.len()));
    }
    for (name, class) in &classes {
        for reason in &class.failure_reasons {
            run_failure_reasons.push(format!("{name}: {reason}"));
        }
    }
    RunSummary {
        schema: SUMMARY_SCHEMA.into(),
        run_id: run_id.into(),
        config: config.into(),
        samples: rows.len(),
        iterations: iterations.len(),
        observer_modes,
        backend_modes,
        classes,
        failed: !run_failure_reasons.is_empty(),
        failure_reasons: run_failure_reasons,
    }
}

#[derive(Clone, Debug, Default, Serialize)]
struct Spread3 {
    min: Option<u64>,
    median: Option<f64>,
    max: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct MetricSpread {
    p50: Spread3,
    p95: Spread3,
    p99: Spread3,
    p99_9: Spread3,
}

#[derive(Clone, Debug, Default, Serialize)]
struct ClassSpread {
    local_finish_us: MetricSpread,
    ser_us: MetricSpread,
    quiescent_us: MetricSpread,
}

fn spread3(values: &[u64]) -> Spread3 {
    if values.is_empty() {
        return Spread3::default();
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let median = if n % 2 == 1 {
        sorted[n / 2] as f64
    } else {
        (sorted[n / 2 - 1] as f64 + sorted[n / 2] as f64) / 2.0
    };
    Spread3 {
        min: sorted.first().copied(),
        median: Some(median),
        max: sorted.last().copied(),
    }
}

fn metric_spread(runs: &[RunSummary], class: &str, metric: &str) -> MetricSpread {
    let pick = |run: &RunSummary, quantile: &str| -> Option<u64> {
        let class = run.classes.get(class)?;
        let quantiles = match metric {
            "local_finish_us" => &class.local_finish_us,
            "ser_us" => &class.ser_us,
            _ => &class.quiescent_us,
        };
        match quantile {
            "p50" => quantiles.p50,
            "p95" => quantiles.p95,
            "p99" => quantiles.p99,
            _ => quantiles.p99_9,
        }
    };
    let spread = |quantile: &str| -> Spread3 {
        let values: Vec<u64> = runs.iter().filter_map(|run| pick(run, quantile)).collect();
        spread3(&values)
    };
    MetricSpread {
        p50: spread("p50"),
        p95: spread("p95"),
        p99: spread("p99"),
        p99_9: spread("p99_9"),
    }
}

fn run_spread(runs: &[RunSummary]) -> BTreeMap<String, ClassSpread> {
    let mut classes = std::collections::BTreeSet::new();
    for run in runs {
        for name in run.classes.keys() {
            classes.insert(name.clone());
        }
    }
    let mut out = BTreeMap::new();
    for name in classes {
        out.insert(
            name.clone(),
            ClassSpread {
                local_finish_us: metric_spread(runs, &name, "local_finish_us"),
                ser_us: metric_spread(runs, &name, "ser_us"),
                quiescent_us: metric_spread(runs, &name, "quiescent_us"),
            },
        );
    }
    out
}

fn read_samples(files: &[PathBuf]) -> Result<(Vec<Sample>, Vec<usize>), String> {
    let mut rows = Vec::new();
    let mut counts = Vec::with_capacity(files.len());
    for path in files {
        let file = File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
        let mut count = 0usize;
        for (index, line) in BufReader::new(file).lines().enumerate() {
            let line =
                line.map_err(|error| format!("{}:{}: {error}", path.display(), index + 1))?;
            if line.trim().is_empty() {
                continue;
            }
            let row: Sample = serde_json::from_str(&line).map_err(|error| {
                format!(
                    "{}:{}: invalid sample JSON: {error}",
                    path.display(),
                    index + 1
                )
            })?;
            rows.push(row);
            count += 1;
        }
        counts.push(count);
    }
    Ok((rows, counts))
}

#[derive(Clone, Debug, Serialize)]
struct OfflineSummary {
    schema: String,
    files: Vec<String>,
    runs: Vec<RunSummary>,
    pooled: RunSummary,
    run_spread: BTreeMap<String, ClassSpread>,
    empty_files: Vec<String>,
    failed: bool,
    failure_reasons: Vec<String>,
}

/// v4 metadata is not optional interpretation: a row without backend_mode,
/// observer_mode, delta scopes, leg facts or an explicit pair owner must not
/// silently fall back to legacy_unknown. Missing, invalid and
/// ownership-inconsistent values become run failures here.
fn v4_metadata_problems(v4_rows: &[&Sample]) -> Vec<String> {
    let paired_config = |row: &Sample| matches!(row.config.as_str(), "T5-hit" | "T5-miss");
    let round_finished_outcome = |outcome: &str| {
        matches!(
            outcome,
            "completed"
                | "kernel_stale"
                | "kernel_stopped"
                | "kernel_schedule_grace"
                | "kernel_not_continued"
                | "kernel_outcome_missing"
        )
    };
    let mut missing_backend_mode = 0usize;
    let mut invalid_backend_mode = 0usize;
    let mut missing_observer_mode = 0usize;
    let mut invalid_observer_mode = 0usize;
    let mut missing_cache_scope = 0usize;
    let mut invalid_cache_scope = 0usize;
    let mut missing_transport_scope = 0usize;
    let mut invalid_transport_scope = 0usize;
    let mut missing_leg_fields = 0usize;
    let mut invalid_leg_fields = 0usize;
    let mut missing_pair_owner = 0usize;
    let mut invalid_pair_owner = 0usize;
    for row in v4_rows {
        match row.backend_mode.as_deref() {
            Some("done" | "text" | "action" | "fail") => {}
            Some(_) => invalid_backend_mode += 1,
            None => missing_backend_mode += 1,
        }
        match row.observer_mode.as_deref() {
            Some("lean" | "full") => {}
            Some(_) => invalid_observer_mode += 1,
            None => missing_observer_mode += 1,
        }
        match row.cache_delta_scope.as_deref() {
            Some("leg") => {}
            Some(_) => invalid_cache_scope += 1,
            None => missing_cache_scope += 1,
        }
        match row.transport_delta_scope.as_deref() {
            Some("iteration") => {}
            Some(_) => invalid_transport_scope += 1,
            None => missing_transport_scope += 1,
        }
        match row.leg_requests {
            Some(count) if count == row.open_count => {}
            Some(_) => invalid_leg_fields += 1,
            None => missing_leg_fields += 1,
        }
        match row.leg_finished {
            Some(finished) if finished == round_finished_outcome(&row.outcome) => {}
            Some(_) => invalid_leg_fields += 1,
            None => missing_leg_fields += 1,
        }
        let has_pair_fields = row.pair_complete_us.is_some()
            || row.pair_arrival_offset_us.is_some()
            || row.pair_arrival_planned_offset_us.is_some();
        match row.pair_metrics_owner.as_deref() {
            Some("primary") if paired_config(row) && row.class != "light" => {}
            Some("light") if paired_config(row) && row.class == "light" && !has_pair_fields => {}
            Some("none") if !paired_config(row) && !has_pair_fields => {}
            Some("primary" | "light" | "none") => invalid_pair_owner += 1,
            Some(_) => invalid_pair_owner += 1,
            None => missing_pair_owner += 1,
        }
    }
    let mut problems = Vec::new();
    for (label, count) in [
        ("missing_backend_mode", missing_backend_mode),
        ("invalid_backend_mode", invalid_backend_mode),
        ("missing_observer_mode", missing_observer_mode),
        ("invalid_observer_mode", invalid_observer_mode),
        ("missing_cache_delta_scope", missing_cache_scope),
        ("invalid_cache_delta_scope", invalid_cache_scope),
        ("missing_transport_delta_scope", missing_transport_scope),
        ("invalid_transport_delta_scope", invalid_transport_scope),
        ("missing_leg_fields", missing_leg_fields),
        ("invalid_leg_fields", invalid_leg_fields),
        ("missing_pair_metrics_owner", missing_pair_owner),
        ("invalid_pair_metrics_owner", invalid_pair_owner),
    ] {
        if count > 0 {
            problems.push(format!("{label}={count}"));
        }
    }
    problems
}

/// v3/v4 raw state the full expected row count and each row's ordinal; v4
/// additionally requires the interpretation metadata checked above. Offline
/// rejects truncated, duplicated or metadata-stripped members rather than
/// treating the observed rows as the denominator. v1/v2 raw predates these
/// fields and is not retroactively judged by them (their docs say legacy).
fn run_completeness_problems(rows: &[Sample]) -> Vec<String> {
    let mut problems = Vec::new();
    let complete_rows: Vec<&Sample> = rows
        .iter()
        .filter(|row| completeness_schema(&row.schema))
        .collect();
    if complete_rows.is_empty() {
        return problems;
    }
    let mut expected_values = std::collections::BTreeSet::new();
    let mut ordinals = std::collections::BTreeSet::new();
    let mut missing_metadata = 0usize;
    for row in &complete_rows {
        match (row.run_rows_expected, row.run_row_ordinal) {
            (Some(expected), Some(ordinal)) => {
                expected_values.insert(expected);
                ordinals.insert(ordinal);
            }
            _ => missing_metadata += 1,
        }
    }
    if missing_metadata > 0 {
        problems.push(format!(
            "run_completeness_metadata_missing={missing_metadata}"
        ));
    }
    if expected_values.len() > 1 {
        problems.push(format!(
            "inconsistent_rows_expected={}",
            expected_values.len()
        ));
    }
    let observed = complete_rows.len() as u64;
    if let Some(expected) = expected_values.into_iter().next()
        && expected != observed
    {
        problems.push(format!(
            "incomplete_run_rows={observed}_of_{expected}_expected"
        ));
    }
    if !ordinals.is_empty()
        && (ordinals.len() as u64 != observed
            || ordinals.first().copied() != Some(0)
            || ordinals.last().copied() != observed.checked_sub(1))
    {
        problems.push(format!(
            "row_ordinals_invalid=unique_{}_of_{observed}",
            ordinals.len()
        ));
    }
    let v4_rows: Vec<&Sample> = complete_rows
        .iter()
        .copied()
        .filter(|row| row.schema == SAMPLE_SCHEMA)
        .collect();
    if !v4_rows.is_empty() {
        problems.extend(v4_metadata_problems(&v4_rows));
    }
    problems
}

fn summarize_files(files: &[PathBuf]) -> Result<OfflineSummary, String> {
    let (rows, file_counts) = read_samples(files)?;
    let mut failure_reasons: Vec<String> = Vec::new();
    let mut empty_files: Vec<String> = Vec::new();
    for (path, count) in files.iter().zip(file_counts) {
        if count == 0 {
            let label = path.display().to_string();
            failure_reasons.push(format!("empty_raw_file:{label}"));
            empty_files.push(label);
        }
    }
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<Sample>> = HashMap::new();
    for row in rows {
        if !groups.contains_key(&row.run_id) {
            order.push(row.run_id.clone());
        }
        groups.entry(row.run_id.clone()).or_default().push(row);
    }
    let mut runs = Vec::new();
    for run_id in &order {
        let group = &groups[run_id];
        let config = group
            .first()
            .map(|row| row.config.clone())
            .unwrap_or_default();
        let mut summary = summarize_run(group, run_id, &config);
        let completeness = run_completeness_problems(group);
        summary.failed |= !completeness.is_empty();
        summary.failure_reasons.extend(completeness);
        runs.push(summary);
    }
    if runs.is_empty() {
        failure_reasons.push("no_runs".into());
    }
    for run in &runs {
        for reason in &run.failure_reasons {
            failure_reasons.push(format!("run[{}]: {reason}", run.run_id));
        }
    }
    let mut pooled_rows = Vec::new();
    for run_id in &order {
        pooled_rows.extend(groups[run_id].iter().cloned());
    }
    let pooled = summarize_run(&pooled_rows, "pooled", "all");
    // The pooled view spans files/runs on purpose. Its own failure state
    // (mixed configs, mixed observer modes with different instruments, ...)
    // must be visible at top level: a run can pass while the pool is invalid.
    for reason in &pooled.failure_reasons {
        failure_reasons.push(format!("pooled: {reason}"));
    }
    let spread = run_spread(&runs);
    let failed = !failure_reasons.is_empty();
    Ok(OfflineSummary {
        schema: OFFLINE_SUMMARY_SCHEMA.into(),
        files: files
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        runs,
        pooled,
        run_spread: spread,
        empty_files,
        failed,
        failure_reasons,
    })
}

// ---- run orchestration ----

fn env_snapshot() -> Value {
    let mut map = serde_json::Map::new();
    for name in [
        "COMPUTERNAME",
        "PROCESSOR_IDENTIFIER",
        "PROCESSOR_ARCHITECTURE",
        "NUMBER_OF_PROCESSORS",
        "OS",
        "CARGO_TARGET_DIR",
        "RUSTFLAGS",
        "RUSTUP_TOOLCHAIN",
        "GPERF_GIT_SHA",
    ] {
        if let Ok(value) = std::env::var(name) {
            map.insert(name.to_owned(), Value::String(value));
        }
    }
    Value::Object(map)
}

fn git_output(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn transport_stats_json(stats: &hyperreactor_kernel::transport::TransportStats) -> Value {
    json!({
        "requests": stats.requests,
        "completed": stats.completed,
        "failed": stats.failed,
        "cancelled": stats.cancelled,
        "lanes_created": stats.lanes_created,
        "lanes_reused": stats.lanes_reused,
        "lanes_discarded": stats.lanes_discarded,
        "cache_hits": stats.cache_hits,
        "cache_misses": stats.cache_misses,
        "cache_inserts": stats.cache_inserts,
        "cache_evictions": stats.cache_evictions,
        "in_flight": stats.in_flight,
        "lanes_busy": stats.lanes_busy,
    })
}

fn exit_code_for_rows(rows: &[Sample]) -> i32 {
    if rows.is_empty() || rows.iter().any(row_is_failure) {
        1
    } else {
        0
    }
}

fn run_pilot(opts: &Options) -> Result<i32, String> {
    let config = opts.config;
    let warmup = opts.warmup.unwrap_or_else(|| config.default_warmup());
    let images = config.images();
    let paired = config.paired();
    let observer_mode = opts.resolved_observer_mode();
    if observer_mode == ObserverMode::Lean && (opts.events.is_some() || opts.stage_probe.is_some())
    {
        return Err("--events/--stage-probe require --observer-mode full".into());
    }
    let timeout = Duration::from_millis(opts.timeout_ms);
    let created_at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let run_id = opts.run_id.clone().unwrap_or_else(|| {
        format!(
            "{}-{}-{}",
            config.label(),
            created_at_unix_ms,
            std::process::id()
        )
    });
    let git_sha = std::env::var("GPERF_GIT_SHA")
        .ok()
        .or_else(|| git_output(&["rev-parse", "HEAD"]));
    let git_dirty = git_output(&["status", "--porcelain"]).map(|text| !text.is_empty());
    let proc_start = proc_sample();
    let probe = Probe::new(true);
    let fixture_prepare_started = probe.now_us();

    let prepared = perf::prepared_images(images, 1280, 720, 90);
    let expected_urls: Arc<Vec<String>> =
        Arc::new(prepared.iter().map(|image| image.url.clone()).collect());
    let expected_min_body: usize = expected_urls.iter().map(String::len).sum();
    let fixture_prepare_us = probe.now_us().saturating_sub(fixture_prepare_started);
    let host_setup_started = probe.now_us();
    let primary_marker = format!("gperf:{}:{}", config.label(), config.primary_class());
    let primary_text = if images > 0 {
        format!("{primary_marker}: look at the screen")
    } else {
        format!("{primary_marker}: ping")
    };
    let light_marker = paired.then(|| format!("gperf:{}:light", config.label()));
    let light_text = light_marker
        .as_ref()
        .map(|marker| format!("{marker}: ping"));
    let recorder = Arc::new(RecorderSpec {
        probe: probe.clone(),
        primary_marker,
        primary_class: config.primary_class(),
        light_marker,
        expected_urls,
        expected_min_body,
        verify: opts.verify,
        opens: Mutex::new(Vec::new()),
        fallback_scans: AtomicU64::new(0),
        dump_dir: std::env::var_os("GPERF_DUMP_DIR").map(PathBuf::from),
        response: opts.backend_mode.sse(),
    });

    let provider = ProviderConfig {
        name: "probe".to_owned(),
        endpoint: "record-only".to_owned(),
        ..ProviderConfig::deepseek_official()
    };
    let factory_recorder = recorder.clone();
    let http = HttpTransport::with_backend(
        provider.clone(),
        "offline",
        Arc::new(move || {
            Box::new(Recorder {
                spec: factory_recorder.clone(),
            })
        }),
    );
    let bus_capacity = opts.bus_capacity.unwrap_or_else(|| {
        ((opts.count + warmup).saturating_mul(64))
            .saturating_add(8192)
            .max(65536)
    });
    let bus = EventBus::new(bus_capacity);
    let mut deps = HostDeps::new(Arc::new(TimedDevice::recording(probe.clone())));
    deps.clock = Arc::new(Timer(probe.clone()));
    deps.bus = bus.clone();
    let http_model: Arc<dyn ModelTransport + Send + Sync> = Arc::new(http.clone());
    deps.model = Some(if opts.router {
        Arc::new(ModelRouter::new(vec![ModelRoute::new(
            provider,
            ModelCapabilities::legacy(),
            http_model,
        )]))
    } else {
        http_model
    });
    let mut host_config = HostConfig::default();
    host_config.concurrency.slots = 4;
    host_config.tools.enabled = false;
    let mut host = Host::try_new(host_config, deps)
        .map_err(|error| format!("host startup failed: {error}"))?;
    let stop = host.stop_handle();
    let observer = Arc::new(Observer::new(probe.clone(), stop.clone(), observer_mode));
    let observer_callback = observer.clone();
    bus.add_observer(EventObserver::new(move |event| {
        observer_callback.on_event(event)
    }));

    let initial = Instant::now() + Duration::from_secs(15);
    let (scene_ok, _) = pump_until(&mut host, &probe, &stop, initial, None, |host| {
        host.scene().observed
    });
    if !scene_ok {
        return Err("host scene did not become observed within 15 s".into());
    }

    let feeds = if images > 0 {
        vec![perf::latest_feed(0)]
    } else {
        Vec::new()
    };
    let mut heavy = perf::model_trigger(
        None,
        "bench",
        Protocol::Functions,
        "bench-model",
        feeds,
        1,
        &primary_text,
    );
    heavy.inference.provider = Some("probe".into());
    if opts.backend_mode == BackendMode::Action {
        // "click" is element-bound and this fixture has no scene element;
        // "move" is a pointer op that still dispatches a real effect.
        heavy.input.tools.tail = vec!["move".into()];
    }
    let heavy_handle = host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(heavy),
            probe.now_us(),
        )
        .map_err(|error| format!("register primary trigger: {error:?}"))?;
    let light_handle = if let Some(text) = &light_text {
        let mut light = perf::model_trigger(
            None,
            "light",
            Protocol::Functions,
            "bench-model",
            Vec::new(),
            1,
            text,
        );
        light.inference.provider = Some("probe".into());
        if opts.backend_mode == BackendMode::Action {
            light.input.tools.tail = vec!["move".into()];
        }
        Some(
            host.register(
                1,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(light),
                probe.now_us(),
            )
            .map_err(|error| format!("register light trigger: {error:?}"))?,
        )
    } else {
        None
    };
    if images > 0 && !config.force_miss() {
        host.stage_for_live(perf::staged_block(prepared.clone(), probe.now_us()));
    }
    let host_setup_us = probe.now_us().saturating_sub(host_setup_started);

    let mut bench = Bench {
        h: host,
        p: probe.clone(),
        stop,
        observer: observer.clone(),
        recorder: recorder.clone(),
        http: http.clone(),
        bus: bus.clone(),
        heavy: heavy_handle,
        light: light_handle,
        config,
        prepared,
        run_id: run_id.clone(),
        timeout,
        frozen_now_us: opts.freeze_host_clock.then_some(1_000_000_000),
        observer_mode,
        backend_mode: opts.backend_mode,
        pair_arrival_offset_us: opts.pair_arrival_offset_us,
    };

    let mut warmup_hits = 0u64;
    let mut warmup_misses = 0u64;
    let mut warmup_evictions = 0u64;
    let mut warmup_ok = 0usize;
    for iteration in 0..warmup {
        let result = bench.execute_iteration(iteration, "warmup");
        let all_completed = result
            .samples
            .iter()
            .all(|sample| sample.outcome == "completed");
        let primary = result
            .samples
            .iter()
            .find(|sample| sample.class == config.primary_class());
        let cache_note = primary.and_then(|sample| {
            if config.images() > 0 {
                Some((
                    sample.cache_hits_delta,
                    sample.cache_misses_delta,
                    sample.cache_expected_ok,
                ))
            } else {
                None
            }
        });
        if !all_completed || result.stop_run {
            return Err(format!(
                "warmup iteration {iteration} failed: {:?}; {:?}",
                result
                    .samples
                    .iter()
                    .map(|s| (s.class.as_str(), s.outcome.as_str(), s.reason.as_deref()))
                    .collect::<Vec<_>>(),
                result.error
            ));
        }
        if let Some((hits, misses, expected)) = cache_note {
            warmup_hits += hits;
            warmup_misses += misses;
            if config.expects_miss() && expected != Some(true) {
                return Err(format!(
                    "warmup iteration {iteration} did not confirm a forced cache miss (hits={hits} misses={misses} expected={expected:?})"
                ));
            }
            for sample in &result.samples {
                warmup_evictions += sample.cache_evictions_delta;
            }
        }
        warmup_ok += 1;
    }
    let warmup_hit_confirmed = config.expects_hit() && warmup_hits > 0;

    let raw_file = File::create(&opts.raw)
        .map_err(|error| format!("create raw {}: {error}", opts.raw.display()))?;
    let mut raw_writer = BufWriter::new(raw_file);
    let mut measured_rows: Vec<Sample> = Vec::new();
    let mut harness_abort: Option<String> = None;
    let mut stage_rows: Vec<StageProbeRow> = Vec::new();
    let rows_expected = opts.count.saturating_mul(if paired { 2 } else { 1 });
    for iteration in 0..opts.count {
        let event_cursor = bench.observer.event_log_len();
        let result = bench.execute_iteration(iteration, "measured");
        for sample in &result.samples {
            let mut sample = sample.clone();
            sample.run_rows_expected = Some(rows_expected as u64);
            sample.run_row_ordinal = Some(measured_rows.len() as u64);
            measured_rows.push(sample.clone());
            serde_json::to_writer(&mut raw_writer, &sample)
                .map_err(|error| format!("write raw JSONL: {error}"))?;
            raw_writer
                .write_all(b"\n")
                .map_err(|error| format!("write raw JSONL: {error}"))?;
        }
        raw_writer
            .flush()
            .map_err(|error| format!("flush raw JSONL: {error}"))?;
        if opts.stage_probe.is_some()
            && let Some(primary) = result
                .samples
                .iter()
                .find(|sample| sample.class == config.primary_class())
        {
            let started_heavy = primary.started_us;
            let started_light = result
                .samples
                .iter()
                .find(|sample| sample.class == "light")
                .map(|sample| sample.started_us);
            let events = bench.observer.events_since(event_cursor);
            let stages = events
                .iter()
                .map(|event| StageStamp {
                    seq: event.seq,
                    kind: event.kind.clone(),
                    real_us: event.real_us,
                    rel_heavy_us: event.real_us as i64 - started_heavy as i64,
                    rel_light_us: started_light.map(|light| event.real_us as i64 - light as i64),
                    trigger: event.trigger.clone(),
                    round: event.round,
                    outcome: event.outcome.clone(),
                })
                .collect();
            stage_rows.push(StageProbeRow {
                schema: "gperf-stage-probe-v1".into(),
                run_id: run_id.clone(),
                config: config.label().into(),
                iteration,
                phase: "measured".into(),
                prep_started_us: primary.prep_started_us,
                started_heavy_us: started_heavy,
                started_light_us: started_light,
                quiescent_at_us: primary.quiescent_at_us,
                stages,
            });
        }
        if result.stop_run {
            harness_abort = result.error;
            break;
        }
    }
    raw_writer
        .flush()
        .map_err(|error| format!("flush raw JSONL: {error}"))?;
    drop(raw_writer);

    // Diagnostic stage probe: buffered rows are written after the measured
    // loop, so file I/O never sits inside a timed interval.
    let mut stage_probe_rows_written = 0usize;
    if let Some(path) = &opts.stage_probe {
        let file = File::create(path)
            .map_err(|error| format!("create stage probe {}: {error}", path.display()))?;
        let mut writer = BufWriter::new(file);
        for row in &stage_rows {
            serde_json::to_writer(&mut writer, row)
                .map_err(|error| format!("write stage probe: {error}"))?;
            writer
                .write_all(b"\n")
                .map_err(|error| format!("write stage probe: {error}"))?;
        }
        writer
            .flush()
            .map_err(|error| format!("flush stage probe: {error}"))?;
        stage_probe_rows_written = stage_rows.len();
    }

    // Shutdown and drop are measured separately from every task sample.
    let shutdown_start = Instant::now();
    bench.h.shutdown();
    let shutdown_call_us = shutdown_start.elapsed().as_micros() as u64;
    let drop_start = Instant::now();
    drop(bench.h);
    let host_drop_us = drop_start.elapsed().as_micros() as u64;
    let run_wall_us = bench.p.now_us();
    let proc_end = proc_sample();
    let http_drop_start = Instant::now();
    let http_final_stats = bench.http.stats();
    drop(bench.http);
    let transport_drop_us = http_drop_start.elapsed().as_micros() as u64;
    let bus_stats = bench.bus.stats();
    let observer_event_log_records = bench.observer.event_log_len();
    // Lean has no per-event counter/atomic on purpose; only full can report how
    // many events were seen. Lean reports null here, not a made-up zero/count.
    let observer_events: Option<u64> =
        (observer_mode == ObserverMode::Full).then_some(observer_event_log_records as u64);
    let fallback_scans = bench.recorder.fallback_scans.load(Ordering::Relaxed);

    if let Some(events_path) = &opts.events {
        let file = File::create(events_path)
            .map_err(|error| format!("create events {}: {error}", events_path.display()))?;
        let mut writer = BufWriter::new(file);
        for event in bench.observer.all_events() {
            serde_json::to_writer(&mut writer, &event)
                .map_err(|error| format!("write events: {error}"))?;
            writer
                .write_all(b"\n")
                .map_err(|error| format!("write events: {error}"))?;
        }
        writer
            .flush()
            .map_err(|error| format!("flush events: {error}"))?;
    }

    let row_count_ok = measured_rows.len() == rows_expected;
    let mut exit_code = exit_code_for_rows(&measured_rows);
    if !row_count_ok || harness_abort.is_some() {
        exit_code = 1;
    }
    let rows_failed = measured_rows
        .iter()
        .filter(|row| row_is_failure(row))
        .count();
    let first_action_present = measured_rows
        .iter()
        .filter(|row| row.first_action_us.is_some())
        .count();
    let ttfa_present = measured_rows
        .iter()
        .filter(|row| row.ttfa_us.is_some())
        .count();
    let meta = json!({
        "schema": META_SCHEMA,
        "run_id": run_id,
        "config": config.label(),
        "created_at_unix_ms": created_at_unix_ms,
        "argv": std::env::args_os().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "count_requested": opts.count,
        "count_measured": measured_rows.iter().filter(|row| row.class == config.primary_class()).count(),
        "warmup_iterations": warmup,
        "warmup_completed": warmup_ok,
        "warmup_hit_confirmed": warmup_hit_confirmed,
        "warmup_primary_cache_hits": warmup_hits,
        "warmup_primary_cache_misses": warmup_misses,
        "warmup_cache_evictions_sum": warmup_evictions,
        "router": opts.router,
        "verify": opts.verify,
        "backend_mode": opts.backend_mode.as_str(),
        "freeze_host_clock": opts.freeze_host_clock,
        "observer_mode": observer_mode.as_str(),
        "observer_mode_requested": opts.observer_mode.as_str(),
        "fixture_prepare_us": fixture_prepare_us,
        "host_setup_us": host_setup_us,
        "hot_arm_eligible": opts.freeze_host_clock && config.expects_hit() && warmup_hit_confirmed,
        "stage_probe": opts.stage_probe.as_ref().map(|path| path.display().to_string()),
        "stage_probe_rows": stage_probe_rows_written,
        "pair_arrival_offset_us": opts.pair_arrival_offset_us,
        "pair_metrics_owner": "primary",
        "rows_expected": rows_expected,
        "rows_measured": measured_rows.len(),
        "row_count_ok": row_count_ok,
        "rows_failed": rows_failed,
        "exit_code": exit_code,
        "first_action_present": first_action_present,
        "ttfa_present": ttfa_present,
        "git_sha": git_sha,
        "git_dirty": git_dirty,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "family": std::env::consts::FAMILY,
        "available_parallelism": std::thread::available_parallelism().map(|n| n.get()).ok(),
        "env": env_snapshot(),
        "bus_capacity": bus_capacity,
        "bus": {
            "dropped": bus_stats.dropped,
            "retained": bus_stats.retained,
            "emitted": bus_stats.emitted,
            "latest_seq": bus_stats.latest_seq,
            "capacity": bus_stats.capacity,
        },
        "observed_events": observer_events,
        "observer_event_log_records": observer_event_log_records,
        "recorder_fallback_full_scans": fallback_scans,
        "raw": opts.raw.display().to_string(),
        "shutdown_call_us": shutdown_call_us,
        "host_drop_us": host_drop_us,
        "transport_drop_us": transport_drop_us,
        "run_wall_us": run_wall_us,
        "proc_start": proc_start,
        "proc_end": proc_end,
        "proc_delta": proc_delta_json(&proc_start, &proc_end),
        "transport_final": transport_stats_json(&http_final_stats),
        "harness_abort": harness_abort,
        "quiescence_timeouts": measured_rows
            .iter()
            .filter(|row| row.quiescence_timeout || !row.quiescent)
            .count(),
        "notes": [
            "Primary metric is T_local_finish = observer real timestamp at round.finished/round.aborted event minus the real time just before that leg Host::deliver call (includes serialization and completion to terminal, includes whatever observer mode does inside that interval).",
            "T_ser is Recorder.open real time minus the same start; it covers worker dispatch, admission/lane wait, cache lookup/encode and body handoff, not model or network.",
            "T_quiescent is the first observed real time with empty Host rounds, zero bridge outstanding requests, transport in_flight=0 and lanes_busy=0, and archive writes ready; it is observed after the terminal event by direct HttpTransport::wait_quiescent + ArchiveHost::await_writes calls and host steps, with one shared safety deadline.",
            "Quiescence waiting never sleeps for a fixed interval. durations are recorded in quiescence_waits (transport_idle_us, archive_visible_us, host_stop_us, calls, sequence); a deadline expiry records quiescent=false/quiescence_timeout=true, keeps the sample, and makes the process exit 1.",
            "Waiting for the terminal event uses the host StopHandle notification with the same shared deadline; fixed sleep is not part of any task timestamp.",
            "prep_us = started_us - prep_started_us covers per-iteration force_miss staging, open-counter reset and stat snapshots; prep_inclusive_finish_us explicitly includes prep through terminal and iteration_cycle_us covers prep through quiescence. One-time run costs are in meta fixture_prepare_us and host_setup_us; run_wall_us covers Probe creation through Host drop. T5 pair_arrival_offset_us = light.started-heavy.started, pair_arrival_planned_offset_us is the requested bounded minimum (<=1s and <=timeout), pair_complete_us is first arrival to both terminals. Pair metrics are stored once on the primary/heavy row (v4 pair_metrics_owner=primary for paired primary, light for paired light, none for unpaired); light rows are null, so n counts unique pairs, and the summary also ignores legacy v2 light-class copies. T5 remains a synchronous closed-loop sequential pair; the planned offset is only a busy-wait lower bound (actual >= planned) and is not natural simultaneous arrival or open-loop load.",
            "first_token_us/first_action_us are observer real timestamps of round.first_token/round.first_action minus the leg start. ttfa_us/opportunity_ttfa_us come from round.timeline kernel host-clock anchors and only when the host clock is not frozen and a first action exists. Missing stamps stay null and are never inferred. backend_mode done has no tokens/action (first_token/action/ttfa all null); backend_mode text emits tokens; backend_mode action emits a non-element-bound move pointer tool call then completion (click is element-bound and this fixture has no scene element) for local first_action/ttfa positive-path diagnostics; backend_mode fail emits response.failed and is expected to exit 1: on zero/default-zero-warmup configs it writes round.aborted raw rows, while T1/T5-hit default warmup 16 aborts during warmup before raw creation (exit 1, no raw rows). backend_mode is persisted on every v4 row; offline rejects mixed_backend_modes and missing/invalid v4 backend_mode. These are local scripted harness measures, never Provider TTFA.",
            "observer_mode lean is a reduced observer, NOT observer-off and not product-only latency: there is no per-event atomic/counter, no EventLog and no allocation/clock/lock for events that do not feed raw fields, but the synchronous EventObserver callback still runs for every event, and round start/commit/first-token/first-action/round.timeline/terminal events still read the Probe clock and lock a small map. That overhead is inside T_local_finish. full records EventLog for every event for --events/--stage-probe. Meta observed_events is null for lean because it is not counted without per-event work; observer_event_log_records is 0 for lean. Lean and full are different instruments; never mix them in one comparison or pool. --stage-probe is harness-observable EventObserver stage stamps, not internal kernel-function probes.",
            "Summary/exit failed and failure_reasons cover any non-completed outcome (aborted/deliver_refused/timeout/unfinished, and kernel_stale/kernel_stopped/kernel_schedule_grace/kernel_not_continued/kernel_outcome_missing when round.finished did not report Continued), unknown schemas (schema_unknown), missing/invalid v4 metadata (backend_mode/observer_mode/delta scopes/leg facts/pair owner), verify failure/missing/invalid signals, quiescent timeout, missing local_finish, completed row missing ser, strict cache expectation mismatch or missing signal, unknown/missing cache expectations, and empty raw files / mixed configs, observer modes, backend modes or sample schemas in a run or pool. v3/v4 require verify_required and cache_expectation; v1 legacy raw is exempt from missing-signal fail-closed and only explicit verify_ok=false / present strict expectation mismatches fail. Metric coverage records present/missing per class and quantile n is the metric denominator, not tasks. Failed rows stay in raw and denominator.",
            "v4 raw delta/interpretation metadata: cache_*_delta are per leg (light/ineligible rows are zero; cache_delta_scope=leg); requests_delta/completed_delta/failed_delta/cancelled_delta are whole-iteration transport totals shared by paired rows (transport_delta_scope=iteration), so do not sum them across rows. leg_requests must equal open_count and leg_finished must match round.finished outcomes; v4 requires valid observer_mode, backend_mode, scopes and explicit pair_metrics_owner (primary paired non-light | light paired light with null pair fields | none unpaired with null pair fields). Missing/invalid values fail offline with missing_*/invalid_* reasons; v3 rows remain compatible without these v4-only requirements. transport_final and class cache sums use only cache-eligible rows. Every measured v3/v4 row carries run_rows_expected=count*legs and run_row_ordinal=0..n-1; offline per-run completeness requires both on every v3/v4 row, one consistent expected value, observed count==expected and exact ordinals, so truncated/duplicated/metadata-stripped v3/v4 raw cannot exit green. v1/v2 have no such fields and remain legacy.",
            "This is pilot/diagnostic data only: no GPU, no cloud, no network, no real model; it is not evidence that P99<1ms is met. Formal 5-process x 10k runs remain required.",
            "Classes come from trigger handle and a unique prompt marker, not body length. A marker outside the first 512 body bytes triggers a counted full-body scan (recorder_fallback_full_scans).",
        ],
    });
    if let Some(meta_path) = &opts.meta {
        let file = File::create(meta_path)
            .map_err(|error| format!("create meta {}: {error}", meta_path.display()))?;
        serde_json::to_writer_pretty(BufWriter::new(file), &meta)
            .map_err(|error| format!("write meta: {error}"))?;
    }

    let offline = summarize_files(std::slice::from_ref(&opts.raw))?;
    let offline_json = serde_json::to_value(&offline)
        .map_err(|error| format!("summary serialization: {error}"))?;
    let summary_json = json!({ "offline": offline_json, "meta": meta });
    if let Some(summary_path) = &opts.summary {
        let file = File::create(summary_path)
            .map_err(|error| format!("create summary {}: {error}", summary_path.display()))?;
        serde_json::to_writer_pretty(BufWriter::new(file), &summary_json)
            .map_err(|error| format!("write summary: {error}"))?;
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&summary_json).map_err(|error| error.to_string())?
        );
    }
    if let Some(reason) = &harness_abort {
        eprintln!("run stopped at harness timeout: {reason}");
    }
    Ok(exit_code)
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.is_empty()
        || (args.iter().any(|arg| arg == "--help" || arg == "-h")
            && !args.iter().any(|arg| arg == "--summarize"))
    {
        println!("{}", usage());
        return;
    }
    if args.first().is_some_and(|arg| arg == "--summarize") {
        let mut files = Vec::new();
        let mut out = None;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_os_str() {
                arg if arg == "--out" => {
                    i += 1;
                    match args.get(i) {
                        Some(path) => out = Some(PathBuf::from(path)),
                        None => {
                            eprintln!("missing value for --out");
                            std::process::exit(2);
                        }
                    }
                }
                other if other.as_encoded_bytes().starts_with(b"--") => {
                    eprintln!("unknown summarize argument: {}", other.to_string_lossy());
                    std::process::exit(2);
                }
                other => files.push(PathBuf::from(other)),
            }
            i += 1;
        }
        if files.is_empty() {
            eprintln!("--summarize needs at least one raw JSONL file");
            std::process::exit(2);
        }
        if let Err(error) = check_destinations(&[("--out", out.as_deref())], &files) {
            eprintln!("{error}");
            std::process::exit(2);
        }
        match summarize_files(&files) {
            Ok(summary) => {
                let text = serde_json::to_string_pretty(&summary)
                    .unwrap_or_else(|error| error.to_string());
                if let Some(path) = out {
                    if let Err(error) = std::fs::write(&path, text) {
                        eprintln!("write {}: {error}", path.display());
                        std::process::exit(1);
                    }
                } else {
                    println!("{text}");
                }
                if summary.failed {
                    std::process::exit(1);
                }
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(2);
            }
        }
        return;
    }
    let options = match parse_run(&args) {
        Ok(options) => options,
        Err(error) if error == "__HELP__" => {
            println!("{}", usage());
            return;
        }
        Err(error) => {
            eprintln!("{error}\n\n{}", usage());
            std::process::exit(2);
        }
    };
    match run_pilot(&options) {
        Ok(0) => {}
        Ok(_) => std::process::exit(1),
        Err(error) => {
            eprintln!("bench_gperf: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod harness_contract_tests {
    use super::*;

    fn clean_sample(class: &str, local_us: u64, ser_us: u64) -> Sample {
        let mut sample = Sample::default();
        sample.schema = SAMPLE_SCHEMA.into();
        sample.run_id = "run-1".into();
        sample.config = "T1".into();
        sample.phase = "measured".into();
        sample.iteration = 0;
        sample.task_id = format!("T1-000000-{class}");
        sample.class = class.into();
        sample.expected_images = if class == "light" { 0 } else { 8 };
        sample.cache_eligible = class != "light";
        sample.outcome = "completed".into();
        sample.started_us = 1_000;
        sample.finished_us = Some(1_000 + local_us);
        sample.local_finish_us = Some(local_us);
        sample.ser_us = Some(ser_us);
        sample.quiescent_at_us = Some(1_000 + local_us + 20);
        sample.quiescent_us = Some(local_us + 20);
        sample.quiescent = true;
        sample.prep_started_us = Some(990);
        sample.prep_us = Some(10);
        sample.prep_inclusive_finish_us = Some(local_us + 10);
        sample.iteration_cycle_us = Some(local_us + 30);
        sample.observer_mode = Some("lean".into());
        sample.cache_expectation = Some(if class == "light" {
            "ineligible".into()
        } else {
            "dynamic".into()
        });
        sample.verify_required = Some(false);
        sample.cache_delta_scope = Some("leg".into());
        sample.transport_delta_scope = Some("iteration".into());
        sample.open_count = 1;
        sample.leg_requests = Some(1);
        sample.leg_finished = Some(true);
        sample.pair_metrics_owner = Some("none".into());
        sample.run_rows_expected = Some(1);
        sample.run_row_ordinal = Some(0);
        sample.backend_mode = Some("done".into());
        sample
    }

    fn normalize_run_rows(rows: &mut [Sample]) {
        let expected = rows.len() as u64;
        for (ordinal, row) in rows.iter_mut().enumerate() {
            row.run_rows_expected = Some(expected);
            row.run_row_ordinal = Some(ordinal as u64);
        }
    }

    fn parse_cli(extra: &[&str]) -> Result<Options, String> {
        let mut values = vec!["--config", "T1", "--raw", "run.jsonl"];
        values.extend_from_slice(extra);
        parse_run(
            &values
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn exit_code_is_nonzero_for_every_failure_kind() {
        assert_eq!(exit_code_for_rows(&[clean_sample("heavy", 100, 50)]), 0);
        assert_eq!(exit_code_for_rows(&[]), 1);

        let mut aborted = clean_sample("heavy", 100, 50);
        aborted.outcome = "aborted".into();
        aborted.reason = Some("cancelled".into());
        assert_eq!(exit_code_for_rows(&[aborted]), 1);

        let mut refused = clean_sample("heavy", 100, 50);
        refused.outcome = "deliver_refused".into();
        refused.local_finish_us = None;
        refused.ser_us = None;
        assert_eq!(exit_code_for_rows(&[refused]), 1);

        for outcome in ["timeout", "unfinished"] {
            let mut row = clean_sample("heavy", 100, 50);
            row.outcome = outcome.into();
            assert_eq!(exit_code_for_rows(&[row]), 1, "{outcome}");
        }

        let mut unclean = clean_sample("heavy", 100, 50);
        unclean.quiescent = false;
        unclean.quiescence_timeout = true;
        assert_eq!(exit_code_for_rows(&[unclean]), 1);

        let mut missing_local = clean_sample("heavy", 100, 50);
        missing_local.local_finish_us = None;
        assert_eq!(exit_code_for_rows(&[missing_local]), 1);

        let mut missing_ser = clean_sample("heavy", 100, 50);
        missing_ser.ser_us = None;
        assert_eq!(exit_code_for_rows(&[missing_ser]), 1);

        let mut strict_miss = clean_sample("heavy", 100, 50);
        strict_miss.cache_expectation = Some("hit_required".into());
        strict_miss.cache_expected_ok = Some(false);
        assert_eq!(exit_code_for_rows(&[strict_miss]), 1);

        let mut dynamic = clean_sample("heavy", 100, 50);
        dynamic.cache_expectation = Some("dynamic".into());
        dynamic.cache_expected_ok = None;
        assert_eq!(exit_code_for_rows(&[dynamic]), 0);

        // v1 raw had no cache_expectation; its old cache_expected_ok=false was
        // only a hint for real-clock T1 and stays non-fatal here.
        let mut legacy_hint = clean_sample("heavy", 100, 50);
        legacy_hint.schema = SAMPLE_SCHEMA_V1.into();
        legacy_hint.cache_expectation = None;
        legacy_hint.verify_required = None;
        legacy_hint.cache_expected_ok = Some(false);
        assert_eq!(exit_code_for_rows(&[legacy_hint]), 0);
    }

    #[test]
    fn summary_exposes_metric_denominators_and_failures() {
        let mut second = clean_sample("heavy", 200, 60);
        second.task_id = "T1-000000-heavy-b".into();
        second.ser_us = None;
        let mut third = clean_sample("heavy", 300, 45);
        third.task_id = "T1-000000-heavy-c".into();
        third.outcome = "aborted".into();
        third.reason = Some("cancelled".into());
        let mut rows = vec![clean_sample("heavy", 100, 40), second, third];
        normalize_run_rows(&mut rows);
        let summary = summarize_run(&rows, "run-1", "T1");
        assert_eq!(summary.schema, SUMMARY_SCHEMA);
        assert!(summary.failed);
        assert_eq!(summary.samples, 3);
        assert_eq!(summary.iterations, 1);
        assert_eq!(summary.observer_modes, vec!["lean".to_string()]);
        let class = summary.classes.get("heavy").expect("heavy class");
        assert_eq!(class.tasks, 3);
        assert_eq!(class.completed, 2);
        assert_eq!(class.non_completed, 1);
        assert_eq!(class.outcomes.get("completed"), Some(&2));
        assert_eq!(class.outcomes.get("aborted"), Some(&1));
        assert_eq!(class.local_finish_us.n, 3);
        assert_eq!(class.ser_us.n, 2);
        assert_eq!(
            class.coverage.get("local_finish_us").map(|c| c.missing),
            Some(0)
        );
        assert_eq!(class.coverage.get("ser_us").map(|c| c.missing), Some(1));
        assert_eq!(
            class.coverage.get("first_action_us").map(|c| c.present),
            Some(0)
        );
        assert_eq!(
            class.coverage.get("first_action_us").map(|c| c.missing),
            Some(3)
        );
        assert_eq!(class.first_action_us.n, 0);
        assert_eq!(class.ttfa_us.n, 0);
        assert_eq!(class.local_finish_us.p50, Some(200));
        assert_eq!(class.local_finish_us.p99, Some(300));
        assert!(class.failed);
        assert!(
            class
                .failure_reasons
                .iter()
                .any(|r| r == "outcome:aborted=1")
        );
        assert!(
            class
                .failure_reasons
                .iter()
                .any(|r| r == "completed_missing_ser=1")
        );
        assert!(
            summary
                .failure_reasons
                .iter()
                .any(|r| r.starts_with("heavy: "))
        );
    }

    #[test]
    fn missing_metric_is_visible_and_fatal_only_for_required_metric() {
        let mut row = clean_sample("heavy", 100, 50);
        row.local_finish_us = None;
        let summary = summarize_run(&[row], "run-1", "T1");
        let class = summary.classes.get("heavy").expect("heavy class");
        assert!(summary.failed);
        assert_eq!(class.local_finish_us.n, 0);
        assert_eq!(
            class.coverage.get("local_finish_us").map(|c| c.missing),
            Some(1)
        );
        assert!(
            class
                .failure_reasons
                .iter()
                .any(|r| r == "missing_local_finish=1")
        );
    }

    #[test]
    fn strict_cache_expectation_is_the_only_hard_cache_check() {
        let mut strict = clean_sample("heavy", 100, 50);
        strict.cache_expectation = Some("hit_required".into());
        strict.cache_expected_ok = Some(false);
        let summary = summarize_run(&[strict], "run-1", "T1");
        let class = summary.classes.get("heavy").expect("heavy class");
        assert!(summary.failed);
        assert_eq!(class.cache_expected_checked, 1);
        assert_eq!(class.cache_expected_mismatches, 1);

        let mut dynamic = clean_sample("heavy", 100, 50);
        dynamic.cache_expectation = Some("dynamic".into());
        dynamic.cache_expected_ok = None;
        let summary = summarize_run(&[dynamic], "run-1", "T1");
        let class = summary.classes.get("heavy").expect("heavy class");
        assert!(!summary.failed);
        assert_eq!(class.cache_expected_checked, 0);
        assert_eq!(class.cache_expected_mismatches, 0);
    }

    #[test]
    fn nearest_rank_uses_ceil_and_one_based_indexing() {
        let n = 50_000usize;
        let sorted: Vec<u64> = (1..=n as u64).collect();
        assert_eq!(nearest_rank(&sorted, 50, 100), Some(25_000));
        assert_eq!(nearest_rank(&sorted, 99, 100), Some(49_500));
        assert_eq!(nearest_rank(&sorted, 999, 1000), Some(49_950));
        assert_eq!(nearest_rank(&[], 99, 100), None);
        let quantiles = quantiles(&[(5, "a".into()), (1, "b".into()), (3, "c".into())]);
        assert_eq!(quantiles.n, 3);
        assert_eq!(quantiles.p50, Some(3));
        assert_eq!(quantiles.p99, Some(5));
        assert_eq!(quantiles.max, Some(5));
        assert_eq!(quantiles.slowest.len(), 3);
        assert_eq!(quantiles.slowest[0].value_us, 5);
    }

    #[test]
    fn old_v1_raw_defaults_new_fields_without_failing() {
        let sample = clean_sample("heavy", 100, 50);
        let mut value = serde_json::to_value(&sample).unwrap();
        value["schema"] = serde_json::json!(SAMPLE_SCHEMA_V1);
        let object = value.as_object_mut().unwrap();
        for key in [
            "observer_mode",
            "prep_started_us",
            "prep_us",
            "prep_inclusive_finish_us",
            "iteration_cycle_us",
            "pair_arrival_offset_us",
            "pair_complete_us",
            "pair_arrival_planned_offset_us",
            "first_token_us",
            "first_action_us",
            "ttfa_us",
            "opportunity_ttfa_us",
            "cache_expectation",
            "verify_required",
            "cache_delta_scope",
            "transport_delta_scope",
            "leg_requests",
            "leg_finished",
            "pair_metrics_owner",
            "run_rows_expected",
            "run_row_ordinal",
            "backend_mode",
        ] {
            object.remove(key);
        }
        let old: Sample = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(old.schema, SAMPLE_SCHEMA_V1);
        assert!(old.observer_mode.is_none());
        assert!(old.prep_started_us.is_none());
        assert!(old.prep_us.is_none());
        assert!(old.first_action_us.is_none());
        assert!(old.ttfa_us.is_none());
        assert!(old.cache_expectation.is_none());
        assert!(old.verify_required.is_none());
        assert!(old.cache_delta_scope.is_none());
        assert!(old.run_rows_expected.is_none());
        assert!(old.run_row_ordinal.is_none());
        assert_eq!(old.local_finish_us, Some(100));
        let summary = summarize_run(&[old], "run-1", "T1");
        assert!(!summary.failed, "{:?}", summary.failure_reasons);
        assert_eq!(summary.observer_modes, vec!["legacy_unknown".to_string()]);
        let class = summary.classes.get("heavy").expect("heavy class");
        assert_eq!(class.local_finish_us.n, 1);
        assert_eq!(class.prep_us.n, 0);
        assert_eq!(class.coverage.get("prep_us").map(|c| c.missing), Some(1));
        assert_eq!(
            class.cache_expectation_counts.get("legacy_unknown"),
            Some(&1)
        );

        // v2 raw carries cache_expectation and observer metadata but has no
        // verify_required / v3 delta scopes. It stays compatible and is not
        // fail-closed on the absent v3-only verify signal.
        let mut v2value = serde_json::to_value(clean_sample("heavy", 100, 50)).unwrap();
        v2value["schema"] = serde_json::json!(SAMPLE_SCHEMA_V2);
        let v2object = v2value.as_object_mut().unwrap();
        for key in [
            "verify_required",
            "cache_delta_scope",
            "transport_delta_scope",
            "leg_requests",
            "leg_finished",
            "pair_metrics_owner",
            "run_rows_expected",
            "run_row_ordinal",
            "backend_mode",
        ] {
            v2object.remove(key);
        }
        let v2: Sample = serde_json::from_value(v2value).unwrap();
        assert_eq!(v2.schema, SAMPLE_SCHEMA_V2);
        assert!(v2.verify_required.is_none());
        assert_eq!(v2.cache_expectation.as_deref(), Some("dynamic"));
        assert_eq!(exit_code_for_rows(&[v2.clone()]), 0);
        let v2summary = summarize_run(&[v2.clone()], "run-1", "T1");
        assert!(!v2summary.failed, "{:?}", v2summary.failure_reasons);

        let mut v2failed = v2;
        v2failed.verify_ok = Some(false);
        assert_eq!(exit_code_for_rows(&[v2failed.clone()]), 1);
        let v2failed_summary = summarize_run(&[v2failed], "run-1", "T1");
        let v2class = v2failed_summary.classes.get("heavy").expect("heavy class");
        assert_eq!(v2class.verify_failures, 1);
    }

    #[test]
    fn cli_resolves_observer_mode_and_validates_new_options() {
        let auto = parse_cli(&[]).unwrap();
        assert_eq!(auto.resolved_observer_mode(), ObserverMode::Lean);
        let forced_full = parse_cli(&["--observer-mode", "full"]).unwrap();
        assert_eq!(forced_full.resolved_observer_mode(), ObserverMode::Full);
        let lean_alias = parse_cli(&["--lean-observer"]).unwrap();
        assert_eq!(lean_alias.resolved_observer_mode(), ObserverMode::Lean);

        let events = parse_cli(&["--events", "events.jsonl"]).unwrap();
        assert_eq!(events.resolved_observer_mode(), ObserverMode::Full);
        let stage = parse_cli(&["--stage-probe", "stages.jsonl"]).unwrap();
        assert_eq!(stage.resolved_observer_mode(), ObserverMode::Full);
        assert_eq!(
            stage.stage_probe.as_deref(),
            Some(std::path::Path::new("stages.jsonl"))
        );

        let events_error =
            parse_cli(&["--observer-mode", "lean", "--events", "e.jsonl"]).unwrap_err();
        assert!(events_error.contains("--events requires --observer-mode full"));
        let stage_error =
            parse_cli(&["--observer-mode", "lean", "--stage-probe", "s.jsonl"]).unwrap_err();
        assert!(stage_error.contains("--stage-probe requires --observer-mode full"));
        let pair_error = parse_cli(&["--pair-arrival-offset-us", "10"]).unwrap_err();
        assert!(pair_error.contains("paired config"));

        let values = [
            "--config",
            "T5-miss",
            "--raw",
            "run.jsonl",
            "--pair-arrival-offset-us",
            "250",
        ]
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>();
        let paired = parse_run(&values).unwrap();
        assert_eq!(paired.resolved_observer_mode(), ObserverMode::Lean);
        assert_eq!(paired.pair_arrival_offset_us, Some(250));
    }

    #[test]
    fn terminal_outcome_requires_continued_and_failed_rows_never_pass() {
        let make = |kind: &str, outcome: Option<&str>, reason: Option<&str>| Terminal {
            round: 7,
            kind: kind.into(),
            real_us: 10,
            kernel_outcome: outcome.map(str::to_owned),
            reason: reason.map(str::to_owned),
            committed_us: None,
        };
        let (outcome, reason, kernel) =
            classify_terminal(&make("round.finished", Some("Continued"), None));
        assert_eq!(outcome, "completed");
        assert!(reason.is_none());
        assert_eq!(kernel.as_deref(), Some("Continued"));

        for (kernel_outcome, expected_outcome) in [
            ("Stale", "kernel_stale"),
            ("Stopped", "kernel_stopped"),
            ("ScheduleGrace", "kernel_schedule_grace"),
            ("SomethingNew", "kernel_not_continued"),
        ] {
            let (outcome, reason, kernel) =
                classify_terminal(&make("round.finished", Some(kernel_outcome), None));
            assert_eq!(outcome, expected_outcome, "{kernel_outcome}");
            assert!(
                reason
                    .as_deref()
                    .is_some_and(|text| text.contains(kernel_outcome)),
                "{kernel_outcome}: {reason:?}"
            );
            assert_eq!(kernel.as_deref(), Some(kernel_outcome));
        }
        let (outcome, reason, kernel) = classify_terminal(&make("round.finished", None, None));
        assert_eq!(outcome, "kernel_outcome_missing");
        assert!(reason.is_some());
        assert!(kernel.is_none());

        let (outcome, reason, kernel) = classify_terminal(&make(
            "round.aborted",
            Some("Continued"),
            Some("transport failed"),
        ));
        assert_eq!(outcome, "aborted");
        assert_eq!(reason.as_deref(), Some("transport failed"));
        assert!(kernel.is_none());

        for non_completed in ["aborted", "kernel_stale", "kernel_outcome_missing"] {
            let mut row = clean_sample("heavy", 100, 50);
            row.outcome = non_completed.into();
            assert!(row_is_failure(&row), "{non_completed}");
            assert_eq!(exit_code_for_rows(&[row.clone()]), 1, "{non_completed}");
            let summary = summarize_run(&[row], "run-1", "T1");
            assert!(summary.failed, "{non_completed}");
            assert!(
                summary
                    .failure_reasons
                    .iter()
                    .any(|reason| { reason == &format!("heavy: outcome:{non_completed}=1") })
            );
        }
    }

    #[test]
    fn stage_metrics_use_real_anchors_only_and_missing_action_stays_none() {
        let stages = RoundStages {
            first_token_real_us: Some(1500),
            first_action_real_us: Some(1800),
            sent_kernel_us: Some(1050),
            first_action_kernel_us: Some(1700),
            opportunity_kernel_us: Some(1020),
        };
        assert_eq!(
            observer_stage_metrics(1000, stages, false),
            StageMetrics {
                first_token_us: Some(500),
                first_action_us: Some(800),
                ttfa_us: Some(650),
                opportunity_ttfa_us: Some(680),
            }
        );
        let frozen = observer_stage_metrics(1000, stages, true);
        assert_eq!(frozen.first_token_us, Some(500));
        assert_eq!(frozen.first_action_us, Some(800));
        assert_eq!(frozen.ttfa_us, None);
        assert_eq!(frozen.opportunity_ttfa_us, None);

        let no_action = RoundStages {
            first_action_real_us: None,
            first_action_kernel_us: None,
            ..stages
        };
        let missing_action = observer_stage_metrics(1000, no_action, false);
        assert_eq!(missing_action.first_token_us, Some(500));
        assert_eq!(missing_action.first_action_us, None);
        assert_eq!(missing_action.ttfa_us, None);
        assert_eq!(missing_action.opportunity_ttfa_us, None);

        let no_token = RoundStages {
            first_token_real_us: None,
            ..stages
        };
        let missing_token = observer_stage_metrics(1000, no_token, false);
        assert_eq!(missing_token.first_token_us, None);
        assert_eq!(missing_token.first_action_us, Some(800));
        assert_eq!(missing_token.ttfa_us, Some(650));
        assert_eq!(missing_token.opportunity_ttfa_us, Some(680));

        let no_send = RoundStages {
            sent_kernel_us: None,
            ..stages
        };
        let without_sent = observer_stage_metrics(1000, no_send, false);
        assert_eq!(without_sent.ttfa_us, None);
        assert_eq!(without_sent.opportunity_ttfa_us, Some(680));
    }

    #[test]
    fn observer_note_stage_records_first_token_action_and_timeline_per_round() {
        let mut inner = ObserverInner::default();
        let token = ObsEvent::new(100, EventKind::RoundFirstToken).with_round(7);
        inner.note_stage(&token, 1500);
        let action = ObsEvent::new(110, EventKind::RoundFirstAction).with_round(7);
        inner.note_stage(&action, 1800);
        let timeline = ObsEvent::new(1050, EventKind::Other("round.timeline".into()))
            .with_round(7)
            .with_data(json!({
                "sent_us": 1050,
                "first_action_us": 1700,
                "opportunity_us": 1020
            }));
        inner.note_stage(&timeline, 1800);
        // First observation wins: a later duplicate never overwrites it.
        let duplicate = ObsEvent::new(1060, EventKind::Other("round.timeline".into()))
            .with_round(7)
            .with_data(json!({
                "sent_us": 2050,
                "first_action_us": 2700,
                "opportunity_us": 2020
            }));
        inner.note_stage(&duplicate, 1900);
        let unassigned = ObsEvent::new(120, EventKind::RoundFirstToken);
        inner.note_stage(&unassigned, 1999);
        assert_eq!(inner.round_stages.len(), 1);

        let stages = inner.round_stages.get(&7).copied().expect("round stages");
        assert_eq!(stages.first_token_real_us, Some(1500));
        assert_eq!(stages.first_action_real_us, Some(1800));
        assert_eq!(stages.sent_kernel_us, Some(1050));
        assert_eq!(stages.first_action_kernel_us, Some(1700));
        assert_eq!(stages.opportunity_kernel_us, Some(1020));
        assert!(!inner.round_stages.contains_key(&8));

        let mut missing = ObserverInner::default();
        let only_token = ObsEvent::new(100, EventKind::RoundFirstToken).with_round(9);
        missing.note_stage(&only_token, 1500);
        let partial = missing
            .round_stages
            .get(&9)
            .copied()
            .expect("partial stages");
        assert_eq!(partial.first_token_real_us, Some(1500));
        assert_eq!(partial.first_action_real_us, None);
        assert_eq!(partial.first_action_kernel_us, None);
    }

    #[test]
    fn v3_verify_is_fail_closed_while_v1_v2_keep_legacy_behavior() {
        let clean = clean_sample("heavy", 100, 50);
        assert_eq!(exit_code_for_rows(&[clean.clone()]), 0);

        let mut verified = clean.clone();
        verified.verify_required = Some(true);
        verified.verify_ok = Some(true);
        assert_eq!(exit_code_for_rows(&[verified.clone()]), 0);
        let verified_summary = summarize_run(&[verified], "run-1", "T1");
        let verified_class = verified_summary.classes.get("heavy").expect("heavy class");
        assert!(!verified_summary.failed);
        assert_eq!(verified_class.verify_required_rows, 1);
        assert_eq!(verified_class.verify_failures, 0);
        assert_eq!(verified_class.verify_missing_required, 0);
        assert_eq!(verified_class.verify_signal_invalid, 0);

        let mut missing = clean.clone();
        missing.verify_required = Some(true);
        missing.verify_ok = None;
        assert_eq!(exit_code_for_rows(&[missing.clone()]), 1);
        let missing_summary = summarize_run(&[missing], "run-1", "T1");
        let missing_class = missing_summary.classes.get("heavy").expect("heavy class");
        assert_eq!(missing_class.verify_required_rows, 1);
        assert_eq!(missing_class.verify_missing_required, 1);
        assert_eq!(missing_class.verify_failures, 0);
        assert_eq!(missing_class.verify_signal_invalid, 0);
        assert!(
            missing_class
                .failure_reasons
                .iter()
                .any(|reason| reason == "verify_missing_required=1")
        );

        let mut failed = clean.clone();
        failed.verify_required = Some(true);
        failed.verify_ok = Some(false);
        assert_eq!(exit_code_for_rows(&[failed.clone()]), 1);
        let failed_summary = summarize_run(&[failed], "run-1", "T1");
        let failed_class = failed_summary.classes.get("heavy").expect("heavy class");
        assert_eq!(failed_class.verify_failures, 1);
        assert_eq!(failed_class.verify_missing_required, 0);
        assert_eq!(failed_class.verify_signal_invalid, 0);

        let mut false_result = clean.clone();
        false_result.verify_required = Some(false);
        false_result.verify_ok = Some(false);
        assert_eq!(exit_code_for_rows(&[false_result.clone()]), 1);
        let false_summary = summarize_run(&[false_result], "run-1", "T1");
        assert_eq!(
            false_summary.classes.get("heavy").unwrap().verify_failures,
            1
        );

        let mut unexpected = clean.clone();
        unexpected.verify_required = Some(false);
        unexpected.verify_ok = Some(true);
        assert_eq!(exit_code_for_rows(&[unexpected.clone()]), 1);

        let mut required_missing = clean.clone();
        required_missing.verify_required = None;
        required_missing.verify_ok = None;
        assert_eq!(exit_code_for_rows(&[required_missing.clone()]), 1);
        for invalid in [unexpected, required_missing] {
            let summary = summarize_run(&[invalid], "run-1", "T1");
            let class = summary.classes.get("heavy").expect("heavy class");
            assert!(summary.failed);
            assert_eq!(class.verify_signal_invalid, 1);
            assert_eq!(class.verify_failures, 0);
            assert_eq!(class.verify_missing_required, 0);
            assert!(
                class
                    .failure_reasons
                    .iter()
                    .any(|reason| reason == "verify_signal_invalid=1")
            );
        }

        let mut v1 = clean.clone();
        v1.schema = SAMPLE_SCHEMA_V1.into();
        v1.verify_required = None;
        v1.verify_ok = None;
        assert_eq!(exit_code_for_rows(&[v1.clone()]), 0);
        let v1_summary = summarize_run(&[v1.clone()], "run-1", "T1");
        assert!(!v1_summary.failed, "{:?}", v1_summary.failure_reasons);
        v1.verify_ok = Some(false);
        assert_eq!(exit_code_for_rows(&[v1]), 1);

        let mut v2 = clean;
        v2.schema = SAMPLE_SCHEMA_V2.into();
        v2.verify_required = None;
        v2.verify_ok = None;
        assert_eq!(exit_code_for_rows(&[v2.clone()]), 0);
        let v2_summary = summarize_run(&[v2.clone()], "run-1", "T1");
        assert!(!v2_summary.failed, "{:?}", v2_summary.failure_reasons);
        v2.verify_ok = Some(false);
        assert_eq!(exit_code_for_rows(&[v2]), 1);
    }

    #[test]
    fn cache_signals_fail_closed_and_descriptive_expectations_stay_separate() {
        let mut dynamic = clean_sample("heavy", 100, 50);
        dynamic.cache_expectation = Some("dynamic".into());
        dynamic.cache_expected_ok = None;
        let mut observed = clean_sample("heavy", 100, 50);
        observed.cache_expectation = Some("observed".into());
        observed.cache_expected_ok = None;
        let ineligible = clean_sample("light", 100, 50);
        let mut descriptive_rows = vec![dynamic, observed, ineligible];
        normalize_run_rows(&mut descriptive_rows);
        let descriptive = summarize_run(&descriptive_rows, "run-1", "T1");
        assert!(!descriptive.failed, "{:?}", descriptive.failure_reasons);
        let heavy = descriptive.classes.get("heavy").expect("heavy class");
        assert_eq!(heavy.cache_expected_checked, 0);
        assert_eq!(heavy.cache_expected_mismatches, 0);
        assert_eq!(heavy.cache_expected_missing, 0);
        assert_eq!(
            heavy.cache_expectation_counts.get("dynamic"),
            Some(&1),
            "{:?}",
            heavy.cache_expectation_counts
        );
        assert_eq!(heavy.cache_expectation_counts.get("observed"), Some(&1));
        let light = descriptive.classes.get("light").expect("light class");
        assert_eq!(light.cache_expected_checked, 0);
        assert_eq!(light.cache_expectation_counts.get("ineligible"), Some(&1));

        let mut pass = clean_sample("heavy", 100, 50);
        pass.cache_expectation = Some("hit_required".into());
        pass.cache_expected_ok = Some(true);
        assert_eq!(exit_code_for_rows(&[pass.clone()]), 0);
        let pass_summary = summarize_run(&[pass], "run-1", "T1");
        assert!(!pass_summary.failed, "{:?}", pass_summary.failure_reasons);
        let pass_class = pass_summary.classes.get("heavy").expect("heavy class");
        assert_eq!(pass_class.cache_expected_checked, 1);
        assert_eq!(pass_class.cache_expected_mismatches, 0);
        assert_eq!(pass_class.cache_expected_missing, 0);
        assert_eq!(
            pass_class.cache_expectation_counts.get("hit_required"),
            Some(&1)
        );

        let mut mismatch = clean_sample("heavy", 100, 50);
        mismatch.cache_expectation = Some("hit_required".into());
        mismatch.cache_expected_ok = Some(false);
        let mut missing = clean_sample("heavy", 100, 50);
        missing.cache_expectation = Some("miss_required".into());
        missing.cache_expected_ok = None;
        for (row, expected_field) in [
            (mismatch, "cache_expected_mismatches"),
            (missing, "cache_expected_missing"),
        ] {
            assert_eq!(exit_code_for_rows(&[row.clone()]), 1, "{expected_field}");
            let summary = summarize_run(&[row], "run-1", "T1");
            let class = summary.classes.get("heavy").expect("heavy class");
            assert!(summary.failed, "{expected_field}");
            assert_eq!(class.cache_expected_checked, 1);
            let is_mismatch = expected_field == "cache_expected_mismatches";
            assert_eq!(
                class.cache_expected_mismatches,
                if is_mismatch { 1 } else { 0 },
                "{expected_field}"
            );
            assert_eq!(
                class.cache_expected_missing,
                if is_mismatch { 0 } else { 1 },
                "{expected_field}"
            );
            assert!(
                class
                    .failure_reasons
                    .iter()
                    .any(|reason| reason.starts_with(&format!("{expected_field}=1")))
            );
        }

        let mut ineligible_strict = clean_sample("light", 100, 50);
        ineligible_strict.cache_expectation = Some("hit_required".into());
        ineligible_strict.cache_expected_ok = Some(true);
        assert_eq!(exit_code_for_rows(&[ineligible_strict.clone()]), 1);
        let strict_ineligible_summary = summarize_run(&[ineligible_strict], "run-1", "T1");
        let strict_ineligible_class = strict_ineligible_summary
            .classes
            .get("light")
            .expect("light class");
        assert_eq!(strict_ineligible_class.cache_expected_checked, 1);
        assert_eq!(strict_ineligible_class.cache_signal_invalid, 1);
        assert_eq!(strict_ineligible_class.cache_expected_missing, 0);

        let mut missing_expectation = clean_sample("heavy", 100, 50);
        missing_expectation.cache_expectation = None;
        assert_eq!(exit_code_for_rows(&[missing_expectation.clone()]), 1);
        let missing_expectation_summary = summarize_run(&[missing_expectation], "run-1", "T1");
        let missing_expectation_class = missing_expectation_summary
            .classes
            .get("heavy")
            .expect("heavy class");
        assert_eq!(missing_expectation_class.cache_expectation_missing, 1);
        assert_eq!(missing_expectation_class.cache_expected_checked, 0);
        assert_eq!(
            missing_expectation_class
                .cache_expectation_counts
                .get("legacy_unknown"),
            Some(&1)
        );

        let mut unknown = clean_sample("heavy", 100, 50);
        unknown.cache_expectation = Some("mystery".into());
        let mut inconsistent = clean_sample("heavy", 100, 50);
        inconsistent.cache_expectation = Some("ineligible".into());
        for row in [unknown, inconsistent] {
            assert_eq!(exit_code_for_rows(&[row.clone()]), 1);
            let summary = summarize_run(&[row], "run-1", "T1");
            assert_eq!(
                summary
                    .classes
                    .get("heavy")
                    .expect("heavy class")
                    .cache_signal_invalid,
                1
            );
        }

        let mut v2missing = clean_sample("heavy", 100, 50);
        v2missing.schema = SAMPLE_SCHEMA_V2.into();
        v2missing.cache_expectation = None;
        assert_eq!(exit_code_for_rows(&[v2missing]), 1);

        let mut v1legacy = clean_sample("heavy", 100, 50);
        v1legacy.schema = SAMPLE_SCHEMA_V1.into();
        v1legacy.verify_required = None;
        v1legacy.cache_expectation = None;
        v1legacy.cache_expected_ok = Some(false);
        assert_eq!(exit_code_for_rows(&[v1legacy.clone()]), 0);
        let legacy_summary = summarize_run(&[v1legacy], "run-1", "T1");
        assert!(
            !legacy_summary.failed,
            "{:?}",
            legacy_summary.failure_reasons
        );
        assert_eq!(
            legacy_summary
                .classes
                .get("heavy")
                .expect("heavy class")
                .cache_expectation_counts
                .get("legacy_unknown"),
            Some(&1)
        );
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "gperf-harness-test-{}-{nanos}-{tag}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn output_files_are_distinct_before_sampling() {
        let dir = temp_test_dir("destinations");
        std::fs::create_dir(dir.join("nested")).unwrap();
        let raw = dir.join("data");
        let other = dir.join("nested/data");
        let alias = dir.join("nested/../data");
        let flags = ["--raw", "--summary", "--meta", "--events", "--stage-probe"];
        for (i, first) in flags.iter().enumerate() {
            for second in &flags[i + 1..] {
                let mut args = vec![OsStr::new("--config"), OsStr::new("T0")];
                if *first != "--raw" {
                    args.extend([OsStr::new("--raw"), other.as_os_str()]);
                }
                for (flag, path) in [(first, &raw), (second, &alias)] {
                    args.extend([OsStr::new(flag), path.as_os_str()]);
                }
                let error = parse_run(&args).unwrap_err();
                assert!(error.contains(*first) && error.contains(*second), "{error}");
            }
        }
        check_destinations(&[("--raw", Some(&raw)), ("--summary", Some(&other))], &[]).unwrap();
        assert!(!raw.exists() && !other.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn native_paths_with_the_same_display_name_remain_distinct() {
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_test_dir("native");
        let flags = ["--raw", "--summary", "--meta", "--events", "--stage-probe"];
        let paths = (0xf9..=0xfd)
            .map(|byte| dir.join(OsStr::from_bytes(&[b'a', byte])))
            .collect::<Vec<_>>();
        assert_eq!(paths[0].to_string_lossy(), paths[1].to_string_lossy());
        let mut args = vec![OsStr::new("--config"), OsStr::new("T0")];
        for (flag, path) in flags.iter().zip(&paths) {
            args.extend([OsStr::new(flag), path.as_os_str()]);
        }
        let opts = parse_run(&args).unwrap();
        assert_eq!(opts.raw, paths[0]);
        assert_eq!(opts.summary.as_ref(), Some(&paths[1]));
        assert_eq!(opts.meta.as_ref(), Some(&paths[2]));
        assert_eq!(opts.events.as_ref(), Some(&paths[3]));
        assert_eq!(opts.stage_probe.as_ref(), Some(&paths[4]));
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn native_paths_do_not_allow_invalid_text_options() {
        use std::os::unix::ffi::OsStrExt;
        let invalid = OsStr::from_bytes(b"invalid-\xff");
        for name in ["--config", "--run-id", "--count", "--backend-mode"] {
            let error = parse_run(&[OsStr::new(name), invalid]).unwrap_err();
            assert!(error.contains(name) && error.contains("UTF-8"), "{error}");
        }
        assert!(parse_run(&[invalid]).unwrap_err().contains("UTF-8"));
    }

    #[cfg(unix)]
    #[test]
    fn output_aliases_cannot_replace_any_raw_input() {
        use std::os::unix::fs::symlink;
        let dir = temp_test_dir("links");
        let first = dir.join("first");
        let second = dir.join("second");
        let link = dir.join("link");
        let hard = dir.join("hard");
        symlink("second", &link).unwrap();
        let outputs = [("--raw", Some(second.as_path())), ("--meta", Some(link.as_path()))];
        assert!(check_destinations(&outputs, &[]).is_err(), "alias of a future output");
        std::fs::write(&first, "one").unwrap();
        std::fs::write(&second, "two").unwrap();
        std::fs::hard_link(&second, &hard).unwrap();
        let inputs = [first, second];
        for out in [&link, &hard, &inputs[1]] {
            let error = check_destinations(&[("--out", Some(out))], &inputs).unwrap_err();
            assert!(error.contains("--out would overwrite raw input"), "{error}");
        }
        assert_eq!(std::fs::read(&inputs[1]).unwrap(), b"two");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn write_rows(path: &std::path::Path, rows: &[Sample]) {
        let mut text = String::new();
        for row in rows {
            text.push_str(&serde_json::to_string(row).unwrap());
            text.push('\n');
        }
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn offline_summary_reports_empty_files_pooled_failures_and_run_prefixes() {
        let dir = temp_test_dir("offline");
        let good = dir.join("good.jsonl");
        let empty = dir.join("empty.jsonl");
        write_rows(&good, &[clean_sample("heavy", 100, 50)]);
        std::fs::write(&empty, "  \n\r\n").unwrap();

        let summary = summarize_files(&[good.clone(), empty.clone()]).unwrap();
        assert_eq!(summary.schema, OFFLINE_SUMMARY_SCHEMA);
        assert!(summary.failed);
        assert_eq!(summary.empty_files, vec![empty.display().to_string()]);
        let empty_reason = format!("empty_raw_file:{}", empty.display());
        assert!(
            summary
                .failure_reasons
                .iter()
                .any(|reason| reason == &empty_reason),
            "{:?}",
            summary.failure_reasons
        );
        assert_eq!(summary.runs.len(), 1);
        assert!(!summary.runs[0].failed);
        assert!(!summary.pooled.failed);

        let only_empty = summarize_files(&[empty.clone()]).unwrap();
        assert!(only_empty.failed);
        assert!(only_empty.runs.is_empty());
        assert!(only_empty.pooled.failed);
        assert!(
            only_empty
                .failure_reasons
                .iter()
                .any(|reason| reason == "no_runs")
        );
        assert!(
            only_empty
                .failure_reasons
                .iter()
                .any(|reason| reason.starts_with("pooled: "))
        );

        // Mixed configs: each run looks green on its own, but the pooled view
        // must surface mixed_configs and make the top-level summary fail.
        let mixed_configs = dir.join("mixed-configs.jsonl");
        let mut other_config = clean_sample("heavy", 120, 55);
        other_config.run_id = "run-2".into();
        other_config.config = "T0".into();
        other_config.task_id = "T0-000000-heavy".into();
        write_rows(
            &mixed_configs,
            &[clean_sample("heavy", 100, 50), other_config],
        );
        let mixed = summarize_files(&[mixed_configs]).unwrap();
        assert_eq!(mixed.runs.len(), 2);
        assert!(mixed.runs.iter().all(|run| !run.failed));
        assert!(mixed.pooled.failed);
        assert!(mixed.failed);
        assert!(
            mixed
                .failure_reasons
                .iter()
                .any(|reason| reason == "pooled: mixed_configs=2"),
            "{:?}",
            mixed.failure_reasons
        );

        // Mixed observer modes/schemas across runs cannot be pooled either.
        let mixed_modes = dir.join("mixed-modes.jsonl");
        let mut full = clean_sample("heavy", 120, 55);
        full.run_id = "run-2".into();
        full.task_id = "T1-000000-heavy-full".into();
        full.observer_mode = Some("full".into());
        let mut v1 = clean_sample("heavy", 130, 56);
        v1.run_id = "run-3".into();
        v1.task_id = "T1-000000-heavy-v1".into();
        v1.schema = SAMPLE_SCHEMA_V1.into();
        v1.verify_required = None;
        write_rows(&mixed_modes, &[clean_sample("heavy", 100, 50), full, v1]);
        let mixed_modes_summary = summarize_files(&[mixed_modes]).unwrap();
        assert!(mixed_modes_summary.runs.iter().all(|run| !run.failed));
        assert!(mixed_modes_summary.failed);
        assert!(mixed_modes_summary.pooled.failed);
        for expected in [
            "pooled: mixed_observer_modes=2",
            "pooled: mixed_sample_schemas=2",
        ] {
            assert!(
                mixed_modes_summary
                    .failure_reasons
                    .iter()
                    .any(|reason| reason == expected),
                "missing {expected}: {:?}",
                mixed_modes_summary.failure_reasons
            );
        }

        // A failing run inside a file is carried both with its run id and as a
        // pooled reason, never only as an inner field.
        let failed_raw = dir.join("failed.jsonl");
        let mut aborted = clean_sample("heavy", 100, 50);
        aborted.outcome = "aborted".into();
        aborted.reason = Some("cancelled".into());
        write_rows(&failed_raw, &[aborted]);
        let failed_summary = summarize_files(&[failed_raw]).unwrap();
        assert!(failed_summary.failed);
        for expected in [
            "run[run-1]: heavy: outcome:aborted=1",
            "pooled: heavy: outcome:aborted=1",
        ] {
            assert!(
                failed_summary
                    .failure_reasons
                    .iter()
                    .any(|reason| reason == expected),
                "missing {expected}: {:?}",
                failed_summary.failure_reasons
            );
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn offline_summary_rejects_truncated_or_unstamped_v3_runs() {
        let dir = temp_test_dir("truncated");
        let mut rows = vec![
            clean_sample("heavy", 100, 50),
            clean_sample("heavy", 120, 60),
        ];
        rows[1].task_id = "T1-000000-heavy-b".into();
        rows[1].iteration = 1;
        normalize_run_rows(&mut rows);
        let valid = dir.join("valid.jsonl");
        write_rows(&valid, &rows);
        let good = summarize_files(&[valid]).unwrap();
        assert!(!good.failed, "{:?}", good.failure_reasons);
        assert_eq!(
            good.runs[0]
                .classes
                .get("heavy")
                .expect("heavy class")
                .tasks,
            2
        );

        // A v3 row announces two expected rows; a file containing only the
        // first line is a truncated member, not a green two-sample run.
        let truncated = dir.join("truncated.jsonl");
        write_rows(&truncated, &rows[..1]);
        let short = summarize_files(&[truncated]).unwrap();
        assert!(short.failed);
        assert!(short.runs[0].failed);
        assert!(
            short.runs[0]
                .failure_reasons
                .iter()
                .any(|reason| reason == "incomplete_run_rows=1_of_2_expected"),
            "{:?}",
            short.runs[0].failure_reasons
        );
        assert!(
            short
                .failure_reasons
                .iter()
                .any(|reason| reason == "run[run-1]: incomplete_run_rows=1_of_2_expected")
        );

        // Deleting the completeness metadata from a v3 row cannot bypass it.
        let mut unstamped = rows.clone();
        unstamped[1].run_rows_expected = None;
        let unstamped_path = dir.join("unstamped.jsonl");
        write_rows(&unstamped_path, &unstamped);
        let missing = summarize_files(&[unstamped_path]).unwrap();
        assert!(missing.failed);
        assert!(
            missing.runs[0]
                .failure_reasons
                .iter()
                .any(|reason| reason == "run_completeness_metadata_missing=1"),
            "{:?}",
            missing.runs[0].failure_reasons
        );

        // Duplicate ordinals or inconsistent expected counts are invalid.
        let mut duplicate = rows.clone();
        duplicate[1].run_row_ordinal = Some(0);
        let duplicate_path = dir.join("duplicate-ordinal.jsonl");
        write_rows(&duplicate_path, &duplicate);
        let dup = summarize_files(&[duplicate_path]).unwrap();
        assert!(dup.failed);
        assert!(
            dup.runs[0]
                .failure_reasons
                .iter()
                .any(|reason| reason == "row_ordinals_invalid=unique_1_of_2")
        );

        let mut inconsistent = rows;
        inconsistent[1].run_rows_expected = Some(3);
        let inconsistent_path = dir.join("inconsistent-expected.jsonl");
        write_rows(&inconsistent_path, &inconsistent);
        let mismatch = summarize_files(&[inconsistent_path]).unwrap();
        assert!(mismatch.failed);
        assert!(
            mismatch.runs[0]
                .failure_reasons
                .iter()
                .any(|reason| reason == "inconsistent_rows_expected=2")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn verify_spec(expected_min_body: usize) -> RecorderSpec {
        RecorderSpec {
            probe: Probe::new(false),
            primary_marker: "PRIMARY".into(),
            primary_class: "heavy".into(),
            light_marker: Some("LIGHT".into()),
            expected_urls: Arc::new(vec!["https://img/0".into(), "https://img/1".into()]),
            expected_min_body,
            verify: true,
            opens: Mutex::new(Vec::new()),
            fallback_scans: AtomicU64::new(0),
            dump_dir: None,
            response: DONE_SSE,
        }
    }

    #[test]
    fn verify_body_positive_and_negative_bodies() {
        let spec = verify_spec(1);
        let heavy = serde_json::to_string(&json!({
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "PRIMARY: look"},
                    {"type": "input_image", "image_url": "https://img/0"},
                    {"type": "input_image", "image_url": "https://img/1"}
                ]
            }]
        }))
        .unwrap();
        assert_eq!(spec.verify_body(&heavy, "heavy"), (Some(2), true, None));
        let light = serde_json::to_string(&json!({
            "input": [{
                "role": "user",
                "content": [{"type": "input_text", "text": "LIGHT: ping"}]
            }]
        }))
        .unwrap();
        assert_eq!(spec.verify_body(&light, "light"), (Some(0), true, None));

        let wrong_order = heavy.replacen("https://img/0", "https://img/swap", 1);
        let (images, ok, error) = spec.verify_body(&wrong_order, "heavy");
        assert_eq!(images, Some(2));
        assert!(!ok);
        assert!(
            error
                .as_deref()
                .is_some_and(|text| text.contains("image URL order/identity mismatch"))
        );

        let wrong_count = serde_json::to_string(&json!({
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "PRIMARY"},
                    {"type": "input_image", "image_url": "https://img/0"}
                ]
            }]
        }))
        .unwrap();
        let (images, ok, _) = spec.verify_body(&wrong_count, "heavy");
        assert_eq!(images, Some(1));
        assert!(!ok);

        let (images, ok, error) = spec.verify_body("not json", "heavy");
        assert!(images.is_none());
        assert!(!ok);
        assert!(
            error
                .as_deref()
                .is_some_and(|text| text.contains("body is not JSON"))
        );

        let (images, ok, error) = spec.verify_body("{\"input\":[{\"role\":\"user\"}]}", "heavy");
        assert!(images.is_none());
        assert!(!ok);
        assert!(
            error
                .as_deref()
                .is_some_and(|text| text.contains("no content array"))
        );

        let floor_spec = verify_spec(heavy.len() + 1);
        let (images, ok, error) = floor_spec.verify_body(&heavy, "heavy");
        assert_eq!(images, Some(2));
        assert!(!ok);
        assert!(
            error
                .as_deref()
                .is_some_and(|text| text.contains("below the expected URL floor"))
        );
    }

    #[test]
    fn cli_backend_mode_and_pair_offset_bounds() {
        let default = parse_cli(&[]).unwrap();
        assert_eq!(default.backend_mode, BackendMode::Done);
        for (text, expected) in [
            ("done", BackendMode::Done),
            ("text", BackendMode::Text),
            ("action", BackendMode::Action),
            ("fail", BackendMode::Fail),
        ] {
            let options = parse_cli(&["--backend-mode", text]).unwrap();
            assert_eq!(options.backend_mode, expected, "{text}");
        }
        let bad_mode = parse_cli(&["--backend-mode", "bogus"]).unwrap_err();
        assert!(bad_mode.contains("unknown --backend-mode"));

        let paired_args = |extra: &[&str]| {
            let mut values = vec![
                "--config",
                "T5-miss",
                "--raw",
                "run.jsonl",
                "--pair-arrival-offset-us",
            ];
            values.extend_from_slice(extra);
            parse_run(
                &values
                    .iter()
                    .map(|value| value.to_string())
                    .collect::<Vec<_>>(),
            )
        };
        let at_cap = paired_args(&["1000000"]).unwrap();
        assert_eq!(at_cap.pair_arrival_offset_us, Some(1_000_000));
        let too_big = paired_args(&["1000001"]).unwrap_err();
        assert!(too_big.contains("<= 1000000"), "{too_big}");
        let over_timeout = parse_run(
            &[
                "--config",
                "T5-miss",
                "--raw",
                "run.jsonl",
                "--timeout-ms",
                "100",
                "--pair-arrival-offset-us",
                "200000",
            ]
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>(),
        )
        .unwrap_err();
        assert!(over_timeout.contains("<= --timeout-ms"), "{over_timeout}");
    }

    #[test]
    fn mixed_backend_modes_are_rejected_in_run_and_pool() {
        let done = clean_sample("light", 100, 50);
        let mut action = clean_sample("light", 120, 55);
        action.task_id = "T1-000001-light".into();
        action.iteration = 1;
        action.backend_mode = Some("action".into());
        action.first_action_us = Some(200);
        let mut rows = vec![done, action];
        normalize_run_rows(&mut rows);

        let summary = summarize_run(&rows, "run-1", "T1");
        assert!(summary.failed);
        assert_eq!(
            summary.backend_modes,
            vec!["action".to_string(), "done".to_string()]
        );
        assert!(
            summary
                .failure_reasons
                .iter()
                .any(|reason| reason == "mixed_backend_modes=2"),
            "{:?}",
            summary.failure_reasons
        );

        let dir = temp_test_dir("mixed-backends");
        let mixed_path = dir.join("done-plus-action.jsonl");
        write_rows(&mixed_path, &rows);
        let mixed = summarize_files(&[mixed_path]).unwrap();
        assert!(mixed.failed);
        assert!(mixed.runs[0].failed);
        assert!(
            mixed
                .failure_reasons
                .iter()
                .any(|reason| reason == "run[run-1]: mixed_backend_modes=2")
        );
        assert!(
            mixed
                .failure_reasons
                .iter()
                .any(|reason| reason == "pooled: mixed_backend_modes=2")
        );

        let mut all_done = rows.clone();
        all_done[1].backend_mode = Some("done".into());
        let all_done_path = dir.join("all-done.jsonl");
        write_rows(&all_done_path, &all_done);
        let green = summarize_files(&[all_done_path]).unwrap();
        assert!(!green.failed, "{:?}", green.failure_reasons);

        // Deleting backend_mode from every v4 row cannot turn the pool into a
        // legacy_unknown success: v4 metadata is required in the same gate.
        let mut stripped = all_done;
        for row in &mut stripped {
            row.backend_mode = None;
        }
        let stripped_path = dir.join("stripped-backend.jsonl");
        write_rows(&stripped_path, &stripped);
        let missing = summarize_files(&[stripped_path]).unwrap();
        assert!(missing.failed);
        assert!(
            missing
                .failure_reasons
                .iter()
                .any(|reason| reason == "run[run-1]: missing_backend_mode=2"),
            "{:?}",
            missing.failure_reasons
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unknown_schema_and_missing_v4_verify_fail_closed() {
        for schema in [
            SAMPLE_SCHEMA_V1,
            SAMPLE_SCHEMA_V2,
            SAMPLE_SCHEMA_V3,
            SAMPLE_SCHEMA,
        ] {
            assert!(known_schema(schema), "{schema}");
        }
        assert!(!known_schema("gperf-sample-v99"));

        let mut unknown = clean_sample("heavy", 100, 50);
        unknown.schema = "gperf-sample-v99".into();
        unknown.verify_required = None;
        unknown.verify_ok = None;
        assert!(schema_problem(&unknown).is_some());
        assert!(row_is_failure(&unknown));
        assert_eq!(exit_code_for_rows(&[unknown.clone()]), 1);
        let summary = summarize_run(&[unknown], "run-1", "T1");
        assert!(summary.failed);
        let class = summary.classes.get("heavy").expect("heavy class");
        assert_eq!(class.unknown_schema_rows, 1);
        assert!(
            class
                .failure_reasons
                .iter()
                .any(|reason| reason == "schema_unknown=1"),
            "{:?}",
            class.failure_reasons
        );

        for schema in [SAMPLE_SCHEMA, SAMPLE_SCHEMA_V3] {
            let mut row = clean_sample("heavy", 100, 50);
            row.schema = schema.into();
            row.verify_required = None;
            row.verify_ok = None;
            assert_eq!(exit_code_for_rows(&[row.clone()]), 1, "{schema}");
            let summary = summarize_run(&[row], "run-1", "T1");
            assert!(summary.failed, "{schema}");
            let class = summary.classes.get("heavy").expect("heavy class");
            assert_eq!(class.unknown_schema_rows, 0, "{schema}");
            assert_eq!(class.verify_signal_invalid, 1, "{schema}");
            assert!(
                class
                    .failure_reasons
                    .iter()
                    .any(|reason| reason == "verify_signal_invalid=1"),
                "{schema}: {:?}",
                class.failure_reasons
            );
        }
    }

    #[test]
    fn v4_metadata_is_required_and_validated_by_run_completeness() {
        let base = clean_sample("heavy", 100, 50);
        assert!(run_completeness_problems(&[base]).is_empty());

        let cases: Vec<(&str, fn(&mut Sample))> = vec![
            ("missing_backend_mode=1", |s| s.backend_mode = None),
            ("invalid_backend_mode=1", |s| {
                s.backend_mode = Some("bogus".into())
            }),
            ("missing_observer_mode=1", |s| s.observer_mode = None),
            ("invalid_observer_mode=1", |s| {
                s.observer_mode = Some("auto".into())
            }),
            ("missing_cache_delta_scope=1", |s| {
                s.cache_delta_scope = None
            }),
            ("invalid_cache_delta_scope=1", |s| {
                s.cache_delta_scope = Some("iteration".into())
            }),
            ("missing_transport_delta_scope=1", |s| {
                s.transport_delta_scope = None
            }),
            ("invalid_transport_delta_scope=1", |s| {
                s.transport_delta_scope = Some("leg".into())
            }),
            ("missing_leg_fields=1", |s| s.leg_requests = None),
            ("invalid_leg_fields=1", |s| s.leg_requests = Some(2)),
            ("missing_leg_fields=1", |s| s.leg_finished = None),
            ("invalid_leg_fields=1", |s| s.leg_finished = Some(false)),
            ("missing_pair_metrics_owner=1", |s| {
                s.pair_metrics_owner = None
            }),
            ("invalid_pair_metrics_owner=1", |s| {
                s.pair_metrics_owner = Some("bogus".into())
            }),
            ("invalid_pair_metrics_owner=1", |s| {
                s.pair_metrics_owner = Some("light".into())
            }),
            ("invalid_pair_metrics_owner=1", |s| {
                s.pair_metrics_owner = Some("primary".into())
            }),
        ];
        for (expected, mutate) in cases {
            let mut row = clean_sample("heavy", 100, 50);
            mutate(&mut row);
            let reasons = run_completeness_problems(&[row]);
            assert!(
                reasons.iter().any(|reason| reason == expected),
                "{expected}: {reasons:?}"
            );
        }

        let mut primary = clean_sample("heavy", 100, 50);
        primary.config = "T5-miss".into();
        primary.pair_metrics_owner = Some("primary".into());
        primary.pair_complete_us = Some(900);
        primary.pair_arrival_offset_us = Some(100);
        primary.pair_arrival_planned_offset_us = Some(100);
        assert!(run_completeness_problems(&[primary.clone()]).is_empty());

        let mut light = clean_sample("light", 100, 50);
        light.config = "T5-miss".into();
        light.pair_metrics_owner = Some("light".into());
        assert!(run_completeness_problems(&[light.clone()]).is_empty());
        light.pair_complete_us = Some(1);
        let reasons = run_completeness_problems(&[light]);
        assert!(
            reasons
                .iter()
                .any(|reason| reason == "invalid_pair_metrics_owner=1"),
            "{reasons:?}"
        );

        // Removing observer_mode from an actual raw file reaches the top-level
        // offline failure, not only the helper return value.
        let dir = temp_test_dir("v4meta");
        let mut stripped = clean_sample("heavy", 100, 50);
        stripped.observer_mode = None;
        let path = dir.join("stripped-observer.jsonl");
        write_rows(&path, &[stripped]);
        let summary = summarize_files(&[path]).unwrap();
        assert!(summary.failed);
        assert!(summary.runs[0].failed);
        assert!(
            summary
                .failure_reasons
                .iter()
                .any(|reason| reason == "run[run-1]: missing_observer_mode=1"),
            "{:?}",
            summary.failure_reasons
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_v3_and_legacy_v2_pair_boundaries_stay_compatible() {
        let mut v3 = clean_sample("heavy", 100, 50);
        v3.schema = SAMPLE_SCHEMA_V3.into();
        v3.backend_mode = None;
        v3.pair_metrics_owner = None;
        assert!(schema_problem(&v3).is_none());
        assert_eq!(exit_code_for_rows(&[v3.clone()]), 0);
        assert!(run_completeness_problems(&[v3.clone()]).is_empty());
        let dir = temp_test_dir("legacy-v3");
        let v3_path = dir.join("legacy-v3.jsonl");
        write_rows(&v3_path, &[v3]);
        let v3_summary = summarize_files(&[v3_path]).unwrap();
        assert!(!v3_summary.failed, "{:?}", v3_summary.failure_reasons);
        assert_eq!(
            v3_summary.runs[0].backend_modes,
            vec!["legacy_unknown".to_string()]
        );

        // Legacy v2 T5 raw duplicated the same pair value on heavy and light.
        // The summary must count the unique pair once (heavy) and zero light.
        let mut heavy = clean_sample("heavy", 100, 50);
        heavy.schema = SAMPLE_SCHEMA_V2.into();
        heavy.verify_required = None;
        heavy.backend_mode = None;
        heavy.pair_metrics_owner = None;
        heavy.run_rows_expected = None;
        heavy.run_row_ordinal = None;
        heavy.config = "T5-miss".into();
        heavy.task_id = "T5-miss-000000-heavy".into();
        heavy.cache_expectation = Some("miss_required".into());
        heavy.cache_expected_ok = Some(true);
        heavy.pair_complete_us = Some(900);
        heavy.pair_arrival_offset_us = Some(100);
        heavy.pair_arrival_planned_offset_us = Some(100);
        let mut light = heavy.clone();
        light.class = "light".into();
        light.task_id = "T5-miss-000000-light".into();
        light.expected_images = 0;
        light.cache_eligible = false;
        light.cache_expectation = Some("ineligible".into());
        light.cache_expected_ok = None;
        light.cache_hits_delta = 0;
        light.cache_misses_delta = 0;
        light.cache_inserts_delta = 0;
        light.cache_evictions_delta = 0;
        assert_eq!(light.pair_complete_us, Some(900));

        let summary = summarize_run(&[heavy, light], "run-1", "T5-miss");
        assert!(!summary.failed, "{:?}", summary.failure_reasons);
        let heavy_class = summary.classes.get("heavy").expect("heavy class");
        let light_class = summary.classes.get("light").expect("light class");
        assert_eq!(heavy_class.pair_complete_us.n, 1);
        assert_eq!(heavy_class.pair_complete_us.p50, Some(900));
        assert_eq!(heavy_class.pair_arrival_offset_us.n, 1);
        assert_eq!(light_class.pair_complete_us.n, 0);
        assert_eq!(light_class.pair_arrival_offset_us.n, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
