//! `hr-host`: the HyperReactor host process.
//!
//! Reads one configuration file, assembles the kernel, the device adapter,
//! the model transport, the programs, the panel and the JSONL sink, registers
//! the configured Triggers and runs the host loop until it is stopped.
//!
//! ```text
//! hr-host --config <path> [--headless|--headed] [--panel-port N] [--self-test]
//! hr-host voice-query --config <host.json> --transcript <text> --utterance-id <ID> [...]
//! hr-host --audit-journal-check <existing-path> [--audit-journal-max-bytes N]
//! hr-host --audit-journal-read <existing-path> [--audit-journal-after-seq N] [--audit-journal-limit M] [--audit-journal-max-bytes N]
//!        [--audit-journal-kind KIND] [--audit-journal-round N] [--audit-journal-failures-only] [--audit-journal-trigger LABEL]
//!        [--audit-journal-trigger-kernel N] [--audit-journal-trigger-slot N] [--audit-journal-trigger-generation N]
//! hr-host goals <apply|verify|status> --db <path> --operator <name> ...
//! hr-host privacy <label-node|label-item|project-visible|show-projection> ...
//! ```
//!
//! Exit codes: `0` normal stop, `1` runtime failure, `2` configuration error,
//! `3` emergency stop.
//!
//! Ctrl-C stops gracefully: the host stops firing, drains the rounds in
//! flight, releases every held key and button, flushes the event sink and
//! closes the panel. Ctrl-Break and the panel's `POST /estop` are emergency
//! stops. A model key is read from the environment variable or the key file
//! the configuration names; it never reaches a log line, the event stream, the
//! panel, the command line, a child process or an error message.
//!
//! Every component the process starts is torn down in reverse order when the
//! process leaves, including the paths where assembly fails after the device
//! is already running.

#[cfg(feature = "sqlite")]
#[path = "../goals_cli.rs"]
mod goals_cli;
#[path = "../audio_request_cli.rs"]
mod audio_request_cli;
#[path = "../voice_query_cli.rs"]
mod voice_query_cli;

use hyperreactor_kernel::{
    Handle, Rights,
    adapter::{StdioAdapter, StdioOptions},
    host::{
        Clock, Host, HostDeps, StopHandle,
        config::{ConfigError, DeviceKind, HostConfig, KeySource, PlannedTrigger, Resolved, ResolvedModel},
        device_bridge::{BridgeStats, NullOutput},
        program::{ProgramRegistry, ProgramRunner},
    },
    obs::{
        EstopHandler, EstopRequest, EventBus, EventKind, JsonlSink, JsonlSinkConfig, PanelServer,
        PanelServerConfig, Projection, ProjectionConfig, RunManifest, SinkPump, manifest_path, new_run_id,
        valid_run_id, write_manifest,
    },
    operator::{OperatorRuntime, OperatorStartError, read_operator_token_file, wipe_operator_secret},
    transport::{
        ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    tools::Status as StreamStatus,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, atomic::Ordering};
use std::time::{Duration, Instant};

/// Normal stop.
const EXIT_OK: i32 = 0;
/// The process could not start or lost what it needs while running.
const EXIT_RUNTIME: i32 = 1;
/// The configuration or the command line is wrong.
const EXIT_CONFIG: i32 = 2;
/// Emergency stop.
const EXIT_ESTOP: i32 = 3;
/// `hr-host audio-file` diagnostic: invalid/oversized input, chunk/output limit or output failure.
const EXIT_AUDIO_DIAGNOSTIC: i32 = 4;

/// How long `--self-test` runs before it stops gracefully.
const SELF_TEST_SECONDS: u64 = 8;
/// Longest a graceful stop waits for the rounds in flight.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest a graceful stop waits for the release receipt.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest an emergency stop waits for the device to answer.
const ESTOP_SETTLE: Duration = Duration::from_secs(2);
/// Largest key file the process reads.
const MAX_KEY_BYTES: u64 = 64 * 1024;
/// How often the loop polls a deployer while it deploys or has calls in
/// flight. The deployer's own threads do the work; this is the loop's
/// deadline, not a spin.
const MANAGED_POLL_US: u64 = 50_000;
/// Longest a managed round stays open on the host side when the configuration
/// sets no program call timeout.
const MANAGED_ROUND_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest the loop sleeps when nothing is due: a wake that raced with the
/// wait costs at most this much.
const IDLE_RECHECK: Duration = Duration::from_secs(1);
/// Longest a self-test waits for a managed program to deploy before it gives
/// up. The self-test's own window starts once every Trigger is registered.
const READY_TIMEOUT: Duration = Duration::from_secs(120);
/// Consecutive steps taken without waiting because a Kernel Program stream
/// was terminal. A host that cannot settle it falls back to waiting.
const MAX_IMMEDIATE_STEPS: u32 = 3;
/// How long the adapter may take to answer `hello`. The first exchange is
/// dominated by the adapter starting a browser. An adapter that dies is
/// reported at once through its closed pipe, so this bound only decides how
/// long a slow but alive adapter may take; a device that never answers still
/// fails, with `HelloTimeout` and the limit in the message.
const DEVICE_HELLO_SECONDS: u64 = 60;
/// How long the adapter may take to leave after `bye`. The adapter closes
/// its browser and kills what is left of it before it exits, and gives itself
/// 30 seconds for that; killing it earlier would leave the browser behind.
const DEVICE_SHUTDOWN_SECONDS: u64 = 45;

const USAGE: &str = "usage: hr-host --config <path> [--headless|--headed] [--panel-port N] [--run-id ID] [--self-test] [--capture-model-text PATH]\n       hr-host --config <path> --operator-port N --operator-token-file PATH --operator-actor NAME (explicit opt-in local operator endpoint)\n       hr-host --config <path> --operator-port N --operator-token-file PATH --operator-actor NAME --operator-harness --self-test (diagnostic recorded-device harness)\n       hr-host --config <path> --recovery-check [--recovery-resume | --recovery-receipts]\n       hr-host --audit-journal-check <existing-path> [--audit-journal-max-bytes N]\n       hr-host --audit-journal-read <existing-path> [--audit-journal-after-seq N] [--audit-journal-limit M<=1000] [--audit-journal-max-bytes N]\n              [--audit-journal-kind KIND] [--audit-journal-round N] [--audit-journal-failures-only] [--audit-journal-trigger LABEL]\n              [--audit-journal-trigger-kernel N] [--audit-journal-trigger-slot N] [--audit-journal-trigger-generation N]\n       hr-host audio-file <path> [--max-chunk-bytes N]\n       hr-host audio-request --config <host.json> --wav <local.wav> --trigger <T#> --channel <channel> [--feed N] [--max-chunk-bytes N]\n       hr-host goals <apply|verify|status> --db <path> --operator <name> ... (see hr-host goals --help)\n       hr-host privacy label-node <existing-archive.sqlite> <node> [--add security,privacy,health] [--remove ...]\n       hr-host privacy label-item <existing-archive.sqlite> <node> <zero-based-pos> [--add ...] [--remove ...]\n       hr-host privacy project-visible <existing-archive.sqlite> <source-node> --allowed none|security,privacy,health --marker <explicit-redaction-marker>\n       hr-host privacy show-projection <existing-archive.sqlite> <projection-node> --allowed none|security,privacy,health";

/// The command line.
#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    config: Option<PathBuf>,
    headless: Option<bool>,
    panel_port: Option<u16>,
    /// Diagnostic-only recorded-device harness for the explicit operator plane.
    /// Requires the complete operator opt-in and --self-test; never a browser path.
    operator_harness: bool,
    /// Explicit local operator-plane opt-in: all three operator options are
    /// required together. Absence of `operator_port` binds no operator socket.
    operator_port: Option<u16>,
    /// Local file containing the high-entropy operator token; never argv.
    operator_token_file: Option<PathBuf>,
    /// Bounded ASCII actor label passed to `authorize_any_task_operator`.
    operator_actor: Option<String>,
    /// Reproduce a recorded run: kept in the manifest and both host events.
    run_id: Option<String>,
    self_test: bool,
    /// Write the latest bounded free-text model proposal to this explicit local path.
    capture_model_text: Option<PathBuf>,
    /// One-shot recovery probe: use a deterministic in-process recording device,
    /// print the restored report/status JSON and exit instead of running the loop.
    recovery_check: bool,
    /// With `--recovery-check`, explicitly resume every paused restored Trigger
    /// before printing the post-resume status (same API an embedding host uses).
    recovery_resume: bool,
    /// With pure `--recovery-check` (never with `--recovery-resume`), add the
    /// bounded read-only raw persisted device-record projection.
    recovery_receipts: bool,
    /// Read-only operator check of an explicit existing durable audit journal.
    /// Never starts a Host or creates an empty file; prints a JSON summary.
    audit_journal_check: Option<PathBuf>,
    /// Optional configured-style cap for `--audit-journal-check`/`--audit-journal-read` (1024..=64MiB).
    audit_journal_max_bytes: Option<u64>,
    /// Read-only paginated redacted-events view of an explicit existing audit journal.
    audit_journal_read: Option<PathBuf>,
    /// Return entries with journal_seq strictly greater than this (default 0).
    audit_journal_after_seq: Option<u64>,
    /// Page size 1..=1000 (default 1000).
    audit_journal_limit: Option<u64>,
    /// Optional exact filter on already-redacted AuditRecord.kind (safe ASCII token <=64).
    audit_journal_kind: Option<String>,
    /// Optional exact numeric AuditRecord.round filter (u64; absent round never matches).
    audit_journal_round: Option<u64>,
    /// Optional boolean filter selecting only validated AuditRecord.failure==true.
    audit_journal_failures_only: bool,
    /// Optional exact canonical human trigger label (`T<n>` or `T<n>.<g>=2..`).
    audit_journal_trigger: Option<String>,
    /// Optional exact numeric `TriggerRef.kernel` filter (u64; AND with other filters).
    audit_journal_trigger_kernel: Option<u64>,
    /// Optional exact numeric `TriggerRef.slot` filter (raw 0-based handle slot; T<n> is slot n-1).
    audit_journal_trigger_slot: Option<u64>,
    /// Optional exact numeric `TriggerRef.generation` filter (u64; label T1.2 is generation 2).
    audit_journal_trigger_generation: Option<u64>,
    /// `hr-host privacy ...`: explicit host-only P05 operator commands; never
    /// combined with Host/model/device/network startup.
    privacy_cli: Option<Vec<String>>,

    /// `hr-host audio-file <path>`: read-only local WAV diagnostic using the
    /// public bounded `AudioFileStream`; never starts Host/model/device/network.
    audio_file: Option<PathBuf>,
    /// Optional per-chunk raw-byte bound for `audio-file` (default 16 KiB, max 64 KiB).
    audio_max_chunk_bytes: Option<usize>,
}

/// Holds a token read from disk until the explicitly enabled runtime takes it.
/// Any early return in hr-host (prepare/device/Host failures) drops this guard
/// and wipes the buffer rather than releasing it as-is.
struct PendingOperatorCredentials {
    port: u16,
    actor: String,
    token: Vec<u8>,
}

impl Drop for PendingOperatorCredentials {
    fn drop(&mut self) {
        wipe_operator_secret(&mut self.token);
    }
}

/// `Ok(None)` means `--help` was asked for.
fn parse_args(argv: impl Iterator<Item = String>) -> Result<Option<Args>, String> {
    let mut args = Args::default();
    let mut argv = argv.peekable();
    if argv.peek().map(String::as_str) == Some("audio-file") {
        argv.next();
        let path = argv.next().ok_or("audio-file needs a local WAV path")?;
        args.audio_file = Some(PathBuf::from(path));
        while let Some(arg) = argv.next() {
            match arg.as_str() {
                "--help" | "-h" => return Ok(None),
                "--max-chunk-bytes" => {
                    if args.audio_max_chunk_bytes.is_some() {
                        return Err("--max-chunk-bytes may be given only once".to_owned());
                    }
                    let value = argv.next().ok_or("--max-chunk-bytes needs a byte count")?;
                    args.audio_max_chunk_bytes = Some(
                        value
                            .parse::<usize>()
                            .map_err(|_| format!("`{value}` is not a byte count"))?,
                    );
                }
                other => return Err(format!("unknown argument `{other}` for audio-file")),
            }
        }
        return Ok(Some(args));
    }
    if argv.peek().map(String::as_str) == Some("privacy") {
        argv.next();
        let rest: Vec<String> = argv.collect();
        if rest.first().is_some_and(|arg| arg == "--help" || arg == "-h") { return Ok(None); }
        args.privacy_cli = Some(rest);
        return Ok(Some(args));
    }
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(None),
            "--config" => {
                args.config = Some(PathBuf::from(argv.next().ok_or("--config needs a path")?));
            }
            "--headless" => args.headless = Some(true),
            "--headed" => args.headless = Some(false),
            "--panel-port" => {
                let value = argv.next().ok_or("--panel-port needs a port")?;
                args.panel_port = Some(
                    value
                        .parse()
                        .map_err(|_| format!("`{value}` is not a port"))?,
                );
            }
            "--operator-port" => {
                if args.operator_port.is_some() {
                    return Err("--operator-port may be given only once".to_owned());
                }
                let value = argv.next().ok_or("--operator-port needs a port")?;
                args.operator_port = Some(
                    value.parse::<u16>()
                        .map_err(|_| format!("`{value}` is not an operator port"))?,
                );
            }
            "--operator-token-file" => {
                if args.operator_token_file.is_some() {
                    return Err("--operator-token-file may be given only once".to_owned());
                }
                args.operator_token_file = Some(PathBuf::from(argv.next().ok_or("--operator-token-file needs a path")?));
            }
            "--operator-actor" => {
                if args.operator_actor.is_some() {
                    return Err("--operator-actor may be given only once".to_owned());
                }
                args.operator_actor = Some(argv.next().ok_or("--operator-actor needs an actor label")?);
            }
            "--run-id" => {
                let id = argv.next().ok_or("--run-id needs an id")?;
                if !valid_run_id(&id) {
                    return Err(format!(
                        "`{id}` is not a run id (use 1-128 letters, digits, `-`, `_`, `.` or `:`)"
                    ));
                }
                args.run_id = Some(id);
            }
            "--operator-harness" => args.operator_harness = true,
            "--self-test" => args.self_test = true,
            "--capture-model-text" => {
                args.capture_model_text = Some(PathBuf::from(
                    argv.next().ok_or("--capture-model-text needs a path")?,
                ));
            }
            "--recovery-check" => args.recovery_check = true,
            "--recovery-resume" => args.recovery_resume = true,
            "--recovery-receipts" => args.recovery_receipts = true,
            "--audit-journal-check" => args.audit_journal_check = Some(PathBuf::from(argv.next().ok_or("--audit-journal-check needs a path")?)),
            "--audit-journal-max-bytes" => {
                let value = argv.next().ok_or("--audit-journal-max-bytes needs a byte count")?;
                args.audit_journal_max_bytes = Some(value.parse().map_err(|_| format!("`{value}` is not a byte count"))?);
            }
            "--audit-journal-read" => {
                if args.audit_journal_read.is_some() { return Err("--audit-journal-read may be given only once".to_owned()); }
                args.audit_journal_read = Some(PathBuf::from(argv.next().ok_or("--audit-journal-read needs a path")?));
            }
            "--audit-journal-after-seq" => {
                if args.audit_journal_after_seq.is_some() { return Err("--audit-journal-after-seq may be given only once".to_owned()); }
                let value = argv.next().ok_or("--audit-journal-after-seq needs a sequence number")?;
                args.audit_journal_after_seq = Some(value.parse().map_err(|_| "invalid --audit-journal-after-seq count".to_owned())?);
            }
            "--audit-journal-limit" => {
                if args.audit_journal_limit.is_some() { return Err("--audit-journal-limit may be given only once".to_owned()); }
                let value = argv.next().ok_or("--audit-journal-limit needs a page size")?;
                args.audit_journal_limit = Some(value.parse().map_err(|_| "invalid --audit-journal-limit count".to_owned())?);
            }
            "--audit-journal-kind" => {
                if args.audit_journal_kind.is_some() { return Err("--audit-journal-kind may be given only once".to_owned()); }
                let value = argv.next().ok_or("--audit-journal-kind needs an exact redacted kind")?;
                if !valid_audit_kind_filter(&value) { return Err("invalid --audit-journal-kind exact redacted kind".to_owned()); }
                args.audit_journal_kind = Some(value);
            }
            "--audit-journal-round" => {
                if args.audit_journal_round.is_some() { return Err("--audit-journal-round may be given only once".to_owned()); }
                let value = argv.next().ok_or("--audit-journal-round needs a numeric round")?;
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) { return Err("invalid --audit-journal-round numeric".to_owned()); }
                args.audit_journal_round = Some(value.parse().map_err(|_| "invalid --audit-journal-round numeric".to_owned())?);
            }
            "--audit-journal-failures-only" => {
                if args.audit_journal_failures_only { return Err("--audit-journal-failures-only may be given only once".to_owned()); }
                args.audit_journal_failures_only = true;
            }
            "--audit-journal-trigger" => {
                if args.audit_journal_trigger.is_some() { return Err("--audit-journal-trigger may be given only once".to_owned()); }
                let value = argv.next().ok_or("--audit-journal-trigger needs a canonical trigger label")?;
                if !valid_audit_trigger_filter(&value) { return Err("invalid --audit-journal-trigger canonical label (T<n> or T<n>.<g> with g>=2)".to_owned()); }
                args.audit_journal_trigger = Some(value);
            }
            "--audit-journal-trigger-kernel" => {
                if args.audit_journal_trigger_kernel.is_some() { return Err("--audit-journal-trigger-kernel may be given only once".to_owned()); }
                let value = argv.next().ok_or("--audit-journal-trigger-kernel needs a numeric kernel id")?;
                args.audit_journal_trigger_kernel = Some(parse_audit_decimal_u64("--audit-journal-trigger-kernel", &value)?);
            }
            "--audit-journal-trigger-slot" => {
                if args.audit_journal_trigger_slot.is_some() { return Err("--audit-journal-trigger-slot may be given only once".to_owned()); }
                let value = argv.next().ok_or("--audit-journal-trigger-slot needs a numeric slot")?;
                args.audit_journal_trigger_slot = Some(parse_audit_decimal_u64("--audit-journal-trigger-slot", &value)?);
            }
            "--audit-journal-trigger-generation" => {
                if args.audit_journal_trigger_generation.is_some() { return Err("--audit-journal-trigger-generation may be given only once".to_owned()); }
                let value = argv.next().ok_or("--audit-journal-trigger-generation needs a numeric generation")?;
                args.audit_journal_trigger_generation = Some(parse_audit_decimal_u64("--audit-journal-trigger-generation", &value)?);
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(Some(args))
}

/// Why the host loop ended.
enum Outcome {
    /// Ctrl-C or the self-test deadline.
    Stopped,
    /// Ctrl-Break, the panel, or the device itself.
    Estop(String),
    /// The device process is gone.
    DeviceLost,
    /// Something the host was driving failed.
    Failed(String),
}

/// How a graceful stop ended.
enum Drain {
    /// Nothing was in flight, or everything finished.
    Drained,
    /// Work remains or the device did not confirm the final release.
    Incomplete,
    /// An emergency stop arrived while draining.
    Estopped(String),
    /// The device went away while draining.
    DeviceLost,
}

/// The clock of the host process: monotonic microseconds since the process
/// started, offset by `clock.start_us`.
struct ProcessClock {
    origin: Instant,
    start_us: u64,
}

impl ProcessClock {
    fn new(start_us: u64) -> Arc<Self> {
        Arc::new(Self {
            origin: Instant::now(),
            start_us,
        })
    }
}

impl Clock for ProcessClock {
    fn now_us(&self) -> u64 {
        self.start_us
            .saturating_add(u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX))
    }
}

#[derive(Default)]
struct SignalState {
    graceful: bool,
    estop: Option<String>,
}

/// Stop requests from outside the host loop: the console and the panel.
///
/// The lock orders step admission and requests, never the step itself.
/// Emergency requests interrupt an admitted step through the Host handle.
/// Graceful shutdown lets that step finish before draining existing work.
struct Signals {
    state: Mutex<SignalState>,
    stop: OnceLock<StopHandle>,
}

impl Signals {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SignalState::default()),
            stop: OnceLock::new(),
        })
    }

    /// The handle a request wakes, once the host exists.
    fn attach(&self, stop: StopHandle) {
        let _ = self.stop.set(stop);
    }

    fn graceful(&self) {
        let mut state = self.lock();
        state.graceful = true;
        if let Some(stop) = self.stop.get() {
            stop.wake();
        }
    }

    fn estop(&self, reason: impl Into<String>) {
        let mut state = self.lock();
        if state.estop.is_none() {
            state.estop = Some(reason.into());
        }
        if let (Some(stop), Some(reason)) = (self.stop.get(), state.estop.as_deref()) {
            stop.stop_with_reason(reason);
        }
    }

    fn take_request(&self) -> Option<SignalState> {
        let mut state = self.lock();
        (state.graceful || state.estop.is_some()).then(|| std::mem::take(&mut *state))
    }

    fn step(&self, host: &mut Host, now: u64) -> Option<SignalState> {
        if let Some(request) = self.take_request() {
            return Some(request);
        }
        host.step(now);
        // Do not let a racing graceful request hide a terminal cause.
        if host.is_estopped() {
            return None;
        }
        self.take_request()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SignalState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Console control events. Windows only; no dependency carries them.
#[cfg(windows)]
mod console {
    use super::Signals;
    use std::sync::{Arc, OnceLock};

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    static SIGNALS: OnceLock<Arc<Signals>> = OnceLock::new();

    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }

    /// Runs on a thread the system injects: it only sets a flag and wakes the
    /// host loop.
    unsafe extern "system" fn on_control(event: u32) -> i32 {
        let Some(signals) = SIGNALS.get() else {
            return 0;
        };
        match event {
            CTRL_C_EVENT => signals.graceful(),
            CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => {
                signals.estop("console control")
            }
            _ => return 0,
        }
        1
    }

    pub fn install(signals: Arc<Signals>) -> bool {
        let _ = SIGNALS.set(signals);
        // SAFETY: the handler is a plain `extern "system"` function and stays
        // installed for the life of the process.
        unsafe { SetConsoleCtrlHandler(Some(on_control), 1) != 0 }
    }
}

/// A model key. Never formatted, logged or copied into an error.
struct SecretKey(#[cfg_attr(not(feature = "ureq"), allow(dead_code))] String);

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretKey([redacted])")
    }
}

/// One step of a scripted model.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ScriptStep {
    Text { text: String },
    Reasoning { text: String },
    ItemAdded { item: Value },
    ItemDone { item: Value },
    FunctionArgsDelta { call_id: String, delta: String },
    FunctionArgsDone { call_id: String, name: String, arguments: String },
    Completed {
        #[serde(default)]
        usage: Option<Value>,
    },
    Failed { error: String },
    Other { event: String, data: Value },
    Wait { ms: u64 },
    Block,
}

impl ScriptStep {
    fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed { .. } | Self::Failed { .. })
    }
}

impl From<ScriptStep> for Step {
    fn from(step: ScriptStep) -> Self {
        let event = match step {
            ScriptStep::Text { text } => TransportEvent::TextDelta(text),
            ScriptStep::Reasoning { text } => TransportEvent::ReasoningDelta(text),
            ScriptStep::ItemAdded { item } => TransportEvent::ItemAdded(item),
            ScriptStep::ItemDone { item } => TransportEvent::ItemDone(item),
            ScriptStep::FunctionArgsDelta { call_id, delta } => TransportEvent::FunctionArgsDelta { call_id, delta },
            ScriptStep::FunctionArgsDone { call_id, name, arguments } => {
                TransportEvent::FunctionArgsDone { call_id, name, arguments }
            }
            ScriptStep::Completed { usage } => TransportEvent::Completed { usage },
            ScriptStep::Failed { error } => TransportEvent::Failed { error },
            ScriptStep::Other { event, data } => TransportEvent::Other { event, data },
            ScriptStep::Wait { ms } => return Step::Wait(Duration::from_millis(ms)),
            ScriptStep::Block => return Step::Block,
        };
        Step::Event(event)
    }
}

/// The script file of a scripted model.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptFile {
    #[serde(default)]
    repeat: bool,
    scripts: Vec<Vec<ScriptStep>>,
}

impl ScriptFile {
    fn transport(self) -> Result<ScriptedTransport, String> {
        if self.scripts.is_empty() {
            return Err("the script file has no script".to_owned());
        }
        for (index, script) in self.scripts.iter().enumerate() {
            match script.last() {
                Some(last) if last.is_terminal() => {}
                _ => return Err(format!("script {index} does not end with `completed` or `failed`")),
            }
        }
        let scripts: Vec<Vec<Step>> = self
            .scripts
            .into_iter()
            .map(|script| script.into_iter().map(Step::from).collect())
            .collect();
        if self.repeat {
            let mut scripts = scripts;
            if scripts.len() != 1 {
                return Err("a repeating script file holds exactly one script".to_owned());
            }
            return Ok(ScriptedTransport::repeating(scripts.remove(0)));
        }
        Ok(ScriptedTransport::new(scripts))
    }
}

/// Everything the process must read or resolve before it starts anything.
struct Prepared {
    device: Command,
    model: Option<Arc<dyn ModelTransport + Send + Sync>>,
    jsonl: Option<PathBuf>,
    managed: Vec<(String, String)>,
}

fn resolve(base: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() { path.to_path_buf() } else { base.join(path) }
}

/// Resolve a browser runtime path without turning the ordinary `node` command
/// into a config-directory lookup. A bare executable name deliberately keeps
/// normal PATH resolution, while an explicit relative or absolute path is
/// anchored just like the adapter and page paths.
fn resolve_browser_node(base: &Path, node: &str) -> PathBuf {
    let path = Path::new(node);
    if path.is_absolute()
        || path
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        resolve(base, node)
    } else {
        path.to_path_buf()
    }
}

/// A path without the `\\?\` prefix `canonicalize` adds on Windows. Child
/// programs such as Node.js do not accept that prefix on their command line.
fn plain_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.starts_with("UNC\\") => PathBuf::from(format!(r"\\{}", &rest[4..])),
        Some(rest) => PathBuf::from(rest),
        None => path.to_path_buf(),
    }
}

/// A path as an operator sees it: without the `\\?\` prefix.
fn display_path(path: &Path) -> String {
    plain_path(path).to_string_lossy().into_owned()
}

/// The page the adapter opens. A value without a scheme is a local file.
fn page_url(base: &Path, url: &str) -> Result<String, String> {
    let url = url.trim();
    if url.contains("://") || url.starts_with("file:") || url.starts_with("about:") || url.starts_with("data:") {
        return Ok(url.to_owned());
    }
    let path = resolve(base, url);
    if !path.is_file() {
        return Err(format!("`{}` is not a file", path.display()));
    }
    let text = path.to_string_lossy().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    let mut out = String::from("file:///");
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => out.push(byte as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    Ok(out)
}

/// Read the key from the source the configuration names. The value never
/// appears in the error.
fn read_key(source: &KeySource, base: &Path) -> Result<SecretKey, ConfigError> {
    match source {
        KeySource::Env(name) => {
            let value = std::env::var(name);
            match value {
                Ok(value) if !value.trim().is_empty() => Ok(SecretKey(value.trim().to_owned())),
                Ok(_) => Err(ConfigError::new("model.key_env", format!("environment variable `{name}` is empty"))),
                Err(_) => Err(ConfigError::new(
                    "model.key_env",
                    format!("environment variable `{name}` is not set"),
                )),
            }
        }
        KeySource::File(path) => {
            let path = resolve(base, path);
            let read = || -> std::io::Result<String> {
                let meta = std::fs::metadata(&path)?;
                if !meta.is_file() {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
                }
                if meta.len() > MAX_KEY_BYTES {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the file is too large"));
                }
                std::fs::read_to_string(&path)
            };
            match read() {
                Ok(value) if !value.trim().is_empty() => Ok(SecretKey(value.trim().to_owned())),
                Ok(_) => Err(ConfigError::new("model.key_file", format!("`{}` is empty", path.display()))),
                Err(error) => Err(ConfigError::new(
                    "model.key_file",
                    format!("cannot read `{}`: {error}", path.display()),
                )),
            }
        }
    }
}

#[cfg(feature = "ureq")]
fn http_transport(
    provider: hyperreactor_kernel::transport::ProviderConfig,
    key: &SecretKey,
) -> Result<Arc<dyn ModelTransport + Send + Sync>, ConfigError> {
    let transport = hyperreactor_kernel::transport::HttpTransport::ureq(provider, &key.0);
    Ok(Arc::new(transport))
}

#[cfg(not(feature = "ureq"))]
fn http_transport(
    _provider: hyperreactor_kernel::transport::ProviderConfig,
    _key: &SecretKey,
) -> Result<Arc<dyn ModelTransport + Send + Sync>, ConfigError> {
    Err(ConfigError::new(
        "model.kind",
        "this build has no HTTP transport; rebuild with the `ureq` feature or use a scripted model",
    ))
}

type SharedModel = Arc<dyn ModelTransport + Send + Sync>;

fn prepare_transport(model: &ResolvedModel, base: &Path, key: Option<SecretKey>) -> Result<SharedModel, ConfigError> {
    match model {
        ResolvedModel::Http { provider, .. } => {
            http_transport(provider.clone(), &key.expect("HTTP route has a prepared key"))
        }
        ResolvedModel::Script { path, .. } => {
            let file = resolve(base, path);
            let scripted = std::fs::read_to_string(&file)
                .map_err(|error| format!("cannot read `{}`: {error}", file.display()))
                .and_then(|text| serde_json::from_str::<ScriptFile>(&text).map_err(|error| format!("invalid script: {error}")))
                .and_then(ScriptFile::transport)
                .map_err(|why| ConfigError::new("model.path", why))?;
            Ok(Arc::new(scripted))
        }
    }
}

fn prepare_models(resolved: &Resolved, base: &Path) -> Result<Option<SharedModel>, ConfigError> {
    use hyperreactor_kernel::transport::{ModelCapabilities, ModelRoute, ModelRouter, ModelRule, ProviderConfig};

    let Some(primary) = &resolved.model else { return Ok(None) };
    let entries = std::iter::once((primary, ModelCapabilities::legacy()))
        .chain(resolved.model_routes.iter().map(|(model, caps)| (model, *caps)));
    // Snapshot all keys first. Several approved models may use the same
    // variable. Scrub even on failure, before constructing any transport.
    let prepared: Vec<_> = entries.map(|(model, caps)| {
        let key = match model {
            ResolvedModel::Http { key, .. } => read_key(key, base).map(Some),
            ResolvedModel::Script { .. } => Ok(None),
        };
        (model, caps, key)
    }).collect();
    for (model, _, _) in &prepared {
        if let ResolvedModel::Http { key: KeySource::Env(name), .. } = model {
            // SAFETY: startup is still single-threaded. No adapter, worker
            // or transport has been started.
            unsafe { std::env::remove_var(name) };
        }
    }
    let mut routes = Vec::new();
    for (index, (model, capabilities, key)) in prepared.into_iter().enumerate() {
        let transport = key.and_then(|key| prepare_transport(model, base, key)).map_err(|mut error| {
            if index > 0 {
                error.path = format!("model_routes[{}].{}", index - 1, error.path);
            }
            error
        })?;
        if resolved.model_routes.is_empty() {
            return Ok(Some(transport));
        }
        let mut provider = match model {
            ResolvedModel::Http { provider, .. } => provider.clone(),
            ResolvedModel::Script { provider, .. } => ProviderConfig {
                name: provider.clone(),
                endpoint: String::new(),
                accept_event_stream: false,
                send_tools: true,
                max_output_tokens: None,
                models: None,
                connect_timeout: Duration::ZERO,
                response_timeout: Duration::ZERO,
                stream_timeout: Duration::ZERO,
                idle_timeout: None,
                idle_connection_age: Duration::ZERO,
            },
        };
        // A preset may know other models, and a custom endpoint may allow
        // every model. Neither expands the operator's registered pair.
        provider.models = Some(vec![ModelRule {
            name: model.model().to_owned(),
            efforts: model.allowed_efforts().to_vec(),
        }]);
        routes.push(ModelRoute::new(provider, capabilities, transport));
    }
    Ok(Some(Arc::new(ModelRouter::new(routes))))
}

fn browser_command(config: &HostConfig, base: &Path, errors: &mut Vec<ConfigError>) -> Command {
    let adapter = resolve(base, &config.device.adapter);
    if !adapter.is_file() {
        errors.push(ConfigError::new(
            "device.adapter",
            format!("`{}` is not a file", adapter.display()),
        ));
    }
    if cfg!(windows)
        && adapter
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("firefox-adapter.mjs"))
    {
        errors.push(ConfigError::new(
            "device.adapter",
            "capability_unavailable: firefox_host_job; the Firefox adapter is refused before spawn until Windows Host Job compatibility is verified",
        ));
    }
    let url = match page_url(base, &config.device.url) {
        Ok(url) => Some(url),
        Err(why) => {
            errors.push(ConfigError::new("device.url", why));
            None
        }
    };
    let mut adapter_args = vec![adapter.to_string_lossy().into_owned()];
    if let Some(url) = url {
        adapter_args.push("--url".to_owned());
        adapter_args.push(url);
    }
    if config.device.headless {
        adapter_args.push("--headless".to_owned());
    }
    if let Some(dir) = &config.device.user_data_dir {
        adapter_args.push("--user-data-dir".to_owned());
        adapter_args.push(resolve(base, dir).to_string_lossy().into_owned());
    }
    if let Some(channel) = &config.device.channel {
        adapter_args.push("--channel".to_owned());
        adapter_args.push(channel.clone());
    }
    for root in &config.device.allow_roots {
        adapter_args.push("--allow-root".to_owned());
        adapter_args.push(resolve(base, root).to_string_lossy().into_owned());
    }
    for origin in &config.device.allow_origins {
        adapter_args.push("--allow-origin".to_owned());
        adapter_args.push(origin.clone());
    }
    if let Some(viewport) = &config.device.viewport {
        adapter_args.push("--viewport".to_owned());
        adapter_args.push(viewport.clone());
    }
    if let Some(scale) = config.device.device_scale_factor {
        adapter_args.push("--device-scale-factor".to_owned());
        adapter_args.push(scale.to_string());
    }

    let node = resolve_browser_node(base, &config.device.node);
    let mut command = Command::new(node);
    command.args(adapter_args);
    command
}

/// A local operator selects a trusted device at startup. Model and Trigger
/// inputs never participate in command construction.
fn stdio_command(argv: &[String], base: &Path) -> Result<Command, ConfigError> {
    let invalid = || ConfigError::new("device.command", "expected an executable file relative to the config or an absolute file path");
    let (program, args) = argv.split_first().ok_or_else(invalid)?;
    let path = resolve(base, program);
    #[cfg(windows)]
    if !local_device_path(&path) { return Err(invalid()); }
    let program = path.canonicalize().map_err(|_| invalid())?;
    if !program.is_file() { return Err(invalid()); }
    #[cfg(windows)]
    if !local_device_path(&program) || !program.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
        return Err(ConfigError::new("device.command", "a Windows device must be an executable (.exe) file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if program.metadata().map_err(|_| invalid())?.permissions().mode() & 0o111 == 0 {
            return Err(invalid());
        }
    }
    let mut command = Command::new(program);
    command.args(args).current_dir(base).env_clear();
    // Pass runtime directories, locale and display selection only. Read
    // these after prepare_models has removed configured provider keys.
    for name in [
        "TEMP", "TMP", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TZ",
        "DISPLAY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR",
        #[cfg(windows)] "SystemRoot",
        #[cfg(windows)] "WINDIR",
        // Browser adapters use these directories to locate installed channels.
        #[cfg(windows)] "ProgramFiles",
        #[cfg(windows)] "ProgramFiles(x86)",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    Ok(command)
}

#[cfg(windows)]
fn local_device_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.is_absolute() && matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

fn prepare(config: &HostConfig, resolved: &Resolved, base: &Path) -> Result<Prepared, Vec<ConfigError>> {
    let mut errors = Vec::new();
    let model = match prepare_models(resolved, base) {
        Ok(model) => model,
        Err(error) => {
            errors.push(error);
            None
        }
    };

    let device = match config.device.kind {
        DeviceKind::Browser => Some(browser_command(config, base, &mut errors)),
        DeviceKind::Stdio => match stdio_command(&config.device.command, base) {
            Ok(command) => Some(command),
            Err(error) => {
                errors.push(error);
                None
            }
        },
    };

    let jsonl = match (&config.observability.jsonl, &config.observability.dir) {
        (Some(path), None) => Some(resolve(base, path)),
        (None, Some(dir)) => Some(resolve(base, dir).join(&config.observability.file)),
        _ => None,
    };

    let mut managed = Vec::new();
    if let Some(managed_config) = &config.programs.managed {
        for (index, submission) in managed_config.submissions.iter().enumerate() {
            let file = resolve(base, &submission.source);
            match std::fs::read_to_string(&file) {
                Ok(source) => managed.push((source, submission.language.clone())),
                Err(error) => errors.push(ConfigError::new(
                    format!("programs.managed.submissions[{index}].source"),
                    format!("cannot read `{}`: {error}", file.display()),
                )),
            }
        }
    }

    if let Some(device) = device && errors.is_empty() {
        Ok(Prepared {
            device,
            model,
            jsonl,
            managed,
        })
    } else {
        errors.sort_by(|a, b| a.path.cmp(&b.path));
        Err(errors)
    }
}

/// Registers Triggers and issues their host root grants. The host loop and the
/// managed runner share one registrar.
struct Registrar {
    plan: Vec<PlannedTrigger>,
    handles: BTreeMap<String, Handle>,
    granted: BTreeSet<(usize, usize)>,
    relay_grants: Vec<[String; 2]>,
}

/// Shared by the host loop and the managed runner.
type SharedRegistrar = Arc<Mutex<Registrar>>;

fn registrar(shared: &SharedRegistrar) -> std::sync::MutexGuard<'_, Registrar> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Registrar {
    fn new(plan: Vec<PlannedTrigger>, relay_grants: Vec<[String; 2]>) -> SharedRegistrar {
        Arc::new(Mutex::new(Self {
            plan,
            handles: BTreeMap::new(),
            granted: BTreeSet::new(),
            relay_grants,
        }))
    }

    /// Only managed registrations wait across Host steps. Recovered static
    /// instances already have their exact handles and need no reservation.
    fn reserve_pending(&self, host: &mut Host, errors: &mut Vec<ConfigError>) {
        for trigger in self.plan.iter().filter(|trigger| trigger.managed) {
            if !host.harness_mut().set_registration_pending(trigger.slot, true) {
                errors.push(ConfigError::new(format!("triggers[{}].slot", trigger.index), "pending Trigger slot is not vacant"));
            }
        }
    }

    /// Register one Trigger. Its grants wait until every Trigger they name
    /// exists.
    fn register(&mut self, host: &mut Host, trigger: &PlannedTrigger, now: u64, errors: &mut Vec<ConfigError>) {
        match host.register_planned(trigger, now) {
            Ok(handle) => {
                self.handles.insert(trigger.id.clone(), handle);
            }
            Err(error) => errors.push(ConfigError::new(format!("triggers[{}]", trigger.index), error.to_string())),
        }
    }

    /// Issue every grant whose holder and target are registered.
    fn grants(&mut self, host: &mut Host, now: u64, errors: &mut Vec<ConfigError>) {
        // Consume each operator grant once. A later registration must never
        // re-enable a grant revoked after startup.
        self.relay_grants.retain(|[from, to]| {
            let (Some(&holder), Some(&recipient)) = (self.handles.get(from), self.handles.get(to)) else {
                return true;
            };
            let granted = host.kernel().target(recipient)
                .is_some_and(|entry| host.kernel_mut().set_call_grant(holder, entry, true));
            if !granted {
                errors.push(ConfigError::new("programs.managed.relay_grants", "function grant refused"));
            }
            false
        });
        for trigger in &self.plan {
            for (position, grant) in trigger.grants.iter().enumerate() {
                if self.granted.contains(&(trigger.index, position)) {
                    continue;
                }
                let (Some(holder), Some(target)) = (self.handles.get(&grant.holder), self.handles.get(&grant.target)) else {
                    continue;
                };
                let path = format!("triggers[{}].root_grants[{position}]", trigger.index);
                match host.allow_root(*holder, *target, &grant.op) {
                    Ok(()) => {
                        self.granted.insert((trigger.index, position));
                        for right in &grant.rights {
                            host.bus().emit(
                                now,
                                EventKind::GrantChanged,
                                Some(*target),
                                None,
                                json!({
                                    "holder": grant.holder,
                                    "target": grant.target,
                                    "verb": right.verb.as_str(),
                                    "path": right.path.as_ref().map(ToString::to_string),
                                    "level": grant.level.as_str(),
                                    "action": "granted",
                                    "source": "host",
                                    "cascaded": false,
                                }),
                            );
                        }
                    }
                    Err(error) => errors.push(ConfigError::new(
                        path,
                        format!(
                            "the host cannot grant `{}` on `{}` to `{}`: {error}",
                            grant.op, grant.target, grant.holder
                        ),
                    )),
                }
            }
        }
    }
}

/// Consume this deployment's pending work once. Activation keeps exclusive
/// access to the Host through registration. Cancellation only frees vacancies.
#[cfg(any(windows, test))]
fn take_pending(
    host: &mut Host, pending: &mut BTreeMap<u64, Vec<PlannedTrigger>>, program: u64,
) -> Vec<PlannedTrigger> {
    let triggers = pending.remove(&program).unwrap_or_default();
    for trigger in &triggers {
        host.harness_mut().set_registration_pending(trigger.slot, false);
    }
    triggers
}

#[cfg(test)]
mod pending_registration {
    use super::*;
    use hyperreactor_kernel::{
        entries::{Access, Entry},
        harness::Error,
        host::testing::RecordingDevice,
        programs::{Limits, Policy},
        triggers::Event,
    };
    use std::num::NonZeroUsize;

    const NOW: u64 = 1_000_000;

    fn start(slots: usize) -> (Host, SharedRegistrar) {
        let doc = json!({
            "kernel": {"slots": slots}, "tools": {"enabled": false},
            "device": {"url": "page.html"},
            "model": {"provider": "scripted", "model": "scripted", "kind":"script", "path": "unused.json"},
            "programs": {"managed": {"id_base": 100, "submissions": [
                {"source":"unused.rs","language":"rust","trust":"trusted"}
            ]}},
            "triggers": [
                {"ring":"system","identity":{"scope":"shared"},
                 "source":{"kind":"external","external":{"channel":"admin"}},
                 "target":{"kind":"llm"},"inference":{"protocol":"functions","effort":"none"},
                 "input":{"blocks":[{"kind":"text","text":"manage"}],"tools":{"core":true,"tail":[]}},
                 "limits":{"max_fires":10,"expires_at_us":900000000},
                 "root_grants":[{"holder":"self","target":"self","right":"new"},
                                {"holder":"self","target":"self","right":"copy"},
                                {"holder":"self","target":"self","right":"read"},
                                {"holder":"self","target":"self","right":"commit"},
                                {"holder":"self","target":"self","right":"stop"}]},
                {"source":{"kind":"once","at_ms":0},"limits":{"max_fires":1},
                 "target":{"kind":"program","program":{"id":100,"function":"run"}},
                 "rights":["fire","renew","commit","run"]}
            ]
        });
        let config = HostConfig::from_json_str(&doc.to_string()).unwrap();
        let plan = config.resolve(NOW).unwrap().triggers;
        assert!(plan[1].managed);
        let shared = Registrar::new(plan, vec![]);
        let mut host = Host::new(config, HostDeps::new(Arc::new(RecordingDevice::default())));
        let mut errors = vec![];
        let mut plan = registrar(&shared);
        plan.reserve_pending(&mut host, &mut errors);
        let admin = plan.plan[0].clone();
        plan.register(&mut host, &admin, NOW, &mut errors);
        plan.grants(&mut host, NOW, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        drop(plan);
        (host, shared)
    }

    #[test]
    fn dynamic_children_leave_room_for_the_pending_program() {
        let child = json!({
            "source":{"kind":"external","external":{"channel":"child"}},
            "input":{"blocks":[{"kind":"text","text":"child"}],"tools":{"core":true,"tail":[]}}
        });
        let new = format!("new base {child}");
        for cmd in [new.as_str(), "copy T1", "sleep 50"] {
            for slots in [3, 2] {
                let (mut host, shared) = start(slots);
                let manager = registrar(&shared).handles["T1"];
                let event = Event::ExternalChannel { channel: "admin".into() };
                let mut turn = host.kernel_mut().trigger(manager, event, NOW, || true).unwrap();
                let out = host.harness_mut().tg(&mut turn, cmd, NOW);
                if slots == 3 {
                    let value = out.unwrap();
                    assert_eq!(value.as_str().or(value["id"].as_str()), Some("T3"), "{cmd}");
                } else {
                    assert_eq!(out, Err(Error::Capacity), "{cmd}");
                    assert!(!host.kernel().is_stopped(manager));
                }
                assert!(host.harness().resolve("T2").is_err());
                let one = NonZeroUsize::new(1).unwrap();
                let limits = Limits { concurrency: one, pending_per_trigger: one, default: Policy::Ordered, rights: Rights::ALL };
                assert!(host.kernel_mut().install_program_versioned(100, 1, limits));
                let entry = Entry { access: Access::Concurrent(one), default: Policy::Ordered, rights: Rights::ALL };
                assert!(host.kernel_mut().export(100, "run", entry).is_some());
                let mut plan = registrar(&shared);
                let mut waiting = BTreeMap::from([(100, vec![plan.plan[1].clone()])]);
                let mut errors = vec![];
                for trigger in take_pending(&mut host, &mut waiting, 100) {
                    plan.register(&mut host, &trigger, NOW + 1, &mut errors);
                }
                assert!(errors.is_empty(), "{errors:?}");
                let installed = plan.handles["T2"];
                assert_eq!(host.harness().resolve("T2"), Ok(installed));
                if slots == 2 {
                    assert!(host.kernel_mut().revoke(None, installed, Rights::ALL, |_, _, _| true));
                    assert_eq!(host.harness_mut().tg(&mut turn, "copy T1", NOW + 2), Ok(json!("T2.2")));
                    assert!(!host.kernel_mut().revoke(None, installed, Rights::ALL, |_, _, _| true));
                }
                host.kernel_mut().fail(turn);
            }
        }
    }

    #[test]
    fn cancelling_one_plan_frees_only_its_vacancy_and_never_revokes_a_new_generation() {
        let (mut host, shared) = start(2);
        let plan = registrar(&shared);
        let mut waiting = BTreeMap::from([(100, vec![plan.plan[1].clone()])]);
        let manager = plan.handles["T1"];
        let event = Event::ExternalChannel { channel: "admin".into() };
        let mut turn = host.kernel_mut().trigger(manager, event, NOW, || true).unwrap();
        assert!(take_pending(&mut host, &mut waiting, 101).is_empty());
        assert_eq!(host.harness_mut().tg(&mut turn, "copy T1", NOW), Err(Error::Capacity));
        assert_eq!(take_pending(&mut host, &mut waiting, 100).len(), 1);
        assert_eq!(host.harness_mut().tg(&mut turn, "copy T1", NOW), Ok(json!("T2")));
        let first = host.harness().resolve("T2").unwrap();
        assert!(host.kernel_mut().revoke(None, first, Rights::ALL, |_, _, _| true));
        assert_eq!(host.harness_mut().tg(&mut turn, "copy T1", NOW), Ok(json!("T2.2")));
        let second = host.harness().resolve("T2.2").unwrap();
        assert!(take_pending(&mut host, &mut waiting, 100).is_empty());
        assert!(!host.kernel_mut().revoke(None, first, Rights::ALL, |_, _, _| true));
        assert!(host.kernel().permits(second, Rights::FIRE));
        host.kernel_mut().fail(turn);
    }
}

/// What the host loop needs to know about a managed deployment.
#[derive(Default)]
struct ManagedState {
    /// The deployment has not reached a verdict yet.
    deploying: std::sync::atomic::AtomicBool,
    /// Triggers that still wait for their program.
    waiting: std::sync::atomic::AtomicUsize,
    /// Managed rounds the host side still has open.
    open: std::sync::atomic::AtomicUsize,
    /// The first failure, once one happened.
    failure: Mutex<Option<String>>,
}

impl ManagedState {
    fn fail(&self, message: String) {
        self.deploying.store(false, Ordering::SeqCst);
        let mut failure = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
        if failure.is_none() {
            *failure = Some(message);
        }
    }

    fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// Every configured Trigger is registered and nothing is still deploying.
    fn ready(&self) -> bool {
        !self.deploying.load(Ordering::SeqCst) && self.waiting() == 0
    }
}

/// Managed programs: what the host process does with a deployment.
///
/// T04's `ManagedRunner` owns the deployer and dequeues through it, but it
/// never ends the host-side round: a managed round would stay in the round
/// table for ever. This runner closes that gap. It
///
/// * activates a version the moment it is ready, declares the functions its
///   Triggers name and registers the Triggers that were waiting for it;
/// * adopts every managed round from the host's round table — the deployer
///   owns the turn from the moment the lane releases it — and keeps it open
///   here;
/// * dequeues and pumps the deployer itself, once per step, so that every
///   report reaches it, and ends an open round when its call finished, was
///   isolated, dropped or lost, or when it outlived its deadline;
/// * gives the loop a poll deadline while it deploys or has calls in flight.
#[cfg(windows)]
mod managed_host {
    use super::{ConfigError, ManagedState, Prepared, SharedRegistrar, registrar};
    use hyperreactor_kernel::{
        Handle, Rights,
        contract::Status as TriggerStatus,
        entries::{Access, Entry},
        host::{
            Host,
            config::{HostConfig, PlannedTrigger},
            program::{ManagedRunner, ProgramRunner},
            round::{RoundId, RoundState},
        },
        managed::{CallId, DeployPolicy, Deployer, Phase, Report, Runtime, SubmissionId, TrustLevel},
        obs::EventKind,
        programs::{Limits, Policy},
    };
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::num::NonZeroUsize;
    use std::path::Path;
    use std::sync::{Arc, atomic::Ordering};
    use std::time::Duration;

    /// A managed round whose turn the deployer owns.
    struct OpenRound {
        id: RoundId,
        source: Handle,
        since: u64,
        /// The call the lane released this round as.
        call: Option<CallId>,
        /// Host-owned event reference of the queued invocation. The lane may
        /// release invocations in an order different from the round order
        /// (an ordered source is skipped while it runs, for example), so the
        /// released call is matched to its round by this reference.
        event: u64,
        function: String,
        /// The deadline already asked the deployer to cancel the call.
        cancelling: bool,
        /// The round state moved out of the Host when this runner adopted it.
        /// A successful managed auto-attach mirrors its adopted evidence here,
        /// so the runner can report the same action deadline as the live Turn.
        state: RoundState,
    }

    impl OpenRound {
        fn receipt(&self, program: u64) -> serde_json::Value {
            let mut data = json!({"program": program, "event": self.event, "function": self.function});
            if let Some(call) = self.call {
                data["call"] = json!(call.0);
            }
            data
        }
    }

    pub struct ManagedHost {
        runner: ManagedRunner,
        entries: Option<Vec<(String, Entry)>>,
        registrar: SharedRegistrar,
        inputs: Vec<String>,
        routes: Vec<[String; 2]>,
        registered: usize,
        /// Triggers by the program they wait for.
        pending: BTreeMap<u64, Vec<PlannedTrigger>>,
        activated: BTreeSet<u64>,
        /// The one managed revision this host deploys.
        program: u64,
        /// Rounds the host no longer tracks, oldest first.
        open: VecDeque<OpenRound>,
        /// Longest a round stays open, in microseconds.
        deadline_us: u64,
        now: u64,
        state: Arc<ManagedState>,
    }

    /// Combine the runner's periodic poll with an open round's effective
    /// evidence deadline. `Host::next_wake_us` only offers wake instants
    /// strictly after `now`; a deadline already reached must not suppress the
    /// future poll fallback that settles its queued effects and receipts.
    fn managed_wake_deadline(poll: Option<u64>, evidence: Option<u64>, now: u64) -> Option<u64> {
        let future_evidence = evidence.filter(|at| *at > now);
        match (poll, future_evidence) {
            (Some(poll), Some(evidence)) => Some(poll.min(evidence)),
            (poll, evidence) => poll.or(evidence),
        }
    }

    /// Position of the not-yet-started open round released for `event`, given
    /// each open round's `(event, call_is_some)` pair. The lane may release
    /// invocations out of round order, so the event reference is the identity.
    fn pending_open_round(
        rounds: impl IntoIterator<Item = (u64, bool)>,
        event: u64,
    ) -> Option<usize> {
        for (index, (queued_event, call_started)) in rounds.into_iter().enumerate() {
            if !call_started && queued_event == event {
                return Some(index);
            }
        }
        None
    }

    fn limits() -> Limits {
        Limits {
            concurrency: NonZeroUsize::new(4).expect("4 is not zero"),
            pending_per_trigger: NonZeroUsize::new(128).expect("128 is not zero"),
            default: Policy::Ordered,
            rights: Rights::ALL,
        }
    }

    #[derive(Default)]
    pub struct Delivery {
        plan: Option<hyperreactor_kernel::roi::RoiPlan>,
        reserve: Option<Arc<hyperreactor_kernel::frames::RoiReserve>>,
    }

    /// One bounded inventory and one partition across all startup workers.
    /// These are geometry hints. A stale or unknown shape uses its exact crop.
    pub fn delivery(config: &HostConfig, shared: &SharedRegistrar) -> Delivery {
        use hyperreactor_kernel::{frames::RoiReserve, roi::{Roi, RoiPlan}};
        let Some(managed) = config.programs.managed.as_ref().filter(|m| m.roi_protocol) else {
            return Delivery::default();
        };
        let regions: Vec<_> = registrar(shared).plan.iter()
            .filter(|trigger| trigger.managed)
            .flat_map(|trigger| &trigger.config.capture.feeds)
            .filter_map(|feed| feed.roi)
            .filter_map(|r| Roi::new(r.x, r.y, r.w, r.h))
            .collect();
        let plan = managed.roi_tiles.then(|| RoiPlan::new(&regions)).flatten();
        let inventory = plan.as_ref().map(RoiPlan::inventory).unwrap_or(regions);
        let reserve = RoiReserve::from_hints(inventory).ok().flatten();
        Delivery { plan, reserve }
    }

    /// Build the deployer, submit the source and collect the Triggers that
    /// wait for it. Submission is non-blocking; compiling happens on the
    /// deployer's own threads.
    pub fn build(
        config: &HostConfig,
        prepared: &Prepared,
        index: usize,
        base: &Path,
        shared: SharedRegistrar,
        delivery: &Delivery,
    ) -> Result<(ManagedHost, Arc<ManagedState>), ConfigError> {
        let Some(managed) = &config.programs.managed else {
            return Err(ConfigError::new("programs.managed", "no managed programs are configured"));
        };
        let revision = managed.id_base.checked_add(index as u64)
            .ok_or_else(|| ConfigError::new("programs.managed.id_base", "program id overflow"))?;
        let runtime = match managed.runtime.as_str() {
            "app_container" => Runtime::AppContainer,
            _ => Runtime::TrustedLowIntegrity,
        };
        let root = super::resolve(base, &managed.root);
        // Report an existing artifact early. The deployer independently
        // requires fresh directories, including for direct API callers.
        let artifact = root.join(format!("v{}", revision));
        if artifact.exists() {
            return Err(ConfigError::new(
                "programs.managed.root",
                format!(
                    "{} already holds version {}: a deployment root is used once; point programs.managed.root at a fresh directory or change programs.managed.id_base",
                    root.display(),
                    revision
                ),
            ));
        }
        // The configured call budget is enforced by the host's round deadline
        // first. The deployer's watchdog is the fallback: with its fixed 5 s
        // default, any longer `programs.call_timeout_ms` was silently cut
        // short (a call was isolated as TimedOut at five seconds while the
        // Trigger still held its round). Give the watchdog one second past the
        // configured deadline so the host's own cancellation (reason
        // "deadline") wins and the watchdog still covers a stalled host.
        // Zero keeps the documented five-second default, and the hang grace
        // keeps its default too.
        let mut policy = DeployPolicy::default();
        if config.programs.call_timeout_ms > 0 {
            policy.watchdog.call_timeout =
                Duration::from_millis(config.programs.call_timeout_ms).saturating_add(Duration::from_secs(1));
        }
        let mut deployer = Deployer::new(root, limits(), runtime, revision)
            .map_err(|error| {
                ConfigError::new(
                    "programs.managed.root",
                    format!("cannot prepare the deployment root: {error}"),
                )
            })?
            .with_policy(policy);
        let entries = if let Some(entries) = &managed.submissions[index].entries {
            let mut exports = Vec::with_capacity(entries.len());
            for (i, spec) in entries.iter().enumerate() {
                let entry = spec.resolve().map_err(|reason| ConfigError::new(
                    format!("programs.managed.submissions[{index}].entries[{i}]"), reason,
                ))?;
                exports.push((spec.name.clone(), entry));
            }
            deployer = deployer.with_call_protocol();
            Some(exports)
        } else {
            None
        };
        if managed.roi_protocol {
            deployer = deployer.with_roi_protocol();
            deployer.configure_roi_routes(Vec::new(), Vec::new());
            if managed.roi_relay {
                deployer = deployer.with_roi_relay();
            }
        }
        {
            let (source, language) = &prepared.managed[index];
            deployer
                .submit(source, language, limits(), TrustLevel::Trusted)
                .map_err(|reject| ConfigError::new(format!("programs.managed.submissions[{index}]"), reject.to_string()))?;
        }
        let mut pending: BTreeMap<u64, Vec<PlannedTrigger>> = BTreeMap::new();
        {
            let plan = registrar(&shared);
            for trigger in plan.plan.iter().filter(|trigger| trigger.managed) {
                let program = trigger
                    .config
                    .target
                    .program
                    .as_ref()
                    .map(|program| program.id)
                    .unwrap_or_default();
                if program == revision {
                    pending.entry(program).or_default().push(trigger.clone());
                }
            }
        }
        deployer.set_roi_plan(delivery.plan.clone());
        deployer.set_roi_reserve(delivery.reserve.clone());
        let state = Arc::new(ManagedState::default());
        state.deploying.store(true, Ordering::SeqCst);
        state.waiting.store(pending.values().map(Vec::len).sum(), Ordering::SeqCst);
        let deadline_us = match config.programs.call_timeout_ms {
            0 => super::MANAGED_ROUND_TIMEOUT.as_micros() as u64,
            ms => ms.saturating_mul(1_000),
        };
        Ok((
            ManagedHost {
                runner: ManagedRunner::new(deployer),
                entries,
                registrar: shared,
                inputs: managed.roi_inputs.clone(),
                routes: managed.relay_grants.iter().map(|g| [g.from.clone(), g.to.clone()]).collect(),
                registered: 0,
                pending,
                activated: BTreeSet::new(),
                program: revision,
                open: VecDeque::new(),
                deadline_us,
                now: 0,
                state: state.clone(),
            },
            state,
        ))
    }

    impl ManagedHost {
        fn activate(&mut self, host: &mut Host, id: SubmissionId, now: u64) {
            let triggers = super::take_pending(host, &mut self.pending, id.0);
            if let Err(error) = self.runner.deployer_mut().switch(host.kernel_mut(), id) {
                self.state
                    .fail(format!("managed program {} cannot be activated: {error:?}", id.0));
                return;
            }
            self.activated.insert(id.0);
            self.state.deploying.store(false, Ordering::SeqCst);
            // Explicit tables are closed. Legacy workers keep their
            // existing startup-derived function names and FIFO framing.
            let exports = self.entries.take().unwrap_or_else(|| {
                let plan = registrar(&self.registrar);
                let targets = triggers
                    .iter()
                    .filter_map(|trigger| trigger.config.target.program.as_ref().map(|program| program.function.clone()));
                let blocks = plan.plan.iter().flat_map(|trigger| {
                    trigger.config.input.blocks.iter().filter_map(|block| {
                        let source = block.source.as_deref()?;
                        let (program, function) = source.strip_prefix("program:")?.split_once('.')?;
                        (program.parse::<u64>().ok()? == id.0).then(|| function.to_owned())
                    })
                });
                targets.chain(blocks).collect::<BTreeSet<_>>().into_iter()
                    .map(|name| (name, Entry {
                        access: Access::Concurrent(limits().concurrency),
                        default: Policy::Ordered,
                        rights: Rights::ALL,
                    })).collect()
            });
            for (function, entry) in exports {
                if host.kernel_mut().export(id.0, &function, entry).is_none() {
                    self.state
                        .fail(format!("managed program {} cannot export `{function}`", id.0));
                    return;
                }
            }
            let mut errors = Vec::new();
            {
                let mut registrar = registrar(&self.registrar);
                for trigger in triggers {
                    registrar.register(host, &trigger, now, &mut errors);
                    self.state.waiting.fetch_sub(1, Ordering::SeqCst);
                }
                registrar.grants(host, now, &mut errors);
            }
            for error in errors {
                self.state.fail(error.to_string());
            }
        }

        /// Take every managed round out of the host's round table. From here
        /// on the deployer owns the turn and this runner ends the round.
        fn adopt(&mut self, host: &mut Host, now: u64) {
            let ids: Vec<RoundId> = host
                .rounds()
                .iter()
                .filter(|round| round.target.program_id() == Some(self.program))
                .map(|round| round.id)
                .collect();
            for id in ids {
                // A full lane can still be retrying. The host owns it
                // until an enqueue actually assigns a queue entry.
                let Some(event) = host.queued_event(id) else {
                    if !host.awaiting_lane_retry(id) {
                        host.abort_round_without_turn(id, "managed round was not queued", now);
                    }
                    continue;
                };
                if let Some(round) = host.forget_round(id) {
                    if round.config.as_ref().is_some_and(|c|
                        c.target.policy == hyperreactor_kernel::contract::config::Policy::Latest)
                    {
                        // The kernel has already failed a replaced invocation.
                        // Its host row may have moved here on a prior step.
                        // Preserve dispatched calls, other sources and Grace.
                        let replaced: Vec<_> = self.open.iter()
                            .filter(|prior| prior.call.is_none() && prior.source == round.source
                                && !host.kernel().pending_invocation(self.program, prior.source, prior.event))
                            .map(|prior| prior.event).collect();
                        for prior in replaced {
                            self.end_event(host, now, prior, "superseded by latest");
                        }
                    }
                    // The host no longer queues this round: it would otherwise
                    // announce a cancellation for every managed round that
                    // ever ran, at every emergency stop.
                    host.forget_queued_round(id);
                    host.forget_exclusive_pending(id);
                    self.open.push_back(OpenRound {
                        id,
                        source: round.source,
                        since: now,
                        call: None,
                        event,
                        function: host.kernel().entry_name(round.target).unwrap_or_default().to_owned(),
                        cancelling: false,
                        state: round,
                    });
                    self.state.open.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        fn end(&mut self, host: &mut Host, now: u64, round: OpenRound, finished: bool, reason: &str) {
            self.state.open.fetch_sub(1, Ordering::SeqCst);
            let (kind, mut data) = if finished {
                let outcome = match host.kernel().state(round.source).map(|state| state.status()) {
                    Some(TriggerStatus::Running | TriggerStatus::Paused) | None => "Continued",
                    Some(TriggerStatus::PendingGrace | TriggerStatus::InGrace) => "ScheduleGrace",
                    Some(_) => "Stopped",
                };
                (EventKind::RoundFinished, json!({"outcome": outcome}))
            } else {
                (EventKind::RoundAborted, json!({"reason": reason}))
            };
            round.state.attach_attribution(&mut data);
            host.bus().emit(now, kind, Some(round.source), Some(round.id.get()), data);
        }

        // A dropped invocation or hard stop may have no per-call deployer
        // report. End it on the same identifiers we adopted from the host.
        fn cancel_round(&mut self, host: &mut Host, now: u64, round: OpenRound, reason: &str) {
            let mut data = round.receipt(self.program);
            data["reason"] = json!(reason);
            host.bus().emit(now, EventKind::ProgramCancelled, Some(round.source), Some(round.id.get()), data);
            self.end(host, now, round, false, reason);
        }

        // A call number belongs to one deployer. Resolve it once, while
        // the original round and Trigger generation are still available.
        fn take_call(&mut self, call: CallId) -> Option<OpenRound> {
            let index = self.open.iter().position(|round| round.call == Some(call))?;
            self.open.remove(index)
        }

        /// End the oldest `count` rounds the lane never released.
        fn end_pending_front(&mut self, host: &mut Host, now: u64, count: usize, reason: &str) {
            let mut left = count;
            let mut kept = VecDeque::with_capacity(self.open.len());
            for round in std::mem::take(&mut self.open) {
                if left > 0 && round.call.is_none() {
                    left -= 1;
                    self.cancel_round(host, now, round, reason);
                } else {
                    kept.push_back(round);
                }
            }
            self.open = kept;
        }

        /// End the round whose queued invocation reference the lane dropped.
        fn end_event(&mut self, host: &mut Host, now: u64, event: u64, reason: &str) {
            let Some(index) = self
                .open
                .iter()
                .position(|round| round.event == event && round.call.is_none())
            else {
                return;
            };
            if let Some(round) = self.open.remove(index) {
                self.cancel_round(host, now, round, reason);
            }
        }

        fn end_all(&mut self, host: &mut Host, now: u64, reason: &str) {
            while let Some(round) = self.open.pop_front() {
                self.cancel_round(host, now, round, reason);
            }
        }

        /// Apply deployer reports and indicate whether a call returned its permit.
        fn settle(&mut self, host: &mut Host, now: u64) -> bool {
            let reports = self.runner.pump(host);
            let mut released = false;
            for report in reports {
                let terminal = match &report {
                    Report::Completed { id, call } => Some((*id, *call, None)),
                    Report::CallIsolated { id, call, reason } => Some((*id, *call, Some(*reason))),
                    _ => None,
                };
                if let Some((id, call, isolation)) = terminal {
                    let round = self.take_call(call);
                    let reason = isolation.map(|reason| {
                        if round.as_ref().is_some_and(|r| r.cancelling) {
                            "deadline".to_owned()
                        } else {
                            format!("{reason:?}")
                        }
                    });
                    let finished = isolation.is_none();
                    let kind = if finished { EventKind::ProgramFinished } else { EventKind::ProgramCancelled };
                    let mut data = round.as_ref().map_or_else(
                        || json!({"program": id.0, "call": call.0}),
                        |round| round.receipt(id.0),
                    );
                    data["report"] = json!(format!("{report:?}"));
                    if let Some(reason) = &reason {
                        data["reason"] = json!(reason);
                    }
                    host.bus().emit(
                        now, kind, round.as_ref().map(|r| r.source), round.as_ref().map(|r| r.id.get()),
                        data,
                    );
                    if let Some(round) = round {
                        released = true;
                        self.end(host, now, round, finished, reason.as_deref().unwrap_or_default());
                    }
                    continue;
                }
                // Deployment, process and late-reply reports do not settle a call.
                let kind = if matches!(report, Report::QueueDropped { .. }) {
                    EventKind::ProgramCancelled
                } else {
                    EventKind::ProgramFinished
                };
                host.bus()
                    .emit(now, kind, None, None, json!({"report": format!("{report:?}")}));
                match &report {
                    Report::QueueDropped { calls, .. } => {
                        self.end_pending_front(host, now, *calls, "dropped from the lane");
                    }
                    Report::Crashed { .. }
                    | Report::Terminated { .. }
                    | Report::Hung { .. }
                    | Report::Fault { .. }
                    | Report::DeployFailed { .. }
                    | Report::DeployCancelled { .. } => self.end_all(host, now, &format!("{report:?}")),
                    _ => {}
                }
            }
            released
        }
    }

    impl ProgramRunner for ManagedHost {
        fn programs(&self) -> Vec<u64> {
            self.runner.programs()
        }

        fn poll(&mut self, host: &mut Host, now: u64) {
            self.now = now;
            let versions = self.runner.deployer_mut().versions();
            for status in versions {
                match status.phase {
                    Phase::Ready if !self.activated.contains(&status.id.0) => self.activate(host, status.id, now),
                    Phase::Failed | Phase::Cancelled => {
                        super::take_pending(host, &mut self.pending, status.id.0);
                        self.state.fail(format!(
                            "managed program {} did not deploy: {}",
                            status.id.0, status.detail
                        ));
                    }
                    _ => {}
                }
            }
            // Registration order depends on compiler completion. Resolve
            // config names only against the append-only startup registry.
            if !self.inputs.is_empty() || !self.routes.is_empty() {
                let plan = registrar(&self.registrar);
                if plan.handles.len() != self.registered {
                    let inputs = self.inputs.iter()
                        .filter_map(|name| plan.handles.get(name).copied()).collect();
                    let routes = self.routes.iter().filter_map(|[from, to]| {
                        Some((*plan.handles.get(from)?, to.clone(), *plan.handles.get(to)?))
                    }).collect();
                    self.runner.deployer_mut().configure_roi_routes(inputs, routes);
                    self.registered = plan.handles.len();
                }
            }
            self.adopt(host, now);
            // Dequeue one invocation and pump the deployer exactly once.
            // The adopted queue belongs to this runner, so match each
            // release or refusal here before settling the reports.
            let mut dropped = Vec::new();
            let call = self
                .runner
                .deployer_mut()
                .next_from_host_checked(host, now, |_, event, error| dropped.push((event, error)));
            // This runner adopted the round out of the Host table before the
            // deployer dispatched it. Mirror the evidence actually adopted by
            // a successful auto-attach onto that moved RoundState.
            let adopted = self.runner.deployer().last_adopted_evidence();
            let adopted_event = self.runner.deployer().last_event();
            let pending = adopted_event.and_then(|event| pending_open_round(
                self.open.iter().map(|round| (round.event, round.call.is_some())),
                event,
            ));
            if let (Some(adopted), Some(position)) = (adopted, pending)
                && let Some(round) = self.open.get_mut(position)
            {
                round.state.merge_managed_evidence(adopted);
            }
            let dropped_count = dropped.len();
            // A stale invocation the lane skipped is named by its event
            // reference, not by its position: end exactly that round.
            for (event, error) in dropped {
                if let Some(error) = error {
                    let reason = format!("exclusive instance unavailable: {error}");
                    self.end_event(host, now, event, &reason);
                } else {
                    self.end_event(host, now, event, "dropped from the lane");
                }
            }
            if let Some(call) = call {
                let mut dispatched = None;
                let event = self.runner.deployer().last_event();
                if let Some(round) = self.open.iter_mut().find(|round| {
                    round.call.is_none() && event.is_some_and(|event| round.event == event)
                }) {
                    round.call = Some(call);
                    dispatched = Some((round.source, round.id.get(), round.receipt(self.program)));
                }
                if dispatched.is_none() {
                    // The lane released an invocation whose round is not here.
                    // Fail closed: isolate the call and say why instead of
                    // attaching it to another Trigger's round.
                    let _ = self.runner.deployer_mut().cancel(host.kernel_mut(), call);
                    host.bus().emit(
                        now,
                        EventKind::ProgramCancelled,
                        None,
                        None,
                        json!({
                            "program": self.program,
                            "call": call.0,
                            "reason": "the released invocation matched no open managed round",
                        }),
                    );
                }
                host.bus().emit(
                    now,
                    EventKind::ProgramStarted,
                    dispatched.as_ref().map(|(source, _, _)| *source),
                    dispatched.as_ref().map(|(_, id, _)| *id),
                    dispatched.map_or_else(
                        || json!({"program": self.program, "call": call.0}),
                        |(_, _, data)| data,
                    ),
                );
            }
            let released = self.settle(host, now);
            // Dequeue ran before settlement. A returned permit can unblock
            // a successor whose adopted entry is no longer in Host::queued.
            if released && self.open.iter().any(|round| round.call.is_none()) {
                host.wake();
            } else if call.is_none() && dropped_count == 0 && !self.open.is_empty()
                && self.runner.deployer().status(SubmissionId(self.program))
                    .is_none_or(|status| status.inflight == 0)
            {
                // Only reconcile a stalled lane. Even then a round is lost
                // only if its specific invocation has disappeared.
                let mut index = 0;
                while let Some(round) = self.open.get(index) {
                    if round.call.is_none()
                        && host.kernel().pending_invocation(self.program, round.source, round.event)
                    {
                        index += 1;
                    } else {
                        let lost = self.open.remove(index).expect("observed open round");
                        self.cancel_round(host, now, lost, "dropped from the lane");
                    }
                }
            }
            // A call that outlives the round's deadline is cancelled in the
            // deployer; its `CallIsolated` report ends the round.
            let deadline = self.deadline_us;
            for round in self.open.iter_mut() {
                if let Some(call) = round.call
                    && !round.cancelling
                    && now.saturating_sub(round.since) >= deadline
                {
                    round.cancelling = true;
                    self.runner.deployer_mut().cancel(host.kernel_mut(), call);
                }
            }
        }

        fn cancel_all(&mut self, host: &mut Host, reason: &str) {
            super::take_pending(host, &mut self.pending, self.program);
            let now = host.now();
            self.end_all(host, now, reason);
            self.runner.cancel_all(host, reason);
        }

        fn busy(&self) -> bool {
            self.runner.busy()
        }

        fn next_deadline_us(&self) -> Option<u64> {
            // Keep polling while the deployer still has work that only this
            // thread can observe: a call in flight, a version building or
            // starting, or a worker that is stopping or draining. In
            // particular an exclusive worker terminated after its revoked
            // round already ended must still be pumped until the OS exit is
            // reported; otherwise the exit confirmation would never be read.
            let settling = self.runner.deployer().versions().iter().any(|status| {
                status.inflight > 0
                    || matches!(
                        status.phase,
                        Phase::Compiling | Phase::Starting | Phase::Stopping | Phase::Draining
                    )
            });
            let poll = (self.state.waiting() > 0 || !self.open.is_empty() || settling)
                .then(|| self.now.saturating_add(super::MANAGED_POLL_US));
            // The adopted RoundState carries any inherited evidence and now the
            // evidence actually adopted by managed auto-attach. Offer a future
            // effective action deadline to Host::next_wake_us just like an
            // ordinary registered round. A reached or passed deadline is not a
            // wake instant (Host filters `at <= now`); keep the periodic poll
            // then so worker reports and Stale receipts are still settled.
            let evidence_deadline = self.open.iter()
                .filter_map(|round| round.state.action_deadline_us())
                .min();
            managed_wake_deadline(poll, evidence_deadline, self.now)
        }

        fn shutdown(&mut self, host: &mut Host) {
            super::take_pending(host, &mut self.pending, self.program);
            let now = host.now();
            self.end_all(host, now, "shutdown");
            self.runner.shutdown(host);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{managed_wake_deadline, pending_open_round};

        const NOW: u64 = 1_000_000;
        const POLL_US: u64 = 50_000;

        #[test]
        fn managed_wake_prefers_future_evidence_before_the_poll() {
            let poll = NOW + POLL_US;
            assert_eq!(managed_wake_deadline(Some(poll), Some(NOW + 1), NOW), Some(NOW + 1));
            assert_eq!(
                managed_wake_deadline(Some(poll), Some(NOW + POLL_US - 1), NOW),
                Some(NOW + POLL_US - 1)
            );
        }

        #[test]
        fn managed_wake_keeps_poll_when_future_evidence_is_not_earlier() {
            let poll = NOW + POLL_US;
            assert_eq!(managed_wake_deadline(Some(poll), Some(poll), NOW), Some(poll));
            assert_eq!(managed_wake_deadline(Some(poll), Some(poll + 1), NOW), Some(poll));
        }

        #[test]
        fn managed_wake_keeps_poll_when_evidence_equals_now() {
            let poll = NOW + POLL_US;
            let next = managed_wake_deadline(Some(poll), Some(NOW), NOW);
            assert_eq!(next, Some(poll));
            assert!(next.is_some_and(|at| at > NOW), "Host offer needs a future instant");
        }

        #[test]
        fn managed_wake_keeps_poll_when_evidence_has_passed() {
            let poll = NOW + POLL_US;
            let next = managed_wake_deadline(Some(poll), Some(NOW - 1), NOW);
            assert_eq!(next, Some(poll));
            assert!(next.is_some_and(|at| at > NOW), "expired evidence must not suppress polling");
        }

        #[test]
        fn managed_wake_keeps_poll_without_evidence_deadline() {
            let poll = NOW + POLL_US;
            assert_eq!(managed_wake_deadline(Some(poll), None, NOW), Some(poll));
        }

        #[test]
        fn managed_wake_requires_a_future_candidate() {
            assert_eq!(managed_wake_deadline(None, None, NOW), None);
            assert_eq!(managed_wake_deadline(None, Some(NOW), NOW), None);
            assert_eq!(managed_wake_deadline(None, Some(NOW - 1), NOW), None);
            assert_eq!(managed_wake_deadline(None, Some(NOW + 1), NOW), Some(NOW + 1));
        }

        #[test]
        fn pending_open_round_matches_only_the_unstarted_exact_event() {
            let rounds = [(10, true), (11, false), (12, false)];
            assert_eq!(pending_open_round(rounds, 11), Some(1));
            assert_eq!(pending_open_round(rounds, 12), Some(2));
            assert_eq!(pending_open_round(rounds, 10), None, "a started call cannot be adopted again");
            assert_eq!(pending_open_round(rounds, 13), None, "an unrelated event cannot match");
        }

        #[test]
        fn pending_open_round_follows_release_order_not_numeric_event_order() {
            let rounds = [(30, false), (10, false)];
            assert_eq!(pending_open_round(rounds, 10), Some(1));
            assert_eq!(pending_open_round(rounds, 30), Some(0));
        }

        #[test]
        fn pending_open_round_skips_a_started_entry_for_the_same_event() {
            let rounds = [(7, true), (7, false)];
            assert_eq!(pending_open_round(rounds, 7), Some(1));
            assert_eq!(pending_open_round([(7, true)], 7), None);
        }

        #[test]
        fn prepare_passes_viewport_and_device_scale_factor_to_the_adapter() {
            use crate::prepare;
            use hyperreactor_kernel::host::config::HostConfig;
            use serde_json::{Value, json};
            let adapter = concat!(env!("CARGO_MANIFEST_DIR"), "/../browser/adapter.mjs");
            let prepared = |extra: Value| {
                let mut device = json!({"adapter": adapter, "url": adapter});
                for (key, value) in extra.as_object().unwrap() {
                    device[key] = value.clone();
                }
                let config = HostConfig::from_json_str(&json!({"device": device}).to_string()).unwrap();
                let resolved = config.resolve(0).unwrap();
                prepare(&config, &resolved, std::path::Path::new("."))
                    .unwrap()
                    .device
                    .get_args()
                    .map(|arg| arg.to_owned())
                    .collect::<Vec<_>>()
            };
            let args = prepared(json!({}));
            assert!(!args.iter().any(|arg| arg == "--viewport" || arg == "--device-scale-factor"), "{args:?}");
            let args = prepared(json!({"channel": "firefox"}));
            assert!(args.windows(2).any(|pair| pair[0] == "--channel" && pair[1] == "firefox"), "{args:?}");
            let args = prepared(json!({"allow_roots": ["browser"], "allow_origins": ["http://127.0.0.1:8080"]}));
            assert!(args.windows(2).any(|pair| pair[0] == "--allow-root" && pair[1].to_string_lossy().ends_with("browser")), "{args:?}");
            assert!(args.windows(2).any(|pair| pair[0] == "--allow-origin" && pair[1] == "http://127.0.0.1:8080"), "{args:?}");
            let args = prepared(json!({"viewport": "1024x768", "device_scale_factor": 1.5}));
            assert!(
                args.windows(2).any(|pair| pair[0] == "--viewport" && pair[1] == "1024x768"),
                "{args:?}"
            );
            assert!(
                args.windows(2).any(|pair| pair[0] == "--device-scale-factor" && pair[1] == "1.5"),
                "{args:?}"
            );
            let args = prepared(json!({"viewport": "native"}));
            assert!(args.windows(2).any(|pair| pair[0] == "--viewport" && pair[1] == "native"));
            assert!(!args.iter().any(|arg| arg == "--device-scale-factor"), "{args:?}");
            // Custom adapters decide which combinations they can support.
            let args = prepared(json!({"viewport": "native", "device_scale_factor": 2}));
            assert!(
                args.windows(2).any(|pair| pair[0] == "--viewport" && pair[1] == "native"),
                "{args:?}"
            );
            assert!(
                args.windows(2).any(|pair| pair[0] == "--device-scale-factor" && pair[1] == "2"),
                "{args:?}"
            );
        }

        #[test]
        fn prepare_resolves_explicit_browser_node_paths_but_preserves_path_lookup() {
            use crate::prepare;
            use hyperreactor_kernel::host::config::HostConfig;
            use serde_json::json;
            use std::path::Path;

            let adapter = concat!(env!("CARGO_MANIFEST_DIR"), "/../browser/adapter.mjs");
            let config = HostConfig::from_json_str(
                &json!({
                    "device": {
                        "node": "runtime/node.exe",
                        "adapter": adapter,
                        "url": adapter
                    }
                })
                .to_string(),
            )
            .expect("browser config parses");
            let resolved = config.resolve(0).expect("browser config resolves");
            let prepared = prepare(&config, &resolved, Path::new("config-root"))
                .expect("browser command prepares");
            assert_eq!(
                prepared.device.get_program(),
                Path::new("config-root/runtime/node.exe")
            );

            let config = HostConfig::from_json_str(
                &json!({"device": {"adapter": adapter, "url": adapter, "node": "node"}})
                    .to_string(),
            )
            .expect("bare node config parses");
            let resolved = config.resolve(0).expect("bare node config resolves");
            let prepared = prepare(&config, &resolved, Path::new("config-root"))
                .expect("bare node command prepares");
            assert_eq!(prepared.device.get_program(), Path::new("node"));
        }

        #[cfg(windows)]
        #[test]
        fn prepare_refuses_firefox_host_job_before_spawning_the_adapter() {
            use crate::prepare;
            use hyperreactor_kernel::host::config::HostConfig;
            use serde_json::json;
            use std::path::Path;

            let adapter = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../browser/firefox-adapter.mjs"
            );
            let config = HostConfig::from_json_str(
                &json!({
                    "device": {"adapter": adapter, "url": adapter, "channel": "firefox"}
                })
                .to_string(),
            )
            .expect("Firefox browser config parses");
            let resolved = config.resolve(0).expect("Firefox browser config resolves");
            let errors = match prepare(&config, &resolved, Path::new("config-root")) {
                Ok(_) => panic!("Firefox Host Job must fail before spawning the adapter"),
                Err(errors) => errors,
            };
            assert!(
                errors.iter().any(|error| {
                    error.path == "device.adapter"
                        && error
                            .message
                            .starts_with("capability_unavailable: firefox_host_job")
                }),
                "{errors:?}"
            );
        }
    }
}

/// What the process started, torn down in reverse order of creation: the
/// device first, then the panel, then the event pump and its sink. Dropping
/// the guard tears everything down as well, so an early return cannot leave a
/// child process, a listening port or a thread behind.
#[derive(Default)]
struct Started {
    device: Option<Arc<StdioAdapter>>,
    panel: Option<PanelServer>,
    pump: Option<SinkPump>,
    sink: Option<Arc<JsonlSink>>,
}

impl Started {
    fn close(&mut self) {
        if let Some(device) = self.device.take() {
            device.shutdown();
        }
        if let Some(mut panel) = self.panel.take() {
            panel.shutdown();
        }
        if let Some(mut pump) = self.pump.take() {
            pump.stop();
        }
        if let Some(sink) = self.sink.take() {
            sink.flush();
            sink.close();
        }
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        self.close();
    }
}

/// Stop firing and let what is in flight finish, then release every held
/// key and button.
fn drain_and_release(
    host: &mut Host,
    clock: &ProcessClock,
    signals: &Signals,
    managed: &[Arc<ManagedState>],
) -> Drain {
    // The host takes FIRE from every live Trigger. A round in flight keeps
    // its turn and finishes; nothing new starts.
    for handle in host.live_handles() {
        host.kernel_mut().revoke(None, handle, Rights::FIRE, |_, _, _| true);
    }
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    let drained = loop {
        if let Some(request) = signals.step(host, clock.now_us()) {
            if let Some(reason) = request.estop {
                host.estop(&reason);
                return Drain::Estopped(reason);
            }
            // A second request for a graceful stop: stop waiting. What is
            // still in flight is cancelled by the shutdown.
            break false;
        }
        if host.is_estopped() {
            return Drain::Estopped(host.estop_reason().unwrap_or("estop").to_owned());
        }
        if host.bridge().is_closed() {
            return Drain::DeviceLost;
        }
        let managed_open = managed.iter().any(|state| state.open() > 0);
        if host.rounds().is_empty() && host.bridge().pending() == 0 && !managed_open {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let failures = host.bridge().stats().release_failed;
    host.bridge_mut().release_all_for_shutdown(clock.now_us());
    let deadline = Instant::now() + RELEASE_TIMEOUT;
    loop {
        host.poll_device(clock.now_us());
        let stop = signals.lock().estop.take();
        if let Some(reason) = stop {
            host.estop(&reason);
            return Drain::Estopped(reason);
        }
        if host.is_estopped() {
            return Drain::Estopped(host.estop_reason().unwrap_or("estop").to_owned());
        }
        if host.bridge().is_closed() {
            return Drain::DeviceLost;
        }
        if host.bridge().pending_releases() == 0 {
            break;
        }
        if Instant::now() >= deadline {
            return Drain::Incomplete;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if drained && host.bridge().stats().release_failed == failures {
        Drain::Drained
    } else {
        Drain::Incomplete
    }
}

/// Let the device answer an emergency stop before the adapter is closed,
/// and drive the host while it waits.
///
/// A receipt alone is not enough: `llm::cancel_all` leaves a round in
/// `Draining` until its in-flight effects settle, and only a step calls
/// `end_aborted` to emit the round's terminal `round.aborted`. If the device
/// never answers, the pending effects are settled as `uncertain` when the
/// wait expires and a bounded number of further steps lets their rounds end.
fn settle_estop(host: &mut Host, clock: &ProcessClock) {
    let deadline = Instant::now() + ESTOP_SETTLE;
    loop {
        host.step(clock.now_us());
        if host.rounds().is_empty()
            && host.llm_rounds().is_empty()
            && host.bridge().pending() == 0
            && host.bridge().pending_releases() == 0
        {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if host.bridge().pending() > 0 {
        host.abandon_pending_effects(clock.now_us(), "no receipt before the emergency-stop deadline");
    }
    // The rounds waiting for the abandoned effects still need to take the
    // step that ends them. This is bounded: a runner that never returns must
    // not hold the process past the stop.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        host.step(clock.now_us());
        if host.rounds().is_empty() && host.llm_rounds().is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(test)]
mod stop_receipts {
    use super::{Arc, Drain, Host, HostConfig, HostDeps, ProcessClock, Signals, drain_and_release};
    use hyperreactor_kernel::{
        adapter::{Caps, Device, DeviceMessage, DeviceRequest, Failure, ResponseBody, Ticket},
        host::{device_bridge::BridgeEvent, testing::RecordingDevice},
        obs::EventKind,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct DeviceStub {
        inner: RecordingDevice,
        paused: AtomicBool,
        refuse: bool,
    }

    impl Device for DeviceStub {
        fn send(&self, request: DeviceRequest, now: u64) -> Ticket {
            self.inner.send(request, now)
        }
        fn poll(&self) -> Vec<DeviceMessage> {
            if self.paused.load(Ordering::SeqCst) {
                return Vec::new();
            }
            let mut replies = self.inner.poll();
            if self.refuse {
                for message in &mut replies {
                    if let DeviceMessage::Response(reply) = message
                        && matches!(reply.body, ResponseBody::Release(_))
                    {
                        reply.body = ResponseBody::Failed(Failure {
                            code: "busy".into(),
                            message: "release declined".into(),
                        });
                    }
                }
            }
            replies
        }
        fn cancel(&self, tickets: &[Ticket]) { self.inner.cancel(tickets); }
        fn estop(&self, reason: &str) { self.inner.estop(reason); }
        fn caps(&self) -> Caps { self.inner.caps() }
    }

    #[test]
    fn panel_can_interrupt_an_admitted_step_and_keep_its_reason() {
        use hyperreactor_kernel::{
            Rights, Ring,
            contract::{
                TriggerConfig,
                config::{ExternalSpec, SourceKind, TargetKind},
            },
            host::ManualClock,
            obs::bus::EventObserver,
        };
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.clock = Arc::new(ManualClock::new(1_000));
        let mut cfg = HostConfig::default();
        cfg.tools.enabled = false;
        let mut host = Host::new(cfg, deps);
        let signals = Signals::new();
        signals.attach(host.stop_handle());
        let mut t = TriggerConfig::default();
        t.source.kind = SourceKind::External;
        t.source.external = Some(ExternalSpec {
            channel: "fixture".into(),
        });
        t.target.kind = TargetKind::Llm;
        t.limits.expires_at_us = Some(10_000);
        host.register(0, Ring::Reactor, Rights::ALL, Arc::new(t), 1_000)
            .unwrap();
        let panel = signals.clone();
        host.bus().add_observer(EventObserver::new(move |e| {
            // try_lock keeps this test finite even if the old lock returns.
            if e.kind == EventKind::TriggerFinished && panel.state.try_lock().is_ok() {
                panel.estop("panel: interrupted");
                panel.estop("second");
            }
        }));
        signals.step(&mut host, 10_001);
        assert!(host.stop_handle().is_stopped());
        assert_eq!(host.estop_reason(), Some("panel: interrupted"));
        assert_eq!(
            host.bus()
                .snapshot(0)
                .iter()
                .filter(|e| e.kind == EventKind::Estop)
                .count(),
            1
        );
    }

    #[test]
    fn graceful_requests_skip_the_next_step_without_latching_an_emergency() {
        let mut host = Host::new(
            HostConfig::default(),
            HostDeps::new(Arc::new(RecordingDevice::default())),
        );
        let signals = Signals::new();
        signals.attach(host.stop_handle());
        signals.graceful();
        let pending = signals.step(&mut host, 1).unwrap();
        assert!(pending.graceful && pending.estop.is_none());
        assert!(!host.stop_handle().is_stopped());
        assert!(signals.step(&mut host, 2).is_none());
        signals.graceful();
        signals.estop("panel: stop");
        assert_eq!(
            signals.step(&mut host, 3).unwrap().estop.as_deref(),
            Some("panel: stop")
        );
        assert!(
            !host.is_estopped(),
            "a pre-step request belongs to the caller"
        );
    }

    #[test]
    fn refused_release_does_not_count_as_drained() {
        let device = Arc::new(DeviceStub { refuse: true, ..DeviceStub::default() });
        let mut host = Host::new(HostConfig::default(), HostDeps::new(device));
        let result = drain_and_release(&mut host, &ProcessClock::new(0), &Signals::new(), &[]);
        assert!(matches!(result, Drain::Incomplete));
        assert_eq!(host.bridge().pending_releases(), 0);
        assert_eq!(host.bridge().stats().release_failed, 1);
        let effects = super::effect_summary(host.bridge().stats(), host.bridge().pending());
        assert_eq!(effects["release_failed"], 1);
    }

    #[test]
    fn a_late_confirmation_cannot_reverse_a_terminal_release_failure() {
        let device = Arc::new(DeviceStub::default());
        device.paused.store(true, Ordering::SeqCst);
        let mut host = Host::new(HostConfig::default(), HostDeps::new(device.clone()));
        host.estop("stop");
        host.step(1);
        assert_eq!(host.bridge().pending_releases(), 1);
        assert_eq!(host.bridge().stats().release_failed, 0);
        host.shutdown();
        host.shutdown();
        assert_eq!(host.bridge().pending_releases(), 0);
        let events = host.bus().snapshot(0);
        let failures: Vec<_> = events.iter().filter(|event| {
            event.kind == EventKind::Other("input.release_failed".into())
        }).collect();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].data["purpose"], "estop");
        let ticket = failures[0].data["ticket"].as_u64().unwrap();
        device.paused.store(false, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host.poll_device(2).iter().any(|e| {
            matches!(e, BridgeEvent::Unmatched { ticket: late } if late.get() == ticket)
        }) {
            assert!(Instant::now() < deadline, "missing late receipt");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(host.bridge().stats().release_failed, 1);
        assert!(!host.bus().snapshot(0).iter().any(|event| {
            event.kind == EventKind::Other("input.released".into())
        }));
    }
}

fn run_loop(
    host: &mut Host,
    clock: &ProcessClock,
    signals: &Signals,
    self_test: Option<Duration>,
    managed: &[Arc<ManagedState>],
    mut operator: Option<&mut OperatorRuntime>,
) -> Outcome {
    let stop = host.stop_handle();
    let ready_by = Instant::now() + READY_TIMEOUT;
    let mut deadline: Option<Instant> = None;
    let mut immediate = 0;
    loop {
        // A producer that wakes the loop while it steps must not find it
        // asleep afterwards: the count is read before the step.
        let seen = stop.generation();
        let now = clock.now_us();
        // Optional control-plane work runs on this same Host-owning thread,
        // before the normal Host pass. The worker threads never receive the
        // capability. Polling before `signals.step` also means an operator
        // request does not run concurrently with a Host step.
        if let Some(operator) = operator.as_deref_mut() {
            operator.poll(host, now);
        }
        if let Some(request) = signals.step(host, now) {
            if let Some(reason) = request.estop {
                host.estop(&reason);
                return Outcome::Estop(reason);
            }
            return Outcome::Stopped;
        }
        if host.is_estopped() {
            return Outcome::Estop(host.estop_reason().unwrap_or("estop").to_owned());
        }
        if host.bridge().is_closed() {
            return Outcome::DeviceLost;
        }
        if let Some(failure) = managed.iter().find_map(|state| state.failure()) {
            return Outcome::Failed(failure);
        }
        // A Kernel Program round is settled by the next step once its stream
        // is terminal, and nothing wakes the loop for that.
        let unsettled = host.rounds().iter().any(|round| {
            round.stream.is_some_and(|stream| {
                host.kernel()
                    .status(stream, 1)
                    .is_some_and(|status| !matches!(status, StreamStatus::Waiting | StreamStatus::Running))
            })
        });
        if unsettled && immediate < MAX_IMMEDIATE_STEPS {
            immediate += 1;
            continue;
        }
        immediate = 0;
        // `None` sleeps until a producer wakes the loop: a device receipt, a
        // program message, a stop request. The bound turns a graceful request
        // that raced with this wait into a short delay instead of a lost one.
        let mut timeout = host
            .next_wake_us()
            .map(|at| Duration::from_micros(at.saturating_sub(now)))
            .or(Some(IDLE_RECHECK));
        if let Some(seconds) = self_test {
            // The window starts once every configured Trigger is registered,
            // so a managed program has the time it needs to deploy.
            if deadline.is_none() && managed.iter().all(|state| state.ready()) {
                deadline = Some(Instant::now() + seconds);
            }
            match deadline {
                Some(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Outcome::Stopped;
                    }
                    timeout = Some(timeout.map_or(left, |timeout| timeout.min(left)));
                }
                None if Instant::now() >= ready_by => {
                    return Outcome::Failed("a managed program is still deploying".to_owned());
                }
                None => {}
            }
        }
        if stop.generation() != seen {
            continue;
        }
        stop.wait(timeout, seen);
    }
}

fn config_failure(errors: &[ConfigError]) -> i32 {
    for error in errors {
        eprintln!("hr-host: config error: {error}");
    }
    EXIT_CONFIG
}

fn runtime_failure(message: &str) -> i32 {
    eprintln!("hr-host: {message}");
    EXIT_RUNTIME
}

/// Typed, path-free diagnostic for the read-only audit-journal CLI. The JSON
/// contains only fixed categories, never a journal path, raw record or payload.
fn audit_journal_typed_error(code: &str, message: &str) -> i32 {
    let error = json!({"read_only": true, "valid": false, "error": {"code": code, "message": message}});
    eprintln!("hr-host: audit-journal-check error {error}");
    EXIT_CONFIG
}

fn audit_journal_read_typed_error(code: &str, message: &str) -> i32 {
    let error = json!({"read_only": true, "valid": false, "error": {"code": code, "message": message}});
    eprintln!("hr-host: audit-journal-read error {error}");
    EXIT_CONFIG
}

/// Fixed, path-free pre-read diagnostic for misuse of the opt-in receipts flag.
fn recovery_receipts_typed_error(message: &str) -> i32 {
    let error = json!({"read_only": true, "valid": false, "error": {"code": "invalid_argument", "message": message}});
    eprintln!("hr-host: recovery-receipts error {error}");
    EXIT_CONFIG
}

/// Exact kind filter input is bounded to the closed safe-token grammar used by
/// the already-redacted AuditRecord.kind field (never an expression/pattern).
fn valid_audit_kind_filter(kind: &str) -> bool {
    !kind.is_empty() && kind.len() <= 64 && kind.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'@' | b'/' | b'=' | b';' | b',' | b'[' | b']'))
}

/// Exact canonical human trigger label input (`T<n>` or `T<n>.<g>` with
/// canonical positive decimal components, no leading zero, `g >= 2` because
/// `TriggerRef::label()` omits generation 0/1). No whitespace, regex, globs or
/// expressions; this matches only the human label, never a kernel/round identity.
fn valid_audit_trigger_filter(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 || bytes[0] != b'T' { return false; }
    let mut parts = label[1..].split('.');
    let Some(slot) = parts.next() else { return false; };
    let canonical_positive = |part: &str| -> bool {
        !part.is_empty() && !part.starts_with('0') && part.bytes().all(|b| b.is_ascii_digit())
            && part.parse::<u64>().is_ok()
    };
    if !canonical_positive(slot) { return false; }
    match parts.next() {
        None => true,
        Some(generation) => {
            parts.next().is_none()
                && canonical_positive(generation)
                && generation.parse::<u64>().is_ok_and(|g| g >= 2)
        }
    }
}

/// Parse the non-negative ASCII-decimal u64 grammar used by numeric
/// audit-journal filters. Signs, whitespace, fractions, hex and overflow are
/// refused; leading zeroes denote the same number. Errors echo no supplied value.
fn parse_audit_decimal_u64(flag: &str, value: &str) -> Result<u64, String> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid {flag} numeric"));
    }
    value.parse::<u64>().map_err(|_| format!("invalid {flag} numeric"))
}

fn audit_journal_error_line(error: &str) -> Option<u64> {
    let rest = error.split_once(" line ")?.1;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn audit_journal_error_class(error: &str) -> (&'static str, &'static str) {
    if error.contains("tail is truncated") {
        ("journal_tail_truncated", "audit journal tail is truncated: missing trailing newline")
    } else if error.contains("exceeds configured max_bytes") {
        ("journal_oversize", "audit journal exceeds the selected max_bytes cap or the 64 MiB hard bound")
    } else if error.contains("corrupt JSON") {
        ("journal_corrupt_json", "audit journal contains malformed JSON")
    } else if error.contains("is empty (corrupt middle)") {
        ("journal_empty_line", "audit journal contains an empty line (corrupt middle)")
    } else if error.contains("unsupported version") {
        ("journal_unsupported_version", "audit journal contains an unsupported format version")
    } else if error.contains("journal_seq") {
        ("journal_sequence", "audit journal sequence is not contiguous (gap/rollback/corruption)")
    } else if error.contains("prev hash mismatch") {
        ("journal_hash_chain", "audit journal previous-hash link does not match")
    } else if error.contains("checksum mismatch") {
        ("journal_checksum", "audit journal line checksum does not match its validated canonical record")
    } else if error.contains("nonconforming redacted record") {
        ("journal_record_schema", "audit journal record failed the redaction grammar/schema validation")
    } else if error.contains("cannot read audit journal") {
        ("journal_unreadable", "audit journal metadata/file could not be read")
    } else {
        ("journal_invalid", "audit journal failed fail-closed validation")
    }
}

/// Pure read-only operator check: no Host construction, no directory/file
/// creation, no append/repair/truncate. Missing files stay missing. Validation
/// uses the same bounded readback as Host recovery; only a public summary is
/// printed (no raw records, paths, secrets or base64).
fn check_audit_journal(path: &Path, requested_max: Option<u64>) -> i32 {
    use hyperreactor_kernel::host::audit_journal::{read_audit_journal_bounded, HARD_MAX_BYTES};
    let shown = path.to_string_lossy();
    if shown.trim().is_empty() {
        return audit_journal_typed_error("invalid_argument", "--audit-journal-check requires a non-empty explicit path");
    }
    let cap = requested_max.unwrap_or(HARD_MAX_BYTES);
    if !(1024..=HARD_MAX_BYTES).contains(&cap) {
        return audit_journal_typed_error("invalid_argument", "--audit-journal-max-bytes must be an integer between 1024 and 67108864 bytes inclusive");
    }
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return audit_journal_typed_error("journal_missing", "existing audit journal file was not found; the read-only check created nothing");
        }
        Err(_) => return audit_journal_typed_error("journal_unreadable", "audit journal metadata could not be read"),
    }
    match read_audit_journal_bounded(path, cap) {
        Ok(readback) => {
            let count = readback.entries.len() as u64;
            let summary = json!({
                "read_only": true,
                "valid": true,
                "empty": count == 0,
                "count": count,
                "first_seq": readback.entries.first().map(|entry| entry.journal_seq),
                "last_seq": readback.entries.last().map(|entry| entry.journal_seq),
                "final_hash": readback.last_hash,
                "bytes": readback.bytes,
                "max_bytes": cap,
                "hard_max_bytes": HARD_MAX_BYTES,
                "format_version": 1,
            });
            println!("hr-host: audit-journal-check {summary}");
            EXIT_OK
        }
        Err(error) => {
            let (code, message) = audit_journal_error_class(&error);
            let mut body = json!({"read_only": true, "valid": false, "error": {"code": code, "message": message}});
            if let Some(line) = audit_journal_error_line(&error) {
                body["error"]["line"] = json!(line);
            }
            eprintln!("hr-host: audit-journal-check error {body}");
            EXIT_CONFIG
        }
    }
}

/// Read-only paginated view of already-redacted journal records. The full
/// existing file is bounded-read and fail-closed revalidated first; only after
/// complete validation is a page emitted. Never constructs a Host or writes,
/// creates, repairs or truncates anything. Output contains only validated
/// AuditRecord data and hash-chain metadata (no raw events/path/secret).
fn read_audit_journal_page(
    path: &Path,
    requested_after: Option<u64>,
    requested_limit: Option<u64>,
    requested_max: Option<u64>,
    requested_kind: Option<&str>,
    requested_round: Option<u64>,
    failures_only: bool,
    requested_trigger: Option<&str>,
    requested_trigger_kernel: Option<u64>,
    requested_trigger_slot: Option<u64>,
    requested_trigger_generation: Option<u64>,
) -> i32 {
    use hyperreactor_kernel::host::audit_journal::{read_audit_journal_bounded, HARD_MAX_BYTES};
    if path.to_string_lossy().trim().is_empty() {
        return audit_journal_read_typed_error("invalid_argument", "--audit-journal-read requires a non-empty explicit path");
    }
    let cap = requested_max.unwrap_or(HARD_MAX_BYTES);
    if !(1024..=HARD_MAX_BYTES).contains(&cap) {
        return audit_journal_read_typed_error("invalid_argument", "--audit-journal-max-bytes must be an integer between 1024 and 67108864 bytes inclusive");
    }
    let after = requested_after.unwrap_or(0);
    let limit = requested_limit.unwrap_or(1000);
    if !(1..=1000).contains(&limit) {
        return audit_journal_read_typed_error("invalid_argument", "--audit-journal-limit must be an integer between 1 and 1000 inclusive");
    }
    if let Some(kind) = requested_kind {
        if !valid_audit_kind_filter(kind) {
            return audit_journal_read_typed_error("invalid_argument", "--audit-journal-kind must be a non-empty exact safe ASCII token up to 64 characters (no pattern/expression)");
        }
    }
    if let Some(trigger) = requested_trigger {
        if !valid_audit_trigger_filter(trigger) {
            return audit_journal_read_typed_error("invalid_argument", "--audit-journal-trigger must be an exact canonical human trigger label T<n> or T<n>.<g> with canonical decimals and g>=2 (no pattern/expression)");
        }
    }
    let trigger_filters_active = requested_trigger.is_some()
        || requested_trigger_kernel.is_some()
        || requested_trigger_slot.is_some()
        || requested_trigger_generation.is_some();
    let filters_active = requested_kind.is_some() || requested_round.is_some() || failures_only || trigger_filters_active;
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return audit_journal_read_typed_error("journal_missing", "existing audit journal file was not found; the read-only view created nothing");
        }
        Err(_) => return audit_journal_read_typed_error("journal_unreadable", "audit journal metadata could not be read"),
    }
    match read_audit_journal_bounded(path, cap) {
        Ok(readback) => {
            let total = readback.entries.len() as u64;
            let highwater = readback.entries.last().map(|entry| entry.journal_seq).unwrap_or(0);
            // Filters run only on fully validated, already-redacted AuditRecord fields.
            // Absent fields never match; filters are exact/AND, never expressions or ACL.
            let matches_filters = |entry: &hyperreactor_kernel::host::audit_journal::AuditJournalLine| -> bool {
                requested_kind.is_none_or(|kind| entry.record.kind == kind)
                    && requested_round.is_none_or(|round| entry.record.round == Some(round))
                    && (!failures_only || entry.record.failure)
                    && (!trigger_filters_active
                        || entry.record.trigger.as_ref().is_some_and(|trigger| {
                            requested_trigger.is_none_or(|wanted| trigger.label() == wanted)
                                && requested_trigger_kernel.is_none_or(|wanted| trigger.kernel == wanted)
                                && requested_trigger_slot.is_none_or(|wanted| trigger.slot == wanted)
                                && requested_trigger_generation.is_none_or(|wanted| trigger.generation == wanted)
                        }))
            };
            let matched = readback.entries.iter().filter(|entry| matches_filters(entry)).count() as u64;
            let filtered: Vec<&hyperreactor_kernel::host::audit_journal::AuditJournalLine> = readback.entries.iter().filter(|entry| matches_filters(entry) && entry.journal_seq > after).collect();
            let page_len = (filtered.len() as u64).min(limit) as usize;
            let page = &filtered[..page_len];
            let more = filtered.len() > page_len;
            let first_seq = page.first().map(|entry| entry.journal_seq);
            let last_seq = page.last().map(|entry| entry.journal_seq);
            let next_after_seq = if more { last_seq } else { None };
            let entries: Vec<Value> = page.iter().map(|entry| json!({
                "v": entry.v,
                "journal_seq": entry.journal_seq,
                "prev": entry.prev,
                "record": entry.record,
                "hash": entry.hash,
            })).collect();
            let mut body = json!({
                "read_only": true,
                "valid": true,
                "empty": total == 0,
                "format_version": 1,
                "hard_max_bytes": HARD_MAX_BYTES,
                "max_bytes": cap,
                "total": total,
                "highwater": highwater,
                "after_seq": after,
                "limit": limit,
                "returned": page.len(),
                "first_seq": first_seq,
                "last_seq": last_seq,
                "more": more,
                "next_after_seq": next_after_seq,
                "entries": entries,
            });
            if filters_active {
                // Additive fields only when filters are supplied; unfiltered output remains byte-for-byte legacy.
                // Existing kind/round/failures-only and label-only invocations keep their exact filter object; numeric trigger fields are added only when supplied.
                let mut filters = json!({"kind": requested_kind, "round": requested_round, "failures_only": failures_only});
                if let Some(trigger) = requested_trigger {
                    filters["trigger"] = json!(trigger);
                }
                if let Some(kernel) = requested_trigger_kernel {
                    filters["trigger_kernel"] = json!(kernel);
                }
                if let Some(slot) = requested_trigger_slot {
                    filters["trigger_slot"] = json!(slot);
                }
                if let Some(generation) = requested_trigger_generation {
                    filters["trigger_generation"] = json!(generation);
                }
                body["filters"] = filters;
                body["matched"] = json!(matched);
            }
            println!("hr-host: audit-journal-read {body}");
            EXIT_OK
        }
        Err(error) => {
            let (code, message) = audit_journal_error_class(&error);
            let mut body = json!({"read_only": true, "valid": false, "error": {"code": code, "message": message}});
            if let Some(line) = audit_journal_error_line(&error) {
                body["error"]["line"] = json!(line);
            }
            eprintln!("hr-host: audit-journal-read error {body}");
            EXIT_CONFIG
        }
    }
}

/// Typed, path-free/payload-free operator diagnostic for the P05 CLI. Never
/// echoes the archive path, node content, marker text, SQL or raw OS errors.
fn privacy_cli_error(operation: &str, code: &str, message: &str) -> i32 {
    let body = json!({"ok": false, "operation": operation, "error": {"code": code, "message": message}});
    eprintln!("hr-host: privacy error {body}");
    EXIT_CONFIG
}

/// Strict operator spelling: explicit category names (security/privacy/health),
/// comma-separated union; `none` is accepted only where the option allows it.
#[cfg(feature = "sqlite")]
fn privacy_cli_classes(raw: &str, allow_none: bool) -> Result<hyperreactor_kernel::history::ContentClass, ()> {
    use hyperreactor_kernel::history::ContentClass;
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.is_empty() { return Err(()); }
    if parts.len() == 1 && parts[0].trim().eq_ignore_ascii_case("none") {
        return if allow_none { Ok(ContentClass::NONE) } else { Err(()) };
    }
    let mut mask = ContentClass::NONE;
    for part in parts {
        let name = part.trim();
        let class = ContentClass::parse_name(name).ok_or(())?;
        mask = mask | class;
    }
    Ok(mask)
}

#[cfg(feature = "sqlite")]
fn privacy_cli_mask_flags(rest: &[String]) -> Result<(hyperreactor_kernel::history::ContentClass, hyperreactor_kernel::history::ContentClass), ()> {
    use hyperreactor_kernel::history::ContentClass;
    let mut add: Option<ContentClass> = None;
    let mut remove: Option<ContentClass> = None;
    let mut index = 0usize;
    while index < rest.len() {
        let flag = rest[index].as_str();
        let value = rest.get(index + 1).ok_or(())?;
        let parsed = privacy_cli_classes(value, true)?;
        match flag {
            "--add" if add.is_none() => add = Some(parsed),
            "--remove" if remove.is_none() => remove = Some(parsed),
            _ => return Err(()),
        }
        index += 2;
    }
    let add = add.unwrap_or(ContentClass::NONE);
    let remove = remove.unwrap_or(ContentClass::NONE);
    if add.bits() == 0 && remove.bits() == 0 { return Err(()); }
    Ok((add, remove))
}

#[cfg(feature = "sqlite")]
fn privacy_cli_open(path: &str) -> Option<hyperreactor_kernel::history::Archive> {
    // Management targets an existing local archive only. Never create a new DB.
    let p = Path::new(path);
    if path.trim().is_empty() { return None; }
    let meta = std::fs::metadata(p).ok()?;
    if !meta.is_file() || meta.len() == 0 { return None; }
    hyperreactor_kernel::history::Archive::open(p).ok()
}

#[cfg(feature = "sqlite")]
fn privacy_cli_history_code(operation: &str, error: hyperreactor_kernel::history::Error) -> i32 {
    use hyperreactor_kernel::history::Error as E;
    match error {
        E::Invalid => privacy_cli_error(operation, "invalid_or_unlabeled", "archive refused: invalid node/view, unlabeled view, incomplete item labels, or node union not covered"),
        E::Protected => privacy_cli_error(operation, "protected", "archive refused: protected item/authority; explicit host-only policy did not allow this operation"),
        E::Unpaired => privacy_cli_error(operation, "unpaired", "archive refused: tool call/result pairing invalid"),
        E::Limit => privacy_cli_error(operation, "limit", "archive refused: operation exceeds an archive limit"),
        E::Denied => privacy_cli_error(operation, "denied", "archive refused: caller lacks the required permission"),
        _ => privacy_cli_error(operation, "archive_error", "archive storage failed closed; no success summary was produced"),
    }
}

/// Formal operator P05 surface. Explicit commands only: node/item labels and
/// conservative visible projection are written through the existing host-only
/// Archive APIs under Principal::host(); no classifier, implicit label, ACL
/// override, raw source readback or model guess is performed here. The only
/// content-returning command is show-projection, restricted to a node proven
/// by durable projection audit + metadata and an explicit allowed-class mask.
#[cfg(feature = "sqlite")]
fn run_privacy_cli(tokens: &[String]) -> i32 {
    use hyperreactor_kernel::history::{ContentClass, Principal};
    let operation = tokens.first().map(String::as_str).unwrap_or("privacy");
    let archive_path = tokens.get(1).map(String::as_str);
    let node_text = tokens.get(2).map(String::as_str);
    let rest = if tokens.len() > 3 { &tokens[3..] } else { &[] };
    let host = Principal::host();
    match operation {
        "label-node" => {
            let Some(path) = archive_path else { return privacy_cli_error(operation, "invalid_argument", "label-node needs an existing archive path and node id; no Host was started"); };
            let Some(node) = node_text.and_then(|s| s.parse::<i64>().ok()).filter(|n| *n > 0) else { return privacy_cli_error(operation, "invalid_argument", "node must be a positive decimal id"); };
            let Ok((add, remove)) = privacy_cli_mask_flags(rest) else { return privacy_cli_error(operation, "invalid_argument", "label-node requires explicit --add and/or --remove security|privacy|health|none (at least one non-none category)"); };
            let Some(mut db) = privacy_cli_open(path) else { return privacy_cli_error(operation, "archive_unavailable", "existing non-empty archive file could not be opened; nothing was created"); };
            let before = match db.node(node) { Ok(Some(info)) => info, Ok(None) => return privacy_cli_error(operation, "node_not_found", "archive has no such node"), Err(e) => return privacy_cli_history_code(operation, e) };
            if let Err(e) = db.label_content(&host, node, add, remove) { return privacy_cli_history_code(operation, e); }
            let after = match db.node(node) { Ok(Some(info)) => info, Ok(None) => return privacy_cli_error(operation, "archive_error", "labeled node metadata disappeared"), Err(e) => return privacy_cli_history_code(operation, e) };
            println!("hr-host: privacy {}", json!({"ok": true, "operation": "label-node", "node": node, "before": before.content_classes.names(), "added": add.names(), "removed": remove.names(), "after": after.content_classes.names()}));
            EXIT_OK
        }
        "label-item" => {
            let Some(path) = archive_path else { return privacy_cli_error(operation, "invalid_argument", "label-item needs archive, node and zero-based position; no Host was started"); };
            let Some(node) = node_text.and_then(|s| s.parse::<i64>().ok()).filter(|n| *n > 0) else { return privacy_cli_error(operation, "invalid_argument", "node must be a positive decimal id"); };
            let Some(pos) = tokens.get(3).and_then(|s| s.parse::<usize>().ok()) else { return privacy_cli_error(operation, "invalid_argument", "item position must be a zero-based nonnegative decimal integer"); };
            let rest = if tokens.len() > 4 { &tokens[4..] } else { &[] };
            let Ok((add, remove)) = privacy_cli_mask_flags(rest) else { return privacy_cli_error(operation, "invalid_argument", "label-item requires explicit --add and/or --remove security|privacy|health|none (at least one non-none category)"); };
            let Some(mut db) = privacy_cli_open(path) else { return privacy_cli_error(operation, "archive_unavailable", "existing non-empty archive file could not be opened; nothing was created"); };
            let audit = match db.label_item(&host, node, pos, add, remove) { Ok(a) => a, Err(e) => return privacy_cli_history_code(operation, e) };
            println!("hr-host: privacy {}", json!({"ok": true, "operation": "label-item", "node": audit.node, "pos": audit.pos, "before": audit.before.names(), "added": audit.added.names(), "removed": audit.removed.names(), "after": audit.after.names()}));
            EXIT_OK
        }
        "project-visible" => {
            let Some(path) = archive_path else { return privacy_cli_error(operation, "invalid_argument", "project-visible needs archive and source node; no Host was started"); };
            let Some(source) = node_text.and_then(|s| s.parse::<i64>().ok()).filter(|n| *n > 0) else { return privacy_cli_error(operation, "invalid_argument", "source node must be a positive decimal id"); };
            let mut allowed: Option<ContentClass> = None; let mut marker: Option<String> = None; let mut i = 0usize;
            while i < rest.len() {
                let value = match rest.get(i + 1) { Some(v) => v, None => return privacy_cli_error(operation, "invalid_argument", "project-visible needs explicit --allowed and --marker values") };
                match rest[i].as_str() {
                    "--allowed" if allowed.is_none() => allowed = match privacy_cli_classes(value, true) { Ok(v) => Some(v), Err(()) => return privacy_cli_error(operation, "invalid_argument", "--allowed accepts none or a comma-separated list of security, privacy, health") },
                    "--marker" if marker.is_none() => { if value.is_empty() || value.len() > 1024 { return privacy_cli_error(operation, "invalid_argument", "--marker must be explicit, nonempty and at most 1024 UTF-8 bytes"); } marker = Some(value.clone()); },
                    _ => return privacy_cli_error(operation, "invalid_argument", "project-visible accepts only one --allowed and one --marker"),
                }
                i += 2;
            }
            let (Some(allowed), Some(marker)) = (allowed, marker) else { return privacy_cli_error(operation, "invalid_argument", "project-visible requires explicit --allowed and --marker; no implicit public projection is made"); };
            let Some(mut db) = privacy_cli_open(path) else { return privacy_cli_error(operation, "archive_unavailable", "existing non-empty archive file could not be opened; nothing was created"); };
            let before = match db.node(source) { Ok(Some(info)) => info, Ok(None) => return privacy_cli_error(operation, "node_not_found", "archive has no such source node"), Err(e) => return privacy_cli_history_code(operation, e) };
            let projection = match db.project_visible(&host, source, allowed, &marker) { Ok(id) => id, Err(e) => return privacy_cli_history_code(operation, e) };
            let after = match db.node(projection) { Ok(Some(info)) => info, Ok(None) => return privacy_cli_error(operation, "archive_error", "projection metadata unreadable after commit"), Err(e) => return privacy_cli_history_code(operation, e) };
            // Deliberately no source items, marker text, or projection body in this summary.
            println!("hr-host: privacy {}", json!({"ok": true, "operation": "project-visible", "source": source, "projection": projection, "allowed": allowed.names(), "source_content_classes": before.content_classes.names(), "projection_content_classes": after.content_classes.names(), "projection_clearance": after.clearance, "projection_parent": after.parent}));
            EXIT_OK
        }
        "show-projection" => {
            let Some(path) = archive_path else { return privacy_cli_error(operation, "invalid_argument", "show-projection needs archive and projection node; no Host was started"); };
            let Some(node) = node_text.and_then(|s| s.parse::<i64>().ok()).filter(|n| *n > 0) else { return privacy_cli_error(operation, "invalid_argument", "projection node must be a positive decimal id"); };
            let mut allowed: Option<ContentClass> = None; let mut i = 0usize;
            while i < rest.len() {
                let value = match rest.get(i + 1) { Some(v) => v, None => return privacy_cli_error(operation, "invalid_argument", "show-projection needs explicit --allowed") };
                match rest[i].as_str() {
                    "--allowed" if allowed.is_none() => allowed = match privacy_cli_classes(value, true) { Ok(v) => Some(v), Err(()) => return privacy_cli_error(operation, "invalid_argument", "--allowed accepts none or a comma-separated list of security, privacy, health") },
                    _ => return privacy_cli_error(operation, "invalid_argument", "show-projection accepts only one explicit --allowed"),
                }
                i += 2;
            }
            let Some(allowed) = allowed else { return privacy_cli_error(operation, "invalid_argument", "show-projection requires explicit --allowed; no implicit class access is granted") };
            let Some(db) = privacy_cli_open(path) else { return privacy_cli_error(operation, "archive_unavailable", "existing non-empty archive file could not be opened; nothing was created"); };
            let info = match db.node(node) { Ok(Some(info)) => info, Ok(None) => return privacy_cli_error(operation, "node_not_found", "archive has no such node"), Err(e) => return privacy_cli_history_code(operation, e) };
            let audits = match db.content_label_audit() { Ok(a) => a, Err(e) => return privacy_cli_history_code(operation, e) };
            let proven = info.parent.is_none() && info.edited_from.is_some() && info.clearance == 0 && audits.iter().any(|a| a.node == node && a.kind == "projection" && a.actor == host.id() && a.after == info.content_classes);
            if !proven { return privacy_cli_error(operation, "not_projection", "show-projection only reads nodes proven by durable host projection audit and root metadata"); }
            if info.content_classes.bits() & !allowed.bits() != 0 { return privacy_cli_error(operation, "class_not_allowed", "--allowed does not cover the projection's retained content classes; no content was printed"); }
            let point = match db.load(node) { Ok(p) => p, Err(e) => return privacy_cli_history_code(operation, e) };
            let items: Vec<Value> = point.items().map(|item| (*item).clone()).collect();
            // Intentionally the only content output: a verified explicit host projection filtered by operator --allowed. No source body/audit text/raw metadata is printed.
            println!("hr-host: privacy {}", json!({"ok": true, "operation": "show-projection", "node": node, "allowed": allowed.names(), "content_classes": info.content_classes.names(), "items": items}));
            EXIT_OK
        }
        _ => privacy_cli_error("privacy", "invalid_argument", "privacy requires an explicit operation: label-node, label-item, project-visible, or show-projection; no Host was started"),
    }
}

#[cfg(not(feature = "sqlite"))]
fn run_privacy_cli(_: &[String]) -> i32 {
    privacy_cli_error("privacy", "sqlite_unavailable", "privacy requires the sqlite feature")
}

fn effect_summary(bridge: BridgeStats, pending: usize) -> Value {
    // Every dispatched effect is pending, applied, rejected or uncertain.
    // Local outputs contribute to applied only. Cleanup has separate tickets.
    let device_applied = u64::try_from(pending).ok()
        .and_then(|n| bridge.dispatched.checked_sub(n))
        .and_then(|n| n.checked_sub(bridge.rejected))
        .and_then(|n| n.checked_sub(bridge.uncertain))
        .filter(|&n| n <= bridge.applied);
    json!({
        "dispatched": bridge.dispatched,
        "pending": pending,
        "device_applied": device_applied,
        "applied": bridge.applied,
        "rejected": bridge.rejected,
        "uncertain": bridge.uncertain,
        "denied": bridge.denied,
        "refused": bridge.refused,
        "release_failed": bridge.release_failed,
    })
}

#[test]
fn effect_summary_does_not_infer_success_from_inconsistent_counts() {
    let mut stats = BridgeStats {
        dispatched: u64::MAX, rejected: u64::MAX - 2, uncertain: 1, ..Default::default()
    };
    assert_eq!(effect_summary(stats, 1)["device_applied"], 0);
    assert!(effect_summary(stats, 0)["device_applied"].is_null()); // exceeds all applied effects
    stats.rejected = u64::MAX;
    assert!(effect_summary(stats, 0)["device_applied"].is_null()); // terminal counts would overflow
}

#[test]
fn effect_summary_separates_local_output_and_device_confirmation_after_event_eviction() {
    use hyperreactor_kernel::{
        Ring, contract::config::Protocol, host::testing::{ActScript, RecordingDevice, perf},
        triggers::Event,
    };
    let device = Arc::new(RecordingDevice::default().with_ops(&["move"]));
    device.hold_acts(true);
    let clock = perf::Probe::new(true);
    let mut deps = HostDeps::new(device.clone());
    deps.clock = Arc::new(perf::ProbeClock(clock.clone()));
    let call = |name: &str, args: Value| Step::Event(TransportEvent::FunctionArgsDone {
        call_id: name.into(), name: name.into(), arguments: args.to_string(),
    });
    deps.model = Some(Arc::new(ScriptedTransport::new(vec![vec![
        call("display", json!({"text":"local"})),
        call("move", json!({"x":1,"y":2})),
        call("click", json!({"x":3,"y":4})),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]])));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.observability.bus_capacity = 1;
    config.security.policy = perf::open_policy();
    let mut host = Host::new(config, deps);
    let wait = Duration::from_secs(5);
    assert!(perf::drive_until(&mut host, &clock, wait, |h| h.scene().observed));
    let mut trigger = perf::model_trigger(None, "*", Protocol::Functions, "offline", vec![], 1, "go");
    trigger.input.tools.tail.extend(["move".into(), "display".into()]);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), clock.now_us()).unwrap();
    assert_eq!(host.deliver(Event::External, clock.now_us()), 1);
    assert!(perf::drive_until(&mut host, &clock, wait, |h| {
        h.bridge().stats().applied == 1 && !device.held_tickets().is_empty()
    }));
    let summary = effect_summary(host.bridge().stats(), host.bridge().pending());
    assert_eq!(summary["applied"], 1);
    assert_eq!(summary["device_applied"], 0);
    assert_eq!(summary["pending"], 1);
    assert!(device.answer_held(device.held_tickets()[0], ActScript::applied()));
    assert!(perf::drive_until(&mut host, &clock, wait, |h| h.rounds().is_empty()));
    assert!(host.bus().stats().dropped > 0);
    let done = effect_summary(host.bridge().stats(), host.bridge().pending());
    assert_eq!(done["dispatched"], 1);
    assert_eq!(done["applied"], 2);
    assert_eq!(done["device_applied"], 1);
    assert_eq!(done["pending"], 0);
    assert_eq!(done["refused"], 1);
    assert_eq!(done["rejected"], 0);
}

fn model_summary(kernel: &hyperreactor_kernel::Kernel, rounds: u64, requests: u64) -> Value {
    let (charges, refused) = kernel.admission_charges();
    json!({
        "rounds": rounds,
        "requests": requests,
        "admission_charges": charges,
        "admission_refused": refused,
        "admission_inflight": kernel.admission_inflight(),
    })
}

#[test]
fn model_summary_distinguishes_held_slots_from_cumulative_refusals() {
    use hyperreactor_kernel::{
        Kernel, admission::Limits, triggers::{Event, Source, Target, Trigger},
    };
    assert_eq!(Kernel::new(1).admission_inflight(), 0);
    let mut kernel = Kernel::with_limits(3, Limits {
        base_rpm: 2, hard_rpm: 4, voice_rpm: 1, concurrency: 3, voice_slots: 1,
    }).unwrap();
    let [normal, burst, voice] = [0, 1, 2].map(|slot| {
        kernel.register_trigger(slot, Rights::ALL, Trigger {
            source: Source::External,
            target: Target::Llm,
            expires_us: u64::MAX,
            max_fires: 10.try_into().unwrap(),
            policy: None,
        }).unwrap()
    });
    kernel.bind_voice(voice).unwrap();
    kernel.grant_burst(burst, 2, 100).unwrap();
    let [a, b, c] = [normal, burst, voice].map(|h| kernel.trigger(h, Event::External, 0, || true).unwrap());
    // A macro request charges quota but shares its caller's concurrency slot.
    let lease = kernel.try_acquire_model_lease(burst, 0).unwrap().unwrap();
    assert!(kernel.trigger(voice, Event::External, 0, || true).is_none());
    let report = model_summary(&kernel, 3, 4);
    assert_eq!(report["admission_inflight"], 3);
    assert_eq!(report["admission_refused"], 1);
    assert_eq!(report["admission_charges"], 4);
    assert_eq!(model_summary(&kernel, 3, 4), report);
    assert!(kernel.release_model_lease(lease));
    kernel.fail(b);
    assert_eq!(model_summary(&kernel, 3, 4)["admission_inflight"], 2);
    kernel.fail(a);
    kernel.fail(c);
    let drained = model_summary(&kernel, 3, 4);
    assert_eq!(drained["admission_inflight"], 0);
    assert_eq!(drained["admission_refused"], 1);
    assert_eq!(drained["admission_charges"], 4);
}

fn run(args: Args) -> i32 {
    if args.recovery_receipts && (!args.recovery_check || args.recovery_resume) {
        return recovery_receipts_typed_error("--recovery-receipts requires --recovery-check without --recovery-resume; no config, checkpoint or archive was read");
    }
    let operator_requested = args.operator_port.is_some() || args.operator_token_file.is_some() || args.operator_actor.is_some();
    let operator_complete = args.operator_port.is_some() && args.operator_token_file.is_some() && args.operator_actor.is_some();
    if operator_requested && !operator_complete {
        eprintln!("hr-host: operator config error: --operator-port, --operator-token-file and --operator-actor are required together");
        return EXIT_CONFIG;
    }
    if operator_requested && (args.recovery_check || args.recovery_resume) {
        eprintln!("hr-host: operator config error: the live operator endpoint cannot be combined with recovery-check or recovery-resume");
        return EXIT_CONFIG;
    }
    if args.operator_harness && (!operator_requested || !args.self_test) {
        eprintln!("hr-host: operator config error: --operator-harness is a diagnostic recorded-device mode requiring the complete operator opt-in and --self-test");
        return EXIT_CONFIG;
    }
    let host_mixed = args.config.is_some() || args.headless.is_some() || args.panel_port.is_some() || args.run_id.is_some() || args.self_test || args.recovery_check || args.recovery_resume || operator_requested;
    let filters_present = args.audit_journal_kind.is_some()
        || args.audit_journal_round.is_some()
        || args.audit_journal_failures_only
        || args.audit_journal_trigger.is_some()
        || args.audit_journal_trigger_kernel.is_some()
        || args.audit_journal_trigger_slot.is_some()
        || args.audit_journal_trigger_generation.is_some();
    if args.audit_journal_read.is_some() && args.audit_journal_check.is_some() {
        return audit_journal_read_typed_error("invalid_argument", "--audit-journal-read and --audit-journal-check are mutually exclusive");
    }
    if let Some(journal_path) = args.audit_journal_read.as_deref() {
        if host_mixed {
            return audit_journal_read_typed_error("invalid_argument", "--audit-journal-read is read-only and cannot be combined with Host/config/recovery/self-test/check options");
        }
        return read_audit_journal_page(
            journal_path,
            args.audit_journal_after_seq,
            args.audit_journal_limit,
            args.audit_journal_max_bytes,
            args.audit_journal_kind.as_deref(),
            args.audit_journal_round,
            args.audit_journal_failures_only,
            args.audit_journal_trigger.as_deref(),
            args.audit_journal_trigger_kernel,
            args.audit_journal_trigger_slot,
            args.audit_journal_trigger_generation,
        );
    }
    if let Some(journal_path) = args.audit_journal_check.as_deref() {
        if host_mixed || args.audit_journal_after_seq.is_some() || args.audit_journal_limit.is_some() || filters_present {
            return audit_journal_typed_error("invalid_argument", "--audit-journal-check summary is read-only and cannot be combined with Host/config/recovery/self-test/read pagination/filter options");
        }
        return check_audit_journal(journal_path, args.audit_journal_max_bytes);
    }
    if args.audit_journal_after_seq.is_some() || args.audit_journal_limit.is_some() || filters_present {
        return audit_journal_read_typed_error("invalid_argument", "--audit-journal-after-seq/--audit-journal-limit/--audit-journal-kind/--audit-journal-round/--audit-journal-failures-only/--audit-journal-trigger/--audit-journal-trigger-kernel/--audit-journal-trigger-slot/--audit-journal-trigger-generation require --audit-journal-read");
    }
    if args.audit_journal_max_bytes.is_some() {
        return audit_journal_typed_error("invalid_argument", "--audit-journal-max-bytes requires --audit-journal-check or --audit-journal-read");
    }
    let Some(config_path) = args.config else {
        eprintln!("hr-host: --config is required\n{USAGE}");
        return EXIT_CONFIG;
    };
    // One id per started host. A recorded id may be supplied to reproduce it.
    // It is announced on stdout only after validation and registration succeed
    // (see the host.started point below): a refused configuration prints nothing.
    let run_id = args.run_id.clone().unwrap_or_else(new_run_id);
    // Absolute, but not canonicalized: a `\\?\` prefix would reach the child
    // programs through every relative path of the configuration.
    let config_path = match std::path::absolute(&config_path) {
        Ok(path) => plain_path(&path),
        Err(error) => {
            eprintln!("hr-host: config error: <file>: cannot open the configuration: {error}");
            return EXIT_CONFIG;
        }
    };
    // The clock starts before the configuration is read: its first reading is
    // what `clock.start_us` and `validate_at` see.
    let boot = ProcessClock::new(0);
    let text = match std::fs::read_to_string(&config_path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("hr-host: config error: <file>: cannot read the configuration: {error}");
            return EXIT_CONFIG;
        }
    };
    // Validation runs on the host clock, offset included: an instance that is
    // already expired at `clock.start_us` is refused before anything starts.
    let (mut config, resolved) = match HostConfig::check_at_start(&text, boot.now_us()) {
        Ok(checked) => checked,
        Err(errors) => return config_failure(&errors),
    };
    if let Some(headless) = args.headless {
        if config.device.kind != DeviceKind::Browser {
            return config_failure(&[ConfigError::new(
                "device.headless", "--headless and --headed require device.kind browser",
            )]);
        }
        config.device.headless = headless;
    }
    if let Some(port) = args.panel_port {
        config.panel.port = port;
    }
    let self_test_checkpoint = if args.self_test { config.checkpoint_startup_path().ok().flatten() } else { None };
    // Read-only operator check: pure file/SQLite SELECT inspection, before any
    // JSONL/manifest/panel/Host/archive writer or checkpoint ownership lock is created.
    if args.recovery_check && !args.recovery_resume {
        match hyperreactor_kernel::host::recovery::inspect_recovery_checkpoint(&config, &resolved.triggers) {
            Ok(Some(inspection)) if args.recovery_receipts => println!("hr-host: recovery {}", json!({"read_only": true, "report": inspection.report, "before": inspection.before, "resumed": 0, "after": inspection.before, "persisted_device_receipts": inspection.persisted_device_receipts})),
            Ok(Some(inspection)) => println!("hr-host: recovery {}", json!({"read_only": true, "report": inspection.report, "before": inspection.before, "resumed": 0, "after": inspection.before})),
            Ok(None) if args.recovery_receipts => println!("hr-host: recovery {}", json!({"read_only": true, "report": Value::Null, "before": [], "resumed": 0, "after": [], "persisted_device_receipts": hyperreactor_kernel::host::recovery::PersistedDeviceReceipts::default()})),
            Ok(None) => println!("hr-host: recovery {}", json!({"read_only": true, "report": Value::Null, "before": [], "resumed": 0, "after": []})),
            Err(error) => { eprintln!("hr-host: recovery-check: {error}"); return EXIT_CONFIG; }
        }
        return EXIT_OK;
    }
    if args.recovery_check && args.recovery_resume {
        if let Some(reason) = hyperreactor_kernel::host::recovery::self_test_artifact_refusal(&config) {
            eprintln!("hr-host: recovery refused: {reason}");
            return EXIT_CONFIG;
        }
    }
    // Read the locally provisioned operator secret only after the config and
    // CLI mode checks succeeded. A partial or invalid opt-in never reaches
    // device/Host startup. No error below ever includes the token bytes.
    let mut operator_credentials: Option<PendingOperatorCredentials> = if operator_requested {
        let token_path = args.operator_token_file.as_deref().expect("operator options were checked as complete");
        let token = match read_operator_token_file(token_path) {
            Ok(token) => token,
            Err(error) => {
                eprintln!("hr-host: operator config error: {error}");
                return EXIT_CONFIG;
            }
        };
        Some(PendingOperatorCredentials {
            port: args.operator_port.expect("operator options were checked as complete"),
            actor: args.operator_actor.clone().expect("operator options were checked as complete"),
            token,
        })
    } else {
        None
    };
    let base = config_path.parent().map(Path::to_path_buf).unwrap_or_default();
    // Still single-threaded: this is where a key leaves the environment.
    let mut prepared = match prepare(&config, &resolved, &base) {
        Ok(prepared) => prepared,
        Err(errors) => return config_failure(&errors),
    };
    let clock = ProcessClock::new(config.clock.start_us);

    // Observers: one bus, a JSONL sink and the panel read the same events.
    let mut started = Started::default();
    let bus = EventBus::new(config.observability.bus_capacity);
    if let Some(path) = &prepared.jsonl {
        if let Some(dir) = path.parent()
            && let Err(error) = std::fs::create_dir_all(dir)
        {
            return runtime_failure(&format!("cannot create `{}`: {error}", dir.display()));
        }
        let settings = JsonlSinkConfig {
            max_file_bytes: config.observability.rotate_bytes,
            max_backups: config.observability.max_backups,
            ..JsonlSinkConfig::default()
        };
        let sink = match JsonlSink::open(path, settings) {
            Ok(sink) => Arc::new(sink),
            Err(error) => return runtime_failure(&format!("cannot open `{}`: {error}", path.display())),
        };
        started.pump = Some(SinkPump::start(&bus, sink.clone()));
        started.sink = Some(sink);
    }

    let signals = Signals::new();
    // In the file, port 0 disables the panel. On the command line, `--panel-port 0`
    // asks the system for a free port, which is what a test wants.
    let panel_port = match args.panel_port {
        Some(port) => Some(port),
        None => (config.panel.port != 0).then_some(config.panel.port),
    };
    if let Some(port) = panel_port {
        let addr = SocketAddr::new(
            config.panel.addr.parse().expect("the panel address was validated"),
            port,
        );
        let handler: EstopHandler = {
            let signals = signals.clone();
            Arc::new(move |request: EstopRequest| signals.estop(format!("panel: {}", request.reason)))
        };
        // The panel keeps the latency samples the configuration asks for.
        let projection = Arc::new(Mutex::new(Projection::with_config(ProjectionConfig {
            max_samples: config.observability.latency_samples.max(1),
            ..ProjectionConfig::default()
        })));
        match PanelServer::bind_with(
            bus.clone(),
            PanelServerConfig {
                addr,
                projection: Some(projection),
                ..PanelServerConfig::default()
            },
            handler,
        ) {
            Ok(server) => {
                println!("hr-host: panel {}", server.url());
                started.panel = Some(server);
            }
            Err(error) => return runtime_failure(&format!("cannot bind the panel on {addr}: {error}")),
        }
    }

    // The manifest sits beside the event log and is written before the device
    // starts: a run that fails during assembly still leaves its provenance.
    let manifest_file = prepared.jsonl.as_ref().map(|path| manifest_path(path));
    if let (Some(path), Some(target)) = (&prepared.jsonl, &manifest_file) {
        let mut manifest = RunManifest::new(
            run_id.clone(),
            config.clock.start_us,
            &config_path,
            &text,
            std::env::args().collect(),
        );
        manifest.jsonl = Some(display_path(path));
        manifest.panel = started.panel.as_ref().map(|panel| panel.url());
        if let Err(error) = write_manifest(target, &manifest) {
            return runtime_failure(&format!("cannot write `{}`: {error}", target.display()));
        }
    }

    let mut device_engine = Value::Null;
    let device: Arc<dyn hyperreactor_kernel::adapter::Device> = if args.recovery_check || args.operator_harness {
        // Diagnostic probes/harness: deterministic in-process recording device;
        // no browser/adapter process is started. The real Host, config, static
        // adoption, recovery restore, live loop and operator wiring are used.
        let url = if args.operator_harness {
            "https://example.com/operator-harness"
        } else {
            "https://example.com/recovery-check"
        };
        Arc::new(hyperreactor_kernel::host::testing::RecordingDevice::new(hyperreactor_kernel::host::testing::scene(url, 1, 1)))
    } else { match StdioAdapter::spawn_command(
        &mut prepared.device,
        StdioOptions {
            max_pending: config.device.max_pending.max(1),
            // A browser needs a few seconds to start; a loaded machine needs
            // more. The host waits for the device and for its exit.
            hello_timeout: Duration::from_secs(DEVICE_HELLO_SECONDS),
            shutdown_timeout: Duration::from_secs(DEVICE_SHUTDOWN_SECONDS),
            ..StdioOptions::default()
        },
        clock.now_us(),
    ) {
        Ok(device) => {
            let engine = hyperreactor_kernel::adapter::Device::caps(&device)
                .raw
                .get("engine")
                .cloned()
                .unwrap_or(Value::Null);
            let device = Arc::new(device);
            started.device = Some(device.clone());
            device_engine = engine;
            device
        }
        Err(error) if config.device.kind == DeviceKind::Stdio => {
            use hyperreactor_kernel::adapter::SpawnError;
            // An arbitrary adapter may echo its arguments in a diagnostic.
            return runtime_failure(match error {
                SpawnError::Io(_) => "cannot start the configured stdio device",
                SpawnError::Closed(_) => "the stdio device closed during hello",
                SpawnError::HelloTimeout(_) => "the stdio device did not answer hello in time",
                SpawnError::Protocol(_) => "the stdio device returned an invalid handshake",
            });
        }
        Err(error) => {
            // A device that was killed from outside exits without writing
            // anything: say so, so an operator does not go looking for a crash
            // that never happened. A device that wrote to stderr keeps its
            // own words.
            let text = error.to_string();
            let killed = !text.contains("stderr:")
                && (text.contains("exited with code") || text.contains("closed its output"));
            return runtime_failure(&if killed {
                format!(
                    "the device adapter was terminated while it was starting (it wrote no error output): {error}"
                )
            } else {
                format!("the device adapter did not start: {error}")
            });
        }
    } };

    // From here on every early return drops `started`, which closes the
    // device, the panel and the sink.
    let relay_grants = config.programs.managed.as_ref()
        .map(|managed| managed.relay_grants.iter().map(|g| [g.from.clone(), g.to.clone()]).collect()).unwrap_or_default();
    let shared = Registrar::new(resolved.triggers, relay_grants);
    let mut managed_state: Vec<Arc<ManagedState>> = Vec::new();
    let mut runners: Vec<Box<dyn ProgramRunner>> = Vec::new();
    if config.programs.managed.is_some() {
        #[cfg(windows)]
        {
            let delivery = managed_host::delivery(&config, &shared);
            for index in 0..prepared.managed.len() {
                let built = managed_host::build(&config, &prepared, index, &base, shared.clone(), &delivery);
                let (runner, state) = match built {
                    Ok(built) => built,
                    Err(error) => return config_failure(&[error]),
                };
                managed_state.push(state);
                runners.push(Box::new(runner));
            }
        }
        #[cfg(not(windows))]
        {
            eprintln!("hr-host: config error: programs.managed: managed programs need Windows");
            return EXIT_CONFIG;
        }
    }

    let deps = HostDeps {
        device: device.clone(),
        output: Arc::new(NullOutput),
        model: prepared.model.clone(),
        bus: bus.clone(),
        programs: ProgramRegistry::new(),
        runners,
        clock: clock.clone(),
    };
    let mut host = match Host::try_new(config, deps) {
        Ok(host) => host,
        Err(error) => {
            eprintln!("hr-host: host startup failed: {error}");
            return EXIT_CONFIG;
        }
    };
    signals.attach(host.stop_handle());
    #[cfg(windows)]
    if !console::install(signals.clone()) {
        eprintln!("hr-host: console control events are not available; use the panel to stop");
    }

    let mut errors = Vec::new();
    let now = clock.now_us();
    let recovered = host.recovery_report().is_some();
    {
        let mut registrar = registrar(&shared);
        registrar.reserve_pending(&mut host, &mut errors);
        if recovered {
            // Host::try_new restored every contract slot from the checkpoint,
            // including the static Triggers registered by this binary on the
            // previous run. Adopt those exact handles by plan slot (verifying
            // the definition, Ring and Rights still match the current static
            // configuration) and do not re-register them. Root grants come from
            // the checkpoint permission graph: calling grants() here would
            // re-authorize a root that was explicitly revoked before shutdown.
            for trigger in registrar.plan.clone() {
                if trigger.managed { continue; }
                let Some((handle, config, ring, rights)) = host.contract_trigger_at(trigger.slot) else {
                    errors.push(ConfigError::new(format!("triggers[{}]", trigger.index), "the recovered checkpoint has no contract Trigger in this configured static slot; refusing to register a duplicate generation"));
                    continue;
                };
                // Identity labels/owner are normalized by the kernel from the slot
                // generation; compare the complete remaining contract definition.
                let mut recovered_value = config.to_value();
                let mut planned_value = trigger.config.to_value();
                recovered_value.as_object_mut().map(|m| m.remove("identity"));
                planned_value.as_object_mut().map(|m| m.remove("identity"));
                if recovered_value != planned_value || ring != trigger.ring || rights != trigger.rights {
                    errors.push(ConfigError::new(format!("triggers[{}]", trigger.index), "the configured static Trigger differs from the recovered definition/Ring/Rights; refusing to silently replace recovered state"));
                    continue;
                }
                // P05 host-only credentials never live in TriggerConfig. Apply the
                // safe recovered-snapshot/current-plan intersection to Harness and
                // ArchiveHost and verify both sides, instead of leaving restored
                // identities at the derived default (old bug: reaches false).
                if let Err(detail) = host.apply_recovered_static_policy(handle, trigger.ring, trigger.clearance, trigger.content_classes) {
                    errors.push(ConfigError::new(format!("triggers[{}]", trigger.index), detail));
                    continue;
                }
                registrar.handles.insert(trigger.id.clone(), handle);
                for position in 0..trigger.grants.len() { registrar.granted.insert((trigger.index, position)); }
            }
        } else {
            for trigger in registrar.plan.clone() {
                if !trigger.managed {
                    registrar.register(&mut host, &trigger, now, &mut errors);
                }
            }
            registrar.grants(&mut host, now, &mut errors);
        }
    }
    if !errors.is_empty() {
        host.shutdown();
        return config_failure(&errors);
    }
    if args.recovery_check {
        let mut now = clock.now_us();
        for _ in 0..400 {
            host.step(now); now = now.saturating_add(1_000);
            if host.scene().observed { break; }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let before = host.recovery_status_snapshot();
        let report = host.recovery_report().cloned();
        let resumed = if args.recovery_resume { host.resume_all_recovered() } else { 0 };
        let after = host.recovery_status_snapshot();
        let mut permission_checks = Vec::new();
        #[cfg(not(feature = "sqlite"))]
        let p05_checks: Vec<serde_json::Value> = Vec::new();
        #[cfg(feature = "sqlite")]
        let mut p05_checks = Vec::new();
        #[cfg(feature = "sqlite")]
        let harness_credentials = host.harness().checkpoint_export().ok();
        for (label, handle) in &registrar(&shared).handles {
            permission_checks.push(json!({"label": label, "self_renew": host.harness().has(*handle, *handle, "renew"), "self_read": host.harness().has(*handle, *handle, "read")}));
        }
        #[cfg(feature = "sqlite")]
        for handle in host.live_handles() {
            let label = host.trigger_label(handle);
            if let Some(ring) = host.harness().kernel().ring(handle) {
                if let Some(principal) = host.archive().principal_for(handle, ring) {
                    let harness_clearance = harness_credentials.as_ref().and_then(|cp| cp.clearance.get(&label).copied()).unwrap_or(0);
                    let harness_classes = harness_credentials.as_ref().and_then(|cp| cp.classes.as_ref().and_then(|map| map.get(&label)).copied()).unwrap_or_default();
                    p05_checks.push(json!({"label": label, "clearance": principal.clearance(), "classes": principal.allowed_classes().bits(), "harness_clearance": harness_clearance, "harness_classes": harness_classes.bits()}));
                }
            }
        }
        println!("hr-host: recovery {}", json!({"report": report, "before": before, "resumed": resumed, "after": after, "permission_checks": permission_checks, "p05_checks": p05_checks}));
        host.shutdown();
        return EXIT_OK;
    }
    // Explicit operator opt-in: mint the Host-local capability on this
    // control thread and bind the loopback-only listener. There is no default
    // listener, route, tool or environment fallback when the three CLI options
    // are absent. The endpoint line contains only the address, never the token.
    let mut operator = if let Some(mut credentials) = operator_credentials.take() {
        // Ownership of the token moves from the dropping guard into start().
        // Every failure branch there wipes its local buffer before returning.
        let token = std::mem::take(&mut credentials.token);
        match OperatorRuntime::start(&mut host, &credentials.actor, token, credentials.port) {
            Ok(runtime) => Some(runtime),
            Err(error) => {
                let configuration_error = matches!(&error, OperatorStartError::InvalidActor | OperatorStartError::InvalidToken);
                eprintln!("hr-host: operator startup failed: {error}");
                host.shutdown();
                return if configuration_error { EXIT_CONFIG } else { EXIT_RUNTIME };
            }
        }
    } else {
        None
    };
    let operator_endpoint = operator.as_ref().map(OperatorRuntime::endpoint);
    // The host is accepted and every Trigger is registered: now, and only
    // now, announce the run. Configuration and registration failures leave
    // stdout empty, as the existing process contract requires.
    println!("hr-host: run {run_id}");
    if let Some(endpoint) = &operator_endpoint {
        println!("hr-host: operator {endpoint}");
    }
    let planned = registrar(&shared).plan.len();
    let written_before = started.sink.as_ref().map(|sink| sink.stats().written);
    host.bus().emit(
        now,
        EventKind::Other("host.started".to_owned()),
        None,
        None,
        json!({
            "run_id": run_id,
            "file": display_path(&config_path),
            "triggers": planned,
            "panel": started.panel.as_ref().map(|panel| panel.url()),
            "recovered": host.recovery_report().map(|report| json!({"revision": report.revision, "saved_at_us": report.saved_at_us, "restored_triggers": report.restored_triggers.len(), "paused_triggers": report.paused_triggers.len(), "interrupted": report.interrupted.len(), "abandoned": report.abandoned.len(), "uncertain": report.uncertain.len()})),
        }),
    );
    // The pump hands events to the sink on its own thread, and the sink
    // batches a burst. The event that says the loop is running has to reach
    // the disk now: whoever tails the file (an operator, a test) must not have
    // to wait for a later event or for the host to end.
    if let (Some(sink), Some(before)) = (started.sink.as_ref(), written_before) {
        for _ in 0..40 {
            sink.flush();
            if sink.stats().written > before {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    // Fixed by default; a test that waits for a deployment to finish
    // lengthens it through the environment.
    let seconds = std::env::var("HRT_SELF_TEST_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(SELF_TEST_SECONDS);
    // Establish the first real device scene before entering the scheduler. An
    // effect planned while the scene is still unobserved (epoch 0) would be
    // correctly rejected by S11 when the initial scene reply (epoch 1) arrives,
    // making startup timing decide whether the first model action is useful.
    // Poll device messages/scene observations and the explicitly enabled
    // operator plane here; no scheduler pass or effect is started. Servicing
    // operator requests during the bounded startup wait avoids turning a slow
    // first scene into a false 503 (and a late Host poll cannot execute a
    // client-canceled request because the pending state is atomic). Bounded so
    // a dead adapter still reaches the normal device_lost path.
    let startup_scene_deadline = Instant::now() + Duration::from_secs(15);
    let startup_now = clock.now_us();
    while !host.scene().observed
        && !host.bridge().is_closed()
        && !host.is_estopped()
        && Instant::now() < startup_scene_deadline
    {
        if let Some(runtime) = operator.as_mut() {
            runtime.poll(&mut host, clock.now_us());
        }
        host.poll_device(startup_now);
        if host.scene().observed { break; }
        std::thread::sleep(Duration::from_millis(2));
    }

    let self_test = args.self_test.then(|| Duration::from_secs(seconds));
    let outcome = run_loop(&mut host, &clock, &signals, self_test, &managed_state, operator.as_mut());
    // Stop accepting operator requests and revoke the capability as soon as
    // the live loop ends; draining never exposes the mutable Host again.
    if let Some(runtime) = operator.as_mut() {
        runtime.shutdown(&mut host);
    }

    let (mut code, label, drained) = match outcome {
        Outcome::Stopped => match drain_and_release(&mut host, &clock, &signals, &managed_state) {
            Drain::Drained => (EXIT_OK, "stopped", true),
            Drain::Incomplete => (EXIT_OK, "stopped", false),
            Drain::Estopped(reason) => {
                settle_estop(&mut host, &clock);
                eprintln!("hr-host: emergency stop: {reason}");
                (EXIT_ESTOP, "estop", false)
            }
            Drain::DeviceLost => {
                eprintln!("hr-host: the device process is gone");
                (EXIT_RUNTIME, "device_lost", false)
            }
        },
        Outcome::Estop(reason) => {
            settle_estop(&mut host, &clock);
            eprintln!("hr-host: emergency stop: {reason}");
            (EXIT_ESTOP, "estop", false)
        }
        Outcome::DeviceLost => {
            let drained = matches!(
                drain_and_release(&mut host, &clock, &signals, &managed_state),
                Drain::Drained
            );
            eprintln!("hr-host: the device process is gone");
            (EXIT_RUNTIME, "device_lost", drained)
        }
        Outcome::Failed(message) => {
            let drained = matches!(
                drain_and_release(&mut host, &clock, &signals, &managed_state),
                Drain::Drained
            );
            eprintln!("hr-host: {message}");
            (EXIT_RUNTIME, "failed", drained)
        }
    };
    host.shutdown();
    if let Some(device) = &started.device { device.shutdown(); }
    started.device = None;

    let now = clock.now_us();
    host.bus().emit(
        now,
        EventKind::Other("host.stopped".to_owned()),
        None,
        None,
        json!({"run_id": run_id, "outcome": label, "exit_code": code, "drained": drained}),
    );
    let retained = host.bus().snapshot(0);
    let rounds = retained
        .iter()
        .filter(|event| event.kind == EventKind::RoundStarted)
        .count();
    // Keep the additive terminal counts on the same retained snapshot as
    // `rounds`: they are observations of what the bounded bus still holds, not
    // durable totals. `events.dropped > 0` reports evicted ring entries.
    let rounds_committed = retained
        .iter()
        .filter(|event| event.kind == EventKind::RoundCommitted)
        .count();
    let rounds_aborted = retained
        .iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .count();
    let (model_rounds, model_requests) = host.model_counters();
    let effects = effect_summary(host.bridge().stats(), host.bridge().pending());
    let bus_stats = bus.stats();
    let panel_url = started.panel.as_ref().map(|panel| panel.url());
    let sink = started.sink.clone();
    // Every event emitted before this point is on disk before the process
    // leaves: the pump drains the ring once more, then the sink flushes.
    started.close();
    let mut self_test_marker: Option<PathBuf> = None;
    let mut self_test_marker_error: Option<String> = None;
    if args.self_test {
        if let Some(path) = self_test_checkpoint.as_deref() {
            match hyperreactor_kernel::host::recovery::mark_self_test_checkpoint(path) {
                Ok(marker) => self_test_marker = marker,
                Err(error) => {
                    eprintln!("hr-host: self-test checkpoint cannot be marked non-resumable: {error}");
                    self_test_marker_error = Some(error);
                    code = EXIT_RUNTIME;
                }
            }
        }
    }
    let self_test_summary = args.self_test.then(|| json!({
        "resumable": false,
        "reason": "--self-test stops the Trigger and is diagnostic only; it does not leave a recoverable paused snapshot",
        "checkpoint": self_test_checkpoint.as_deref().map(display_path),
        "non_resumable_marker": self_test_marker.as_deref().map(display_path),
        "marker_error": self_test_marker_error,
        "guidance": "For a recoverable checkpoint, call Host::checkpoint_now() from an embedding Host while the Trigger is running, then stop that Host and use --recovery-check/--recovery-resume (docs/RECOVERY.md section 2.1)."
    }));
    let mut summary = json!({
        "run_id": run_id,
        "manifest": manifest_file.as_ref().map(|path| display_path(path)),
        "outcome": label,
        "exit_code": code,
        "drained": drained,
        "triggers": planned,
        "rounds": rounds,
        "rounds_committed": rounds_committed,
        "rounds_aborted": rounds_aborted,
        "model_rounds": model_rounds,
        "model_requests": model_requests,
        "device": {
            "engine": device_engine,
        },
        "model": model_summary(host.kernel(), model_rounds, model_requests),
        "effects": effects,
        "events": {
            "emitted": bus_stats.emitted,
            "dropped": bus_stats.dropped,
            "written": sink.as_ref().map(|sink| sink.stats().written),
        },
        "jsonl": prepared.jsonl.as_ref().map(|path| display_path(path)),
        "panel": panel_url,
        "self_test": self_test_summary,
    });
    if let Some(endpoint) = &operator_endpoint {
        summary["operator"] = json!(endpoint);
    }
    if let Some(path) = args.capture_model_text.as_ref() {
        let capture = json!({
            "schema": 1,
            "present": host.last_model_text().is_some(),
            "text": host.last_model_text().unwrap_or_default(),
            "text_bytes": host.last_model_text().map_or(0, str::len),
            "output_types": host.last_model_output_types(),
            "event_types": host.last_model_event_types(),
            "failure_kind": host.last_model_failure_kind(),
        });
        if let Err(error) = std::fs::write(path, format!("{capture}\n")) {
            eprintln!("hr-host: cannot write captured model text `{}`: {error}", path.display());
        }
    }
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{summary}");
    let _ = out.flush();
    code
}

/// Machine-readable schema for the read-only `audio-file` local WAV diagnostic.
const AUDIO_FILE_DIAGNOSTIC_SCHEMA: &str = "hyperreactor.kernel.audio-file-diagnostic/1";
/// Operator diagnostic output is bounded independently from raw/decoded input caps.
const MAX_AUDIO_DIAGNOSTIC_CHUNKS: u64 = 4096;
/// Longest source-level typed error text printed by the diagnostic (UTF-8-safe cap).
const MAX_AUDIO_DIAGNOSTIC_ERROR_CHARS_BYTES: usize = 384;

fn bounded_audio_diagnostic_text(text: String) -> String {
    if text.len() <= MAX_AUDIO_DIAGNOSTIC_ERROR_CHARS_BYTES {
        return text;
    }
    let mut end = MAX_AUDIO_DIAGNOSTIC_ERROR_CHARS_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...(truncated)", &text[..end])
}

fn audio_diagnostic_kind(
    error: &hyperreactor_kernel::media::audio_stream::AudioStreamError,
) -> &'static str {
    use hyperreactor_kernel::media::audio_stream::AudioStreamError;
    match error {
        AudioStreamError::Input(_) => "input",
        AudioStreamError::InvalidChunkBytes { .. } => "invalid_chunk_bytes",
        AudioStreamError::ChunkBoundBelowFrame { .. } => "chunk_bound_below_frame",
        AudioStreamError::FormatChunkTooLarge { .. } => "format_chunk_too_large",
        AudioStreamError::TruncatedStreamData { .. } => "truncated_stream_data",
        AudioStreamError::ChunkDecode { .. } => "chunk_decode",
        AudioStreamError::DecodedFrameMismatch { .. } => "decoded_frame_mismatch",
    }
}

fn write_audio_diagnostic_line(out: &mut impl Write, record: &Value) -> std::io::Result<()> {
    let line = serde_json::to_string(record).map_err(std::io::Error::other)?;
    writeln!(out, "{line}")?;
    out.flush()
}

fn audio_diagnostic_failure(
    out: &mut impl Write,
    kind: &str,
    typed: String,
    chunks: usize,
    frames: u64,
) -> i32 {
    let record = json!({"schema": AUDIO_FILE_DIAGNOSTIC_SCHEMA, "event": "error", "kind": kind, "typed": typed, "chunks_emitted": chunks, "frames_emitted": frames, "diagnostic_only": true});
    if let Err(why) = write_audio_diagnostic_line(out, &record) {
        eprintln!("hr-host: audio-file: could not write diagnostic error: {why}");
        return EXIT_RUNTIME;
    }
    eprintln!("hr-host: audio-file: {typed}");
    EXIT_AUDIO_DIAGNOSTIC
}

/// `hr-host audio-file <path> [--max-chunk-bytes N]` is a read-only local-file diagnostic.
/// It streams chunks through the public bounded `AudioFileStream`, prints one JSON line per
/// canonical chunk (digests/lengths only, never raw audio/base64) and a final summary or typed
/// error line, and never constructs a Host, model, adapter, network request or timer.
fn run_audio_file_diagnostic(path: &Path, max_chunk_bytes: usize) -> i32 {
    use hyperreactor_kernel::{
        checkpoint::hex_bytes,
        media::audio_stream::{AudioFileStream, AudioStreamConfig},
        native::sha256,
    };
    let mut out = std::io::stdout().lock();
    let mut stream = match AudioFileStream::open(path, AudioStreamConfig::new(max_chunk_bytes)) {
        Ok(stream) => stream,
        Err(error) => {
            return audio_diagnostic_failure(
                &mut out,
                audio_diagnostic_kind(&error),
                bounded_audio_diagnostic_text(format!("{error:?}")),
                0,
                0,
            );
        }
    };
    let max_frames = stream.max_frames_per_chunk() as u64;
    let planned_chunks = stream.total_frames().div_ceil(max_frames.max(1));
    if planned_chunks > MAX_AUDIO_DIAGNOSTIC_CHUNKS {
        let typed = format!(
            "OutputLimit {{ planned_chunks: {planned_chunks}, limit: {MAX_AUDIO_DIAGNOSTIC_CHUNKS}, max_chunk_bytes: {max_chunk_bytes} }}"
        );
        return audio_diagnostic_failure(&mut out, "output_limit", typed, 0, 0);
    }
    let file_bytes = std::fs::metadata(path).map(|meta| meta.len()).ok();
    let mut total_canonical_wav_bytes = 0usize;
    let mut total_pcm_s16le_bytes = 0usize;
    loop {
        match stream.next_chunk() {
            Ok(Some(chunk)) => {
                let canonical_wav = chunk.canonical_wav();
                let pcm_s16le = chunk.pcm_s16le();
                let index = stream.chunks_emitted().saturating_sub(1);
                let first_frame = stream
                    .frames_emitted()
                    .saturating_sub(chunk.frames() as u64);
                let record = json!({
                    "schema": AUDIO_FILE_DIAGNOSTIC_SCHEMA,
                    "event": "chunk",
                    "diagnostic_only": true,
                    "index": index,
                    "first_frame": first_frame,
                    "frames": chunk.frames(),
                    "sample_rate": chunk.sample_rate(),
                    "channels": chunk.channels(),
                    "nominal_duration_us": chunk.duration_us(),
                    "pcm_s16le_bytes": pcm_s16le.len(),
                    "pcm_s16le_sha256": hex_bytes(&sha256(&pcm_s16le)),
                    "canonical_wav_bytes": canonical_wav.len(),
                    "canonical_wav_sha256": hex_bytes(&sha256(&canonical_wav)),
                });
                total_canonical_wav_bytes =
                    total_canonical_wav_bytes.saturating_add(canonical_wav.len());
                total_pcm_s16le_bytes = total_pcm_s16le_bytes.saturating_add(pcm_s16le.len());
                if let Err(why) = write_audio_diagnostic_line(&mut out, &record) {
                    eprintln!("hr-host: audio-file: could not write chunk record: {why}");
                    return EXIT_RUNTIME;
                }
            }
            Ok(None) => break,
            Err(error) => {
                return audio_diagnostic_failure(
                    &mut out,
                    audio_diagnostic_kind(&error),
                    bounded_audio_diagnostic_text(format!("{error:?}")),
                    stream.chunks_emitted(),
                    stream.frames_emitted(),
                );
            }
        }
    }
    let summary = json!({
        "schema": AUDIO_FILE_DIAGNOSTIC_SCHEMA,
        "event": "summary",
        "diagnostic_only": true,
        "status": "ok",
        "chunks": stream.chunks_emitted(),
        "frames": stream.frames_emitted(),
        "total_frames": stream.total_frames(),
        "sample_rate": stream.sample_rate(),
        "channels": stream.channels(),
        "chunk_bytes_bound": max_chunk_bytes,
        "max_frames_per_chunk": stream.max_frames_per_chunk(),
        "file_bytes": file_bytes,
        "data_bytes": stream.data_bytes(),
        "bytes_read": stream.bytes_read(),
        "canonical_wav_bytes_total": total_canonical_wav_bytes,
        "pcm_s16le_bytes_total": total_pcm_s16le_bytes,
        "end": "eof",
    });
    if let Err(why) = write_audio_diagnostic_line(&mut out, &summary) {
        eprintln!("hr-host: audio-file: could not write summary record: {why}");
        return EXIT_RUNTIME;
    }
    EXIT_OK
}

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some("audio-request") {
        return ExitCode::from(audio_request_cli::run(&raw[1..]) as u8);
    }
    if raw.first().map(String::as_str) == Some("voice-query") {
        return ExitCode::from(voice_query_cli::run(&raw[1..]) as u8);
    }
    if raw.first().map(String::as_str) == Some("goals") {
        #[cfg(feature = "sqlite")]
        return ExitCode::from(goals_cli::run(&raw[1..]) as u8);
        #[cfg(not(feature = "sqlite"))]
        {
            if matches!(raw.get(1).map(String::as_str), Some("--help" | "-h" | "help")) {
                println!("hr-host goals requires the sqlite feature. Rebuild with --features sqlite.");
                return ExitCode::SUCCESS;
            }
            let body = json!({"operation":"goals","valid":false,"error":{
                "code":"sqlite_unavailable","message":"goals requires the sqlite feature"
            }});
            eprintln!("hr-host: goals error {body}");
            return ExitCode::from(EXIT_CONFIG as u8);
        }
    }
    let audit_journal_read_cli = raw.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--audit-journal-read"
                | "--audit-journal-after-seq"
                | "--audit-journal-limit"
                | "--audit-journal-kind"
                | "--audit-journal-round"
                | "--audit-journal-failures-only"
                | "--audit-journal-trigger"
                | "--audit-journal-trigger-kernel"
                | "--audit-journal-trigger-slot"
                | "--audit-journal-trigger-generation"
        )
    });
    let audit_journal_cli = audit_journal_read_cli || raw.iter().any(|arg| arg == "--audit-journal-check" || arg == "--audit-journal-max-bytes");
    let args = match parse_args(raw.into_iter()) {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            #[cfg(not(feature = "sqlite"))]
            println!("This build has no SQLite support. The goals and privacy commands are unavailable.");
            return ExitCode::SUCCESS;
        }
        Err(_why) if audit_journal_read_cli => {
            return ExitCode::from(audit_journal_read_typed_error("invalid_argument", "invalid audit-journal-read argument; use --audit-journal-read <existing-path> [--audit-journal-after-seq N] [--audit-journal-limit 1..=1000] [--audit-journal-max-bytes 1024..=67108864] [--audit-journal-kind KIND] [--audit-journal-round N] [--audit-journal-failures-only] [--audit-journal-trigger LABEL] [--audit-journal-trigger-kernel N] [--audit-journal-trigger-slot N] [--audit-journal-trigger-generation N] and no Host/check options") as u8);
        }
        Err(_why) if audit_journal_cli => {
            return ExitCode::from(audit_journal_typed_error("invalid_argument", "invalid audit-journal-check argument; use --audit-journal-check <existing-path> [--audit-journal-max-bytes 1024..=67108864] and no Host options") as u8);
        }
        Err(why) => {
            eprintln!("hr-host: {why}\n{USAGE}");
            return ExitCode::from(EXIT_CONFIG as u8);
        }
    };
    if let Some(tokens) = args.privacy_cli.as_deref() {
        return ExitCode::from(run_privacy_cli(tokens) as u8);
    }
    if let Some(path) = args.audio_file.as_deref() {
        let bound = args
            .audio_max_chunk_bytes
            .unwrap_or(hyperreactor_kernel::media::audio_stream::DEFAULT_AUDIO_STREAM_CHUNK_BYTES);
        return ExitCode::from(run_audio_file_diagnostic(path, bound) as u8);
    }
    ExitCode::from(run(args) as u8)
}
