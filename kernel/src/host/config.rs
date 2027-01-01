//! Host configuration: the complete file format of the host process.
//!
//! `hr-host` reads one JSON document. Every section is optional in JSON: an
//! absent section is the default, never "off". Unknown fields are refused.
//!
//! Loading a file, resolving relative paths and starting the process belong to
//! the host binary. This module defines the shape, its defaults, the field
//! table `docs/CONFIG.md` is checked against, and the validation that turns a
//! document into a [`Resolved`] plan: every Trigger with its slot, Ring,
//! permission bits and host root grants, the model parameters and the set of
//! programs a Trigger may bind to.
//!
//! Validation never stops at the first problem: shape errors, contract
//! violations, dangling references and a missing key source are all reported
//! together as [`ConfigError`]s.
//!
//! Nothing here reads a secret. A model section names its key source (an
//! environment variable name or a key file path); the value is read by the
//! process and never becomes part of a configuration, a log line or an error.
use super::notices::NoticeConfig;
use crate::{
    Kernel, Rights, Ring,
    admission::Limits as AdmissionLimits,
    budget::ModelLimits,
    contract::{
        self, TriggerConfig,
        config::{Effort, Ring as ContractRing, TargetKind},
        field::{self, FieldPath, NodeKind},
        perm::{Level, Right, Verb},
    },
    entries::{Builtin, KERNEL_ID},
    content_class::ContentClass,
    host::program::{ANY_PROGRAM, TRACK_PROGRAM},
    obs::DEFAULT_PANEL_PORT,
    security,
    transport::ProviderConfig,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Largest slot table a configuration may ask for.
pub const MAX_SLOTS: usize = 1024;
/// Smallest JSONL file a rotation setting may ask for.
pub const MIN_ROTATE_BYTES: u64 = 4096;
/// File name used inside `obs.dir` when `obs.file` is not given.
pub const DEFAULT_JSONL_FILE: &str = "events.jsonl";

/// In-process trusted programs a host process can dispatch to, by name.
pub const TRUSTED_PROGRAMS: &[(&str, u64)] = &[
    ("kernel", KERNEL_ID),
    ("any_click", ANY_PROGRAM),
    ("track_click", TRACK_PROGRAM),
];

/// The whole host configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HostConfig {
    pub clock: ClockConfig,
    /// The `kernel` section. T04 named it `concurrency`; both spellings work.
    #[serde(alias = "kernel")]
    pub concurrency: ConcurrencyConfig,
    pub device: DeviceConfig,
    /// `null` runs program Triggers only, with zero model RPM (DR-22).
    pub model: Option<ModelConfig>,
    /// Additional host-approved endpoints. Never supplied by a Trigger.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub model_routes: Vec<HostModelRoute>,
    /// The context archive shared by model rounds and node anchors.
    pub archive: ArchiveConfig,
    pub programs: ProgramsConfig,
    /// Named read-only SQL Programs for `input.blocks[].source = "sql:<name>"`.
    pub sql_programs: SqlProgramsConfig,
    pub preroll: PreRollConfig,
    /// Host-local capture resource policy. `capture.change` bounds the
    /// change-driven watcher's own sampling (never a contract model FPS).
    pub capture: CaptureConfig,
    pub tools: ToolsConfig,
    /// Host-published tracking/prediction algorithms (G-12/P04). Default only
    /// the two builtin methods; trusted_rust factories are never read from JSON.
    pub tracking: TrackingConfig,
    /// Static symbol catalog entries for Symbols-protocol Triggers. Each one
    /// is installed as a kernel catalog offer before any Trigger is registered.
    pub symbols: Vec<SymbolConfig>,
    /// Trigger entries: a contract configuration plus the host fields
    /// `slot`, `ring`, `rights`, `owner`, `anchor`, `root_grants` and
    /// `management`. Each entry is checked by [`HostConfig::resolve`], not by
    /// serde.
    pub triggers: Vec<Value>,
    /// The `obs` section. T04 named it `observability`; both spellings work.
    #[serde(alias = "obs")]
    pub observability: ObservabilityConfig,
    /// Read-only provenance queries: off by default; when enabled the host
    /// keeps its own bounded, pre-redacted audit index and offers `trace`.
    pub audit: AuditQueryConfig,
    /// Optional durable checkpoint / restart recovery (off by default, zero I/O).
    pub checkpoint: CheckpointConfig,
    /// Restart policy; first version supports only `pause`.
    pub recovery: RecoveryConfig,
    pub panel: PanelConfig,
    pub security: SecurityConfig,
    /// Budgets. The section carries both halves of the union: T07's per-model
    /// limits and T04's host-wide capture budget, which the model round's
    /// assembly reads across the feeds of one Trigger.
    pub budget: BudgetConfig,
    /// Host-policy thresholds for volatile model notices. Not a Trigger leaf:
    /// a model cannot edit it and it never grants fires or lifetime.
    pub notices: NoticeConfig,
    /// Local trusted voice control plane. Not a Trigger leaf; a model cannot
    /// edit it. Disabled by default.
    pub voice: crate::voice::VoiceConfig,
}

/// Where the shared context archive lives when the resident host starts.
///
/// The default (`path = null`, `mode` unset) is `ephemeral`: a private SQLite
/// file in the process temporary directory (`%TEMP%` on Windows, `$TMPDIR`
/// elsewhere) that is a real WAL database and is written to disk even though
/// the host deletes it on a clean shutdown. It is NOT an in-memory archive.
///
/// `memory` asks for a pure in-memory archive. The resident host refuses it
/// explicitly: its asynchronous writer runs on a second SQLite connection,
/// and shared-cache memory has no WAL, so reader/writer concurrency returns
/// `SQLITE_LOCKED` instead of waiting (the defect W6-r4 replaced). A caller
/// that needs no disk writes must not use the resident host's archive.
///
/// `durable` requires `archive.path`: that file is opened (created when
/// missing) with the ordinary durable pragmas and is never deleted by us.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveMode {
    /// Private temporary file in the process temp directory; deleted on a
    /// clean host drop, left behind by a hard kill, swept at the next start.
    Ephemeral,
    /// Pure memory: explicitly refused by the resident host.
    Memory,
    /// The caller-supplied `archive.path`, kept across runs.
    Durable,
}

/// Time is injected (ARCHITECTURE I5). The host never reads a system clock on
/// The shared context archive. `path = null` opens a host-private EPHEMERAL
/// SQLite file in the process temporary directory (written to disk, removed
/// on clean exit), never a pure in-memory database. An explicit path opens
/// (or creates) that SQLite file so several host runs and independent
/// inspection connections see the same history. `mode` makes the choice
/// explicit; `memory` is refused by the resident host (see [`ArchiveMode`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArchiveConfig {
    pub path: Option<String>,
    /// `ephemeral` | `memory` | `durable`. Unset derives the mode from
    /// `path`: no path is `ephemeral`, an explicit path is `durable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ArchiveMode>,
}

impl ArchiveConfig {
    /// The effective mode, or the configuration error for a combination the
    /// resident host refuses. `None` is resolved from `path` so existing
    /// configurations keep their meaning: no path was always the private
    /// archive (now documented as `ephemeral`), a path was always the durable
    /// file.
    pub fn resolved_mode(&self) -> Result<ArchiveMode, (&'static str, String)> {
        let has_path = self
            .path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty());
        match (self.mode, has_path) {
            (None, false) => Ok(ArchiveMode::Ephemeral),
            (None, true) | (Some(ArchiveMode::Durable), true) => Ok(ArchiveMode::Durable),
            (Some(ArchiveMode::Ephemeral), false) => Ok(ArchiveMode::Ephemeral),
            (Some(ArchiveMode::Memory), _) => Err((
                "archive.mode",
                "`memory` is not available to the resident host: its asynchronous writer uses a second SQLite connection and shared-cache in-memory databases have no WAL (reader/writer concurrency returns SQLITE_LOCKED). Use `ephemeral` (a private temporary file, removed on clean exit) or set `archive.path` for a durable file".to_owned(),
            )),
            (Some(ArchiveMode::Ephemeral), true) => Err((
                "archive.mode",
                "`ephemeral` cannot be combined with archive.path; remove archive.path or use `durable`".to_owned(),
            )),
            (Some(ArchiveMode::Durable), false) => Err((
                "archive.mode",
                "`durable` requires archive.path".to_owned(),
            )),
        }
    }
}

/// Time is injected (ARCHITECTURE I5). The host never reads a system clock on
/// the scheduling thread; these knobs only bound how it uses injected time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClockConfig {
    /// Monotonic microseconds the host starts at.
    pub start_us: u64,
    /// Longest the host sleeps when nothing is due and nothing is in flight.
    /// Zero means "until an external event wakes the host".
    pub idle_wake_us: u64,
}

/// Slots, model admission and the receipt buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConcurrencyConfig {
    /// Trigger slots in the kernel.
    pub slots: usize,
    /// Model admission. `None` means no admission at all: a host with no model
    /// configured runs program Triggers with zero model RPM.
    pub admission: Option<AdmissionConfig>,
    /// Kernel receipt buffer capacity; zero disables recording.
    pub receipt_limit: usize,
}

impl Default for ConcurrencyConfig {
    fn default() -> Self {
        Self {
            slots: 16,
            admission: None,
            receipt_limit: 1024,
        }
    }
}

/// Model quota. Mirrors `admission::Limits`; the kernel validates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdmissionConfig {
    pub base_rpm: usize,
    pub hard_rpm: usize,
    pub voice_rpm: usize,
    pub concurrency: usize,
    pub voice_slots: usize,
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            base_rpm: 60,
            hard_rpm: 90,
            voice_rpm: 0,
            concurrency: 4,
            voice_slots: 0,
        }
    }
}

impl From<AdmissionConfig> for AdmissionLimits {
    fn from(config: AdmissionConfig) -> Self {
        Self {
            base_rpm: config.base_rpm,
            hard_rpm: config.hard_rpm,
            voice_rpm: config.voice_rpm,
            concurrency: config.concurrency,
            voice_slots: config.voice_slots,
        }
    }
}

/// How the host starts its trusted device process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    #[default]
    Browser,
    Stdio,
}

/// How the host starts the device adapter and how it drives it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceConfig {
    /// Browser launcher or an explicit adapter speaking the same protocol.
    pub kind: DeviceKind,
    /// Trusted executable path followed by individual arguments. No shell.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Node.js executable that runs the adapter script. A bare name uses PATH,
    /// while an explicit relative path is resolved by the host against config.
    pub node: String,
    /// Adapter script. A relative path resolves against the config file.
    pub adapter: String,
    /// Page the adapter opens. Without a scheme it is a local file, resolved
    /// against the config file and opened as a `file:` URL.
    pub url: String,
    /// Run the browser without a window.
    pub headless: bool,
    /// Persistent browser profile directory.
    pub user_data_dir: Option<String>,
    /// Browser channel the adapter launches (`chrome`, `msedge`, ...).
    pub channel: Option<String>,
    /// Additional source roots passed to adapters that implement a file URL
    /// allowlist, such as the controlled Firefox adapter.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_roots: Vec<String>,
    /// Additional HTTP(S) origins passed to adapters that implement an origin
    /// allowlist, such as the controlled Firefox adapter.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_origins: Vec<String>,
    /// Viewport the adapter asks the browser for: `WxH` with positive sides or
    /// `native`. `None` leaves the adapter default (1280x720).
    pub viewport: Option<String>,
    /// Device scale factor (display scaling) the adapter asks the browser for.
    /// `None` leaves the adapter default (1).
    pub device_scale_factor: Option<f64>,
    /// Image format asked for in `capture` requests.
    pub capture_format: String,
    /// JPEG quality in `capture` requests. The browser checks 0..=100 even for PNG.
    pub capture_quality: u8,
    /// How long a scene observation may be used to plan an effect. Zero means
    /// "always use the last observation"; the adapter still validates `epoch`.
    pub scene_max_age_us: u64,
    /// Longest an `act` request may wait in the adapter, in milliseconds.
    /// `None` lets the device decide.
    pub act_ttl_ms: Option<u64>,
    /// Requests the host keeps in flight towards the device. A job that would
    /// exceed it is refused before it reaches the device.
    pub max_pending: usize,
    /// How often the device pump drains the adapter while requests are in
    /// flight. The pump is device I/O on its own thread, never the kernel
    /// thread.
    pub wake_poll_us: u64,
    /// How long the pump blocks on its channel when nothing is in flight. The
    /// adapter trait has no arrival notification, so this bounds how long an
    /// unsolicited device message (an event, an `estop`) can wait.
    pub idle_poll_us: u64,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            kind: DeviceKind::Browser,
            command: Vec::new(),
            node: "node".to_owned(),
            adapter: "browser/adapter.mjs".to_owned(),
            url: String::new(),
            headless: true,
            user_data_dir: None,
            channel: None,
            allow_roots: Vec::new(),
            allow_origins: Vec::new(),
            viewport: None,
            device_scale_factor: None,
            capture_format: "jpeg".to_owned(),
            capture_quality: 90,
            scene_max_age_us: 0,
            act_ttl_ms: None,
            max_pending: 256,
            wake_poll_us: 500,
            idle_poll_us: 5_000,
        }
    }
}

/// Model transport settings. `null` runs program Triggers only and never opens
/// a connection (DR-22).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelConfig {
    /// A provider reached over HTTP.
    Http(HttpModelConfig),
    /// A scripted model for offline demos and the self-test.
    Script(ScriptModelConfig),
}

/// An HTTP model: which provider, which model and where the key comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpModelConfig {
    /// Provider name: `deepseek-official`, `opendesign-amr`, or a custom name
    /// that comes with `base_url`.
    pub provider: String,
    /// Responses endpoint. Overrides the endpoint of a preset provider.
    pub base_url: Option<String>,
    /// Override only the preset's tool forwarding policy for this endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_tools: Option<bool>,
    /// Model id sent in every request.
    pub model: String,
    /// Environment variable that holds the key. The name only.
    pub key_env: Option<String>,
    /// File that holds the key. The path only.
    pub key_file: Option<String>,
    /// Effort for Triggers that do not set `inference.effort`.
    pub effort: Option<Effort>,
    /// Output cap for Triggers that do not set `inference.max_output`.
    pub max_output: Option<u32>,
    /// Target time to first action, in milliseconds.
    pub target_ttfa_ms: Option<u32>,
}

/// A scripted model. The script file is a JSON document of scripted
/// responses; no socket is opened.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScriptModelConfig {
    /// Script file. A relative path resolves against the config file.
    pub path: String,
    /// Model name Triggers may name in `inference.model`.
    pub model: String,
    /// Provider name Triggers may name in `inference.provider`.
    pub provider: String,
}

impl ScriptModelConfig {
    pub(super) fn model_name(&self) -> &str {
        if self.model.is_empty() { DEFAULT_SCRIPT_MODEL } else { &self.model }
    }

    pub(super) fn provider_name(&self) -> &str {
        if self.provider.is_empty() { DEFAULT_SCRIPT_PROVIDER } else { &self.provider }
    }
}

impl Default for ModelConfig {
    fn default() -> Self {
        ModelConfig::Script(ScriptModelConfig {
            path: String::new(),
            model: DEFAULT_SCRIPT_MODEL.to_owned(),
            provider: DEFAULT_SCRIPT_PROVIDER.to_owned(),
        })
    }
}

/// Model name of a scripted model that names none.
pub const DEFAULT_SCRIPT_MODEL: &str = "scripted";
/// Provider name of a scripted model that names none.
pub const DEFAULT_SCRIPT_PROVIDER: &str = "scripted";

/// Environment variables the host process and its children need. A model key
/// may not be read from one of them: the host removes the variable it names
/// from its own environment before it starts a child.
pub const RESERVED_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SystemRoot",
    "WINDIR",
    "COMSPEC",
    "SYSTEMDRIVE",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMDATA",
    "APPDATA",
    "LOCALAPPDATA",
    "ALLUSERSPROFILE",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "HOME",
    "TEMP",
    "TMP",
    "TMPDIR",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_ARCHITEW6432",
    "PROCESSOR_IDENTIFIER",
    "OS",
    "COMPUTERNAME",
    "USERNAME",
    "USERDOMAIN",
    "LOGONSERVER",
    "SESSIONNAME",
    "PUBLIC",
    "NODE_OPTIONS",
    "NODE_PATH",
];

/// Program runners.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProgramsConfig {
    /// Longest the host waits for a program call to be answered, in
    /// milliseconds. Zero means five seconds.
    pub call_timeout_ms: u64,
    /// How often a queued invocation whose lane was full is retried, in
    /// microseconds. Zero means "retry on the next step".
    pub retry_us: u64,
    /// In-process trusted programs a Trigger may bind to, by name: `kernel`,
    /// `any_click`, `track_click`. The two tool programs need `tools.enabled`.
    pub trusted: Vec<String>,
    /// Managed (out-of-process) programs.
    pub managed: Option<ManagedConfig>,
    /// Upper bound of resident threads the in-process runner's pool keeps for
    /// program invocations. A pool that would need one more refuses the
    /// invocation, and the round fails with that reason. Zero closes the lane:
    /// no in-process program can start.
    pub pool_long_workers: usize,
}

impl Default for ProgramsConfig {
    fn default() -> Self {
        Self {
            call_timeout_ms: 0,
            retry_us: 0,
            trusted: Vec::new(),
            managed: None,
            pool_long_workers: 64,
        }
    }
}

/// Named read-only SQL Programs for `sql:<name>` input blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SqlProgramsConfig {
    pub programs: BTreeMap<String, SqlProgramConfig>,
}

/// One read-only SQL Program: bounded query text, text bindings and an
/// optional explicit node scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SqlProgramConfig {
    /// Query text passed to `sql_source::Program::new` (1..=8192 bytes).
    pub query: String,
    /// Text bindings for `?1`, `?2`, ... (at most 64).
    pub bindings: Vec<String>,
    /// Optional explicit node scope (`Program::over_nodes`, 1..=4096 nodes);
    /// `None` is `NodeScope::Visible` (whatever the caller may read).
    pub nodes: Option<Vec<i64>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayGrant {
    pub from: String,
    pub to: String,
}

/// Out-of-process program deployment. The compiler is not sandboxed, so only
/// host-reviewed sources are ever submitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ManagedConfig {
    /// Host-approved number of independent workers, each with its own job.
    pub max_workers: usize,
    /// Require a reviewed worker that understands ROI1 when enabled.
    pub roi_protocol: bool,
    pub roi_tiles: bool,
    pub roi_relay: bool,
    pub roi_inputs: Vec<String>,
    pub relay_grants: Vec<RelayGrant>,
    /// Directory that holds staging and artifact directories.
    pub root: String,
    /// First kernel revision id of this deployment.
    pub id_base: u64,
    /// `app_container` or `trusted_low_integrity`.
    pub runtime: String,
    /// Sources to deploy, in order. Submission `i` gets revision
    /// `id_base + i`.
    pub submissions: Vec<ManagedSubmission>,
}

impl Default for ManagedConfig {
    fn default() -> Self {
        Self {
            max_workers: 1,
            roi_protocol: false,
            roi_tiles: false,
            roi_relay: false,
            roi_inputs: Vec::new(),
            relay_grants: Vec::new(),
            root: "target/managed".to_owned(),
            id_base: 1 << 32,
            runtime: "trusted_low_integrity".to_owned(),
            submissions: Vec::new(),
        }
    }
}

/// Where a managed program comes from and how far it is trusted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSubmission {
    /// A closed list opts this submission into CALL1. Omission preserves FIFO.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<ManagedEntry>>,
    /// Single-file source. A relative path resolves against the config file.
    pub source: String,
    /// `rust` or `cpp`.
    pub language: String,
    /// Only `trusted` is deployable; `untrusted` is refused (DR-15).
    pub trust: TrustLevel,
}

/// A host-reviewed entry ceiling. Only the Trigger grants actual rights.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedEntry {
    pub name: String,
    pub rights: Vec<String>,
    #[serde(default)]
    pub exclusive: bool,
    #[serde(default)]
    pub concurrency: usize,
}

impl ManagedEntry {
    pub fn resolve(&self) -> Result<crate::entries::Entry, &'static str> {
        use crate::entries::{Access, Entry};
        if !is_identifier(&self.name) {
            return Err("invalid managed entry name");
        }
        let access = match (self.exclusive, self.concurrency) {
            (true, 0) => Access::Exclusive,
            (false, n @ 1..=4) => Access::Concurrent(n.try_into().expect("positive")),
            _ => return Err("use exclusive=true or concurrency between 1 and 4"),
        };
        let mut rights = Rights::default();
        for name in &self.rights {
            let (_, bit) = RIGHT_NAMES.iter().find(|(known, _)| known == name)
                .ok_or("unknown managed entry right")?;
            if rights.contains(*bit) {
                return Err("duplicate managed entry right");
            }
            rights = rights | *bit;
        }
        if !rights.contains(Rights::FIRE | Rights::RUN) {
            return Err("managed entries require fire and run");
        }
        Ok(Entry { access, rights, default: crate::programs::Policy::Ordered })
    }
}

/// Trust level of a managed submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    /// Reviewed by the host operator.
    Trusted,
    /// Model output or any unreviewed source. Never deployed.
    Untrusted,
}

/// Pre-roll: the frame timeline and the encoder pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PreRollConfig {
    /// Capacity of the frame timeline, in bytes.
    pub capacity_bytes: usize,
    /// How long a frame stays sampleable, in microseconds.
    pub retention_us: u64,
    /// Encoder threads. Encoding never runs on the host thread.
    pub encode_threads: usize,
    /// How early before an instant a capture is requested, in microseconds.
    /// A request is never issued more than half a frame period early, so that
    /// the frame it brings back still serves the instant it was asked for.
    pub lead_us: u64,
}

impl Default for PreRollConfig {
    fn default() -> Self {
        Self {
            capacity_bytes: 64 * 1024 * 1024,
            retention_us: 10_000_000,
            encode_threads: 2,
            lead_us: 50_000,
        }
    }
}

/// Host-local capture-related resources (not per-Trigger contract fields).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    pub change: ChangeWatchConfig,
}

/// Local sampling budget of the P07 change watcher. The model/program only
/// receives `FrameChange` events from the detector (settle/forced/anchor); this
/// interval is never a fixed model request cadence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChangeWatchConfig {
    /// Enable local frame-change sampling for valid frame_change Triggers.
    pub enabled: bool,
    /// Arm authorized watchers when an admitted local voice Query starts.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub voice_query_anchor: bool,
    /// Local capture interval in milliseconds (1..=10_000).
    pub sample_ms: u64,
    /// Bounded wait for one in-flight local capture before it is abandoned (1..=60_000).
    pub timeout_ms: u64,
    /// Maximum number of distinct feed watcher keys active at once (1..=256).
    pub max_watchers: usize,
    /// Maximum raw RGBA frame bytes the watcher accepts from one capture/reply.
    pub max_frame_bytes: usize,
}

impl Default for ChangeWatchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            voice_query_anchor: false,
            sample_ms: 50,
            timeout_ms: 500,
            max_watchers: 16,
            max_frame_bytes: 8 * 1024 * 1024,
        }
    }
}

/// The two host built-in tool programs and their signal Triggers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// Install `any_click` and `track_click` and bind their Triggers.
    pub enabled: bool,
    /// Slot of the `any` Trigger. `None` uses the second to last slot.
    pub any_slot: Option<usize>,
    /// Slot of the `track` Trigger. `None` uses the last slot.
    pub track_slot: Option<usize>,
    /// Production candidate feed: the host itself asks the device adapter for
    /// `candidates` snapshots and publishes only validated, scene-matched,
    /// authorization-live replies into `ToolState`. Off by default: a host
    /// without this section keeps the direct-injection path and never sends
    /// device `candidates` requests on its own.
    pub candidates: CandidateFeedConfig,
    /// Adapter-view producer for `track`: periodic captures are decoded into
    /// the ToolState view pool and configured tracks are bound from candidate
    /// identities. Off by default.
    pub vision: VisionConfig,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            any_slot: None,
            track_slot: None,
            candidates: CandidateFeedConfig::default(),
            vision: VisionConfig::default(),
        }
    }
}

/// One named track the vision feed binds from a candidate label. The first
/// captured frame that contains a matching candidate supplies the icon patch;
/// later frames follow the same identity and publish the latest view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisionTrackConfig {
    /// Name the model/tool passes as `{"track": "<name>"}`.
    pub name: String,
    /// Exact candidate label to bind on (for example "Go").
    pub label: String,
    /// Square icon patch side in CSS pixels (odd, 5..=63). Default 21.
    #[serde(default = "default_icon_px")]
    pub icon_px: u32,
    /// Physical speed bound for the icon tracker, pixels per second.
    #[serde(default = "default_speed")]
    pub speed_px_s: u32,
    /// Largest accepted gap between confirmed observations.
    #[serde(default = "default_gap")]
    pub max_gap_us: u64,
    /// Motion gate around the last position.
    #[serde(default = "default_error")]
    pub max_error_px: u32,
}
fn default_icon_px() -> u32 { 21 }
fn default_speed() -> u32 { 1_200 }
fn default_gap() -> u64 { 1_000_000 }
fn default_error() -> u32 { 48 }

/// Adapter-view producer for tracking: captures a CSS-pixel ROI, decodes it
/// into the ToolState view pool, and binds the configured tracks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VisionConfig {
    pub enabled: bool,
    /// Capture period in milliseconds. Also the maximum frame age budget base.
    pub refresh_ms: u64,
    /// Bounded wait for one capture before another may be requested.
    pub timeout_ms: u64,
    /// Maximum age of the latest view frame at a track validation.
    pub max_age_ms: u64,
    /// CSS-pixel ROI of the view (viewport origin). `None` is the viewport.
    pub roi: Option<CandidateRoi>,
    /// Named tracks bound from candidate labels.
    pub tracks: Vec<VisionTrackConfig>,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            refresh_ms: 100,
            timeout_ms: 1_000,
            max_age_ms: 800,
            roi: None,
            tracks: Vec::new(),
        }
    }
}

/// CSS-pixel listing rectangle for the candidate feed (viewport origin).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateRoi {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl CandidateRoi {
    pub fn to_adapter(self) -> crate::adapter::Rect {
        crate::adapter::Rect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

/// Host-driven candidate refresh from the device adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CandidateFeedConfig {
    /// Turn the production feed on. Requires `tools.enabled` and the tool
    /// Triggers to hold VIEW and HID.
    pub enabled: bool,
    /// Minimum interval between refresh requests, milliseconds.
    pub refresh_ms: u64,
    /// Maximum age of a published snapshot at reservation, milliseconds.
    pub max_age_ms: u64,
    /// How long one outstanding `candidates` request may wait before it is
    /// abandoned and a newer request may supersede it. A reply for the
    /// abandoned ticket is late and is never published.
    pub timeout_ms: u64,
    /// Optional CSS-pixel ROI; `None` lists the whole current viewport.
    pub roi: Option<CandidateRoi>,
}

impl Default for CandidateFeedConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            refresh_ms: 250,
            max_age_ms: 2_000,
            timeout_ms: 1_000,
            roi: None,
        }
    }
}
/// How a declared tracking/prediction algorithm is supplied. `builtin` names
/// the two host methods; `trusted_rust` only declares metadata — the actual
/// Predictor factory must be registered from trusted host code through
/// `Host::register_tracking_algorithm`. JSON can never carry code or source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackingAlgorithmKind {
    Builtin,
    TrustedRust,
}

/// One declared tracking algorithm version in the formal configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrackingAlgorithmConfig {
    pub name: String,
    pub version: u32,
    pub kind: TrackingAlgorithmKind,
    pub enabled: bool,
}
impl Default for TrackingAlgorithmConfig {
    fn default() -> Self {
        Self { name: String::new(), version: 1, kind: TrackingAlgorithmKind::Builtin, enabled: true }
    }
}

/// A pinned (name, version) reference, used as the host default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrackingAlgorithmRefConfig {
    pub name: String,
    pub version: u32,
}
impl Default for TrackingAlgorithmRefConfig {
    fn default() -> Self {
        Self { name: "last_position".to_owned(), version: 1 }
    }
}

fn default_tracking_algorithms() -> Vec<TrackingAlgorithmConfig> {
    vec![
        TrackingAlgorithmConfig { name: "last_position".to_owned(), version: 1, kind: TrackingAlgorithmKind::Builtin, enabled: true },
        TrackingAlgorithmConfig { name: "constant_velocity".to_owned(), version: 1, kind: TrackingAlgorithmKind::Builtin, enabled: true },
    ]
}

/// Host tracking/prediction algorithm declarations. Default: the two builtin
/// methods only, with `last_position` version 1 as the default choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrackingConfig {
    #[serde(default = "default_tracking_algorithms")]
    pub algorithms: Vec<TrackingAlgorithmConfig>,
    #[serde(rename = "default")]
    pub default_algorithm: TrackingAlgorithmRefConfig,
}
impl Default for TrackingConfig {
    fn default() -> Self {
        Self {
            algorithms: default_tracking_algorithms(),
            default_algorithm: TrackingAlgorithmRefConfig::default(),
        }
    }
}

/// One statically configured symbol mapping for a Symbols-protocol Trigger.
/// Configurations select it by `name` through `input.tools.tail` or a tools
/// input block. Runtime macro bindings are added by Ring 1 publications.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SymbolConfig {
    pub name: String,
    pub code: String,
    #[serde(default)]
    pub label: String,
    pub action: Value,
}

/// The local observation panel. Port `0` disables it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PanelConfig {
    /// Loopback port. `0` disables the panel.
    pub port: u16,
    /// Loopback address to bind.
    pub addr: String,
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PANEL_PORT,
            addr: "127.0.0.1".to_owned(),
        }
    }
}

/// Event bus and sinks. The host uses `bus_capacity` when the caller did not
/// size the bus it passed in; `jsonl` and `latency_samples` are read by the
/// sink and the model round (T07, T05).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ObservabilityConfig {
    /// Ring capacity of the event bus.
    pub bus_capacity: usize,
    /// Directory of the JSONL sink. `None` keeps events in memory only.
    pub dir: Option<String>,
    /// File name inside `dir`.
    pub file: String,
    /// Explicit JSONL path. Mutually exclusive with `dir`.
    pub jsonl: Option<String>,
    /// Rotate the current file before a line would push it past this size.
    pub rotate_bytes: u64,
    /// Rotated files kept beside the current one.
    pub max_backups: usize,
    /// Samples kept per latency bucket.
    pub latency_samples: usize,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            bus_capacity: 4096,
            dir: None,
            file: DEFAULT_JSONL_FILE.to_owned(),
            jsonl: None,
            rotate_bytes: 8 * 1024 * 1024,
            max_backups: 4,
            latency_samples: 64,
        }
    }
}

/// Optional durable append-only audit journal. Path None (default) disables
/// the feature and leaves all existing behavior untouched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuditJournalConfig {
    /// Local file path for the append-only redacted audit journal.
    pub path: Option<String>,
    /// Hard file size cap (bytes). Once reached new records are dropped and counted.
    pub max_bytes: u64,
    /// Call sync_data after each complete appended record. False uses OS cache only.
    pub fsync_each_record: bool,
}
impl Default for AuditJournalConfig {
    fn default() -> Self { Self { path: None, max_bytes: 8 * 1024 * 1024, fsync_each_record: false } }
}
/// Bounded provenance index configuration (P06/G-16). Disabled by default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuditQueryConfig {
    /// Explicit host opt-in for the read-only `trace` tool and the index.
    pub query_enabled: bool,
    /// Maximum audit records retained in process; oldest records are evicted
    /// and counted when full. Bounded to 1..=65536.
    pub capacity: usize,
    /// Optional durable append-only redacted journal; default path None disables.
    #[serde(default)]
    pub journal: AuditJournalConfig,
}

impl Default for AuditQueryConfig {
    fn default() -> Self {
        Self {
            query_enabled: false,
            capacity: 4096,
            journal: AuditJournalConfig::default(),
        }
    }
}

/// Durable dynamic-state checkpoint policy (P08 / G-06). This is host
/// configuration, not a Trigger contract leaf: models cannot edit it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointMode { #[default] Off, Durable }
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckpointFsync { #[default] #[serde(rename = "FULL")] Full }
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CheckpointConfig {
    pub mode: CheckpointMode,
    pub path: Option<String>,
    pub fsync: CheckpointFsync,
}
/// Restart policy. First version implements only safe `pause`; recovery.on_restart
/// = `resume_rebased` is parsed but refused by HostConfig validation (not silently
/// treated as pause).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryRestartMode { #[default] Pause, ResumeRebased }
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecoveryConfig { pub on_restart: RecoveryRestartMode }

/// Security policy applied at the commit point of every effect.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    /// The engine's own policy. The default is least privilege: an effect the
    /// adapter cannot prove (no element identity, no hit test) is denied.
    pub policy: security::Policy,
}

/// Budgets of the host: the model limits T07 reads and the host-wide capture
/// budget T04 added, which the model round's assembly applies across the
/// feeds of one Trigger (T05).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetConfig {
    /// Most images one round may send, across every feed. `None` is no limit.
    pub max_images: Option<u32>,
    /// Most image bytes one round may send, across every feed.
    pub max_bytes: Option<u64>,
    /// Most vision tokens one round may spend, across every feed.
    pub max_tokens: Option<u32>,
    /// Per-model limits (`budget::ModelLimits`). `null` takes the built-in
    /// preset of the configured model, or the default preset.
    pub model: Option<ModelLimits>,
}

/// The execution tier a host-configured Trigger runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// The ordinary tier: Ring, protocol and grants decide the surfaces.
    #[default]
    Normal,
    /// Optional Ring 2 pure-macro tier: a Symbols round whose only offers are
    /// the version-pinned characters Ring 1 bound to live granted macros.
    MacroOnly,
    /// Optional Ring 2 macro selector tier: a Functions round whose only tool
    /// is `run {"op": "<id>@<version>"}`, built every round from the live use
    /// grants and the non-empty output.macros allowlist. No core/tail tools,
    /// no tg, no free text and no direct action surface.
    MacroSelector,
}

/// The host fields of a Trigger entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TriggerHostFields {
    /// Kernel slot. `null` takes the lowest free slot.
    pub slot: Option<usize>,
    /// Management ceiling. `null` takes `identity.ring`.
    pub ring: Option<ContractRing>,
    /// Kernel permission bits by name. `null` takes the contract default:
    /// `fire`, `renew`, `commit`, plus `run` for a program or macro target.
    pub rights: Option<Vec<String>>,
    /// Creator. `null` takes `identity.owner`.
    pub owner: Option<String>,
    /// Context anchor. `null` takes `context.anchor`.
    pub anchor: Option<String>,
    /// Host root grants issued once the Trigger exists.
    pub root_grants: Vec<RootGrant>,
    /// Optional execution tier. `normal` (default) keeps the ordinary
    /// per-grant Ring behaviour; `macro_only` is the pure-macro Ring 2 trial.
    pub execution: ExecutionMode,
    /// Explicitly open the complete `tg` management grammar for a Ring 1
    /// model Trigger. False by default. This is host policy, not a permission:
    /// every command it exposes is still checked against the contract grants
    /// and the Ring policy before it runs.
    pub management: bool,
    /// Archive clearance this Trigger's round principals get; 0 by default.
    pub clearance: u8,
    /// Archive content-category names (`security`, `privacy`, `health`) this
    /// Trigger's principal may read; empty by default (none).
    pub content_classes: Vec<String>,
}

/// One host root grant: `holder` may exercise `right` on `target`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootGrant {
    /// `self` or the id of a Trigger this configuration registers (`T<n>`).
    pub holder: String,
    /// `self` or the id of a Trigger this configuration registers (`T<n>`).
    pub target: String,
    /// Contract permission name: a verb (`read`, `fire`, `new`, ...), a verb
    /// with a field prefix (`write:source.period_ms`) or a short name
    /// (`text`, `ms`, `effort`, `capture`, `tools`, `tg`, `ctx`, `fresh`).
    /// `get` and `pause` are accepted as well.
    pub right: String,
    /// `use`, `manage` or `manage_manage`.
    #[serde(default = "default_level")]
    pub level: Level,
}

fn default_level() -> Level {
    Level::Use
}

const HOST_TRIGGER_KEYS: &[&str] = &[
    "slot",
    "ring",
    "rights",
    "owner",
    "anchor",
    "root_grants",
    "execution",
    "management",
    "clearance",
    "content_classes",
];

/// Kernel permission bits by the name a configuration uses.
const RIGHT_NAMES: &[(&str, Rights)] = &[
    ("fire", Rights::FIRE),
    ("hid", Rights::HID),
    ("tts", Rights::TTS),
    ("hud", Rights::HUD),
    ("virtual", Rights::VIRTUAL),
    ("commit", Rights::COMMIT),
    ("revoke", Rights::REVOKE),
    ("renew", Rights::RENEW),
    ("condition", Rights::CONDITION),
    ("message", Rights::MESSAGE),
    ("frequency", Rights::FREQUENCY),
    ("capture", Rights::CAPTURE),
    ("view", Rights::VIEW),
    ("inference", Rights::INFERENCE),
    ("signal", Rights::SIGNAL),
    ("run", Rights::RUN),
    ("delegate_frame", Rights::DELEGATE_FRAME),
];

/// One problem found in a configuration. `path` locates it in the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub path: String,
    pub message: String,
}

impl ConfigError {
    pub fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

impl std::error::Error for ConfigError {}

/// Where a model key comes from. The value itself is never stored here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// Name of an environment variable.
    Env(String),
    /// Path of a key file.
    File(String),
}

/// The host explicitly authorizes the route and its input modalities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostModelRoute {
    pub model: ModelConfig,
    #[serde(default)]
    pub capabilities: crate::transport::ModelCapabilities,
}

/// The model a resolved configuration runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedModel {
    Http {
        provider: ProviderConfig,
        model: String,
        key: KeySource,
        effort: Option<Effort>,
        max_output: Option<u32>,
        target_ttfa_ms: Option<u32>,
    },
    Script {
        path: String,
        model: String,
        provider: String,
    },
}

impl ResolvedModel {
    /// The model name Triggers must name, when they name one.
    pub fn model(&self) -> &str {
        match self {
            Self::Http { model, .. } | Self::Script { model, .. } => model,
        }
    }

    /// The provider name Triggers must name, when they name one.
    pub fn provider(&self) -> &str {
        match self {
            Self::Http { provider, .. } => &provider.name,
            Self::Script { provider, .. } => provider,
        }
    }

    /// The effort for a Trigger that does not set one.
    pub fn default_effort(&self) -> Option<Effort> {
        match self {
            Self::Http { effort, .. } => *effort,
            Self::Script { .. } => None,
        }
    }

    /// The output cap for a Trigger that does not set one.
    pub fn default_max_output(&self) -> Option<u32> {
        match self {
            Self::Http { max_output, .. } => *max_output,
            Self::Script { .. } => None,
        }
    }

    /// Efforts the provider accepts for this model; empty accepts any.
    pub fn allowed_efforts(&self) -> &[String] {
        match self {
            Self::Http { provider, model, .. } => provider
                .models
                .as_ref()
                .and_then(|models| models.iter().find(|rule| rule.name == *model))
                .map_or(&[], |rule| rule.efforts.as_slice()),
            Self::Script { .. } => &[],
        }
    }
}

/// The programs a Trigger may bind to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedPrograms {
    /// In-process program ids.
    pub trusted: BTreeSet<u64>,
    /// Managed program ids, by the index of their submission.
    pub managed: BTreeMap<u64, usize>,
}

/// One Trigger ready to be registered.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedTrigger {
    /// Index in the `triggers` array.
    pub index: usize,
    /// Kernel slot the Trigger takes.
    pub slot: usize,
    /// Instance id the kernel assigns: `T<slot + 1>`.
    pub id: String,
    pub ring: Ring,
    pub rights: Rights,
    pub config: Arc<TriggerConfig>,
    /// Host root grants to issue once every Trigger exists.
    pub grants: Vec<PlannedGrant>,
    /// The Trigger binds to a managed program and waits for its version.
    pub managed: bool,
    /// Explicit host opt-in for the complete Ring 1 management grammar.
    pub management: bool,
    /// Explicit host execution tier for the pure-macro Ring 2 trial.
    pub execution: ExecutionMode,
    /// Host-only archive clearance for the Trigger's model principals.
    pub clearance: u8,
    /// Host-only semantic content categories the Trigger may read.
    pub content_classes: ContentClass,
}

/// One host root grant ready to be issued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedGrant {
    /// Instance id of the holder.
    pub holder: String,
    /// Instance id of the target.
    pub target: String,
    /// Authorization name `Harness::allow` takes: the right with its level
    /// marks (`read`, `@read`, `@@read`).
    pub op: String,
    /// The level the marks stand for.
    pub level: Level,
    /// The contract rights the name stands for, for the event stream.
    pub rights: Vec<Right>,
}

/// A validated configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub triggers: Vec<PlannedTrigger>,
    pub model: Option<ResolvedModel>,
    pub model_routes: Vec<(ResolvedModel, crate::transport::ModelCapabilities)>,
    pub programs: ResolvedPrograms,
}

/// JSON shape of one documented field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Uint,
    String,
    Bool,
    NullableBool,
    Object,
    NullableObject,
    Array,
    StringArray,
    NullableString,
    NullableUint,
    NullableNumber,
    /// Checked by the type that owns the field, not by the table.
    Any,
    /// `null`, or an object with a `kind` of `http` or `script`.
    Model,
    /// Trigger entries; each is checked by [`HostConfig::resolve`].
    Triggers,
}

impl Kind {
    /// Name used in the field table.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Uint => "uint",
            Self::String => "string",
            Self::Bool => "bool",
            Self::NullableBool => "bool|null",
            Self::Object => "object",
            Self::NullableObject => "object|null",
            Self::Array => "array",
            Self::StringArray => "string[]",
            Self::NullableString => "string|null",
            Self::NullableUint => "uint|null",
            Self::NullableNumber => "number|null",
            Self::Any => "any",
            Self::Model => "null | {kind: http|script, …}",
            Self::Triggers => "array",
        }
    }

    fn accepts(self, value: &Value) -> bool {
        match self {
            Self::Uint | Self::NullableUint => value.is_u64() || (value.is_null() && matches!(self, Self::NullableUint)),
            Self::NullableNumber => value.is_number() || value.is_null(),
            Self::String | Self::NullableString => {
                value.is_string() || (value.is_null() && matches!(self, Self::NullableString))
            }
            Self::Bool => value.is_boolean(),
            Self::NullableBool => value.is_boolean() || value.is_null(),
            Self::Object => value.is_object(),
            Self::NullableObject => value.is_object() || value.is_null(),
            Self::Array => value.is_array(),
            Self::StringArray => value.as_array().is_some_and(|items| items.iter().all(Value::is_string)),
            Self::Any => true,
            Self::Model => value.is_null() || value.is_object(),
            Self::Triggers => value.is_array(),
        }
    }
}

/// One documented field of the configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldDoc {
    /// Dotted path as written in the file; array elements are `[]`.
    pub path: &'static str,
    pub kind: Kind,
    /// Value when the field is absent.
    pub default: &'static str,
    /// What the field means.
    pub doc: &'static str,
}

const fn field(path: &'static str, kind: Kind, default: &'static str, doc: &'static str) -> FieldDoc {
    FieldDoc {
        path,
        kind,
        default,
        doc,
    }
}

/// Every field of the configuration file, in document order. The shape check
/// and `docs/CONFIG.md` both follow this table.
pub static FIELDS: &[FieldDoc] = &[
    field("clock.start_us", Kind::Uint, "0", "宿主单调时钟的起始微秒"),
    field("clock.idle_wake_us", Kind::Uint, "0", "空闲且无在途工作时最长睡眠的微秒数；0 表示睡到外部事件唤醒"),
    field("kernel.slots", Kind::Uint, "16", "内核 Trigger 槽位数（1–1024）"),
    field("kernel.receipt_limit", Kind::Uint, "1024", "内核回执缓冲容量；0 表示不记录"),
    field("kernel.admission", Kind::NullableObject, "null", "模型准入限额；缺省不设准入，纯程序配置下模型请求恒为 0"),
    field("kernel.admission.base_rpm", Kind::Uint, "60", "每分钟基础模型请求数（含语音）"),
    field("kernel.admission.hard_rpm", Kind::Uint, "90", "每分钟硬上限（含语音与临时提额）"),
    field("kernel.admission.voice_rpm", Kind::Uint, "0", "语音预留 RPM"),
    field("kernel.admission.concurrency", Kind::Uint, "4", "同时在途的模型轮次上限"),
    field("kernel.admission.voice_slots", Kind::Uint, "0", "语音预留并发槽"),
    field("device.kind", Kind::String, "\"browser\"", "设备启动方式，`browser` 或 `stdio`"),
    field("device.command", Kind::StringArray, "[]", "`stdio` 必填，首项为受信设备可执行文件路径，其余各项为独立参数"),
    field("device.node", Kind::String, "\"node\"", "运行适配器脚本的 Node.js 可执行文件"),
    field("device.adapter", Kind::String, "\"browser/adapter.mjs\"", "适配器脚本路径；相对路径以配置文件所在目录为基准"),
    field("device.url", Kind::String, "\"\"", "适配器打开的页面；不带协议时视为本地文件（以配置文件所在目录为基准）"),
    field("device.headless", Kind::Bool, "true", "无窗口运行浏览器"),
    field("device.user_data_dir", Kind::NullableString, "null", "持久化浏览器配置目录，省略或设为 `null` 使用临时目录，拒绝空白值和 NUL"),
    field("device.channel", Kind::NullableString, "null", "浏览器通道（`chrome`、`msedge` 等），省略或设为 `null` 使用适配器默认值，拒绝空白值和 NUL"),
    field("device.allow_roots", Kind::StringArray, "[]", "传给支持 file URL 白名单的浏览器适配器的允许根目录；路径按配置文件目录解析，空项和 NUL 被拒绝"),
    field("device.allow_origins", Kind::StringArray, "[]", "传给支持 HTTP(S) 来源白名单的浏览器适配器的精确 origin；空项和 NUL 被拒绝"),
    field("device.viewport", Kind::NullableString, "null", "适配器请求的视口：`native` 或 `WxH`（两边为正整数）；`null` 表示适配器默认 1280x720"),
    field("device.device_scale_factor", Kind::NullableNumber, "null", "设备像素比，指定时须为正的有限数。随附适配器在固定视口下默认使用 1，`native` 下须留为 `null` 并使用浏览器实际值"),
    field("device.capture_format", Kind::String, "\"jpeg\"", "`capture` 请求的图像格式"),
    field("device.capture_quality", Kind::Uint, "90", "`capture` 请求的 JPEG 质量；浏览器设备要求 0–100，选择 PNG 时也校验此范围"),
    field("device.scene_max_age_us", Kind::Uint, "0", "场景观测可用于规划效果的最长微秒数；0 表示总是用最近一次观测"),
    field("device.act_ttl_ms", Kind::NullableUint, "null", "`act` 请求在适配器里最多等待的毫秒数；缺省由设备决定"),
    field("device.max_pending", Kind::Uint, "256", "宿主对设备保持的在途请求上限；超过上限的作业在到达设备前被拒"),
    field("device.wake_poll_us", Kind::Uint, "500", "设备泵线程轮询适配器并唤醒宿主的间隔微秒数"),
    field("device.idle_poll_us", Kind::Uint, "5000", "没有在途请求时设备泵阻塞等待的微秒数上限；适配器没有到达通知，这个值界定一条主动消息（事件、紧停）最久等多久"),
    field("model", Kind::Model, "null", "模型传输：`null`（纯程序）、`{\"kind\":\"http\", …}` 或 `{\"kind\":\"script\", …}`"),
    field("model_routes", Kind::Array, "[]", "附加可信路由，每项含 model 对象及可选的 capabilities，要求供应端与模型组合唯一"),
    field("model_routes[].model", Kind::Model, "—", "与 model 相同的脚本或 HTTP 端点配置"),
    field("model_routes[].capabilities.text", Kind::Bool, "true", "允许文本输入"),
    field("model_routes[].capabilities.image", Kind::Bool, "true", "允许图像输入"),
    field("model_routes[].capabilities.video", Kind::Bool, "true", "允许视频帧输入"),
    field("model_routes[].capabilities.audio", Kind::Bool, "false", "允许音频输入"),
    field("model.kind", Kind::String, "—", "模型类型：`http` 或 `script`"),
    field("model.provider", Kind::String, "—", "供应端名：`deepseek-official`、`opendesign-amr`，或带 `base_url` 的自定义名"),
    field("model.base_url", Kind::NullableString, "null", "Responses 端点；覆盖预置供应端的端点。必须是 https，回环地址可用 http"),
    field("model.send_tools", Kind::NullableBool, "null", "是否发送工具定义与选择策略，未指定时沿用供应端预设"),
    field("model.model", Kind::String, "—", "请求里的模型名"),
    field("model.key_env", Kind::NullableString, "null", "保存密钥的环境变量名（只写名字）；与 `key_file` 二选一"),
    field("model.key_file", Kind::NullableString, "null", "保存密钥的文件路径；与 `key_env` 二选一"),
    field("model.effort", Kind::NullableString, "null", "未设置 `inference.effort` 的 Trigger 使用的思考强度"),
    field("model.max_output", Kind::NullableUint, "null", "未设置 `inference.max_output` 的 Trigger 使用的输出上限"),
    field("model.target_ttfa_ms", Kind::NullableUint, "null", "目标首动作时延（毫秒）"),
    field("model.path", Kind::String, "—", "脚本化模型的脚本文件路径（`kind: script`）"),
    field("archive.path", Kind::NullableString, "null", "上下文归档的 SQLite 文件路径；`null` 表示宿主私有临时文件（见 archive.mode），不是纯内存"),
    field("archive.mode", Kind::NullableString, "null", "归档模式：`ephemeral`（默认，无 path 时：%TEMP% 私有临时文件，真实 WAL 写盘，正常退出删除、强杀残留由下次启动清扫）、`durable`（需要 archive.path，持久保留），`memory`（纯内存，常驻宿主明确拒绝）"),
    field("programs.call_timeout_ms", Kind::Uint, "0", "程序等待回复的最长毫秒数；0 表示 5 秒"),
    field("programs.retry_us", Kind::Uint, "0", "程序队列满时重试入队的间隔微秒数"),
    field("programs.trusted", Kind::StringArray, "[]", "进程内可信程序清单：`kernel`、`any_click`、`track_click`；后两个需要 `tools.enabled`"),
    field("programs.pool_long_workers", Kind::Uint, "64", "进程内程序运行池的常驻线程上限；超过时调用以明确原因失败，0 表示关闭"),
    field("programs.managed", Kind::NullableObject, "null", "托管（进程外）程序部署"),
    field("programs.managed.root", Kind::String, "\"target/managed\"", "部署根目录，存放暂存与产物目录"),
    field("programs.managed.id_base", Kind::Uint, "4294967296", "托管程序的内核版本号，Trigger 的 `target.program.id` 写它"),
    field("programs.managed.roi_inputs", Kind::StringArray, "[]", "按单个显式 ROI 的 latest 窗口接收帧的托管 Trigger ID"),
    field("programs.managed.relay_grants", Kind::Array, "[]", "托管转委托调用授权，每项为来源和目标 Trigger ID"),
    field("programs.managed.relay_grants[].from", Kind::String, "—", "转委托来源 Trigger ID"),
    field("programs.managed.relay_grants[].to", Kind::String, "—", "转委托目标 Trigger ID"),
    field("programs.managed.roi_relay", Kind::Bool, "false", "允许 ROI 回执转委托，需同时启用 roi_protocol"),
    field("programs.managed.roi_tiles", Kind::Bool, "false", "允许 ROI2 多图块交付，需同时启用 roi_protocol"),
    field("programs.managed.roi_protocol", Kind::Bool, "false", "启用受信工作进程的 ROI1 只读映射协议"),
    field("programs.managed.runtime", Kind::String, "\"trusted_low_integrity\"", "运行隔离：`app_container` 或 `trusted_low_integrity`"),
    field("programs.managed.max_workers", Kind::Uint, "1", "宿主允许独立部署的工作进程数上限"),
    field("programs.managed.submissions", Kind::Array, "[]", "每项独立部署一个工作进程，按数组顺序分配程序 ID"),
    field("programs.managed.submissions[].entries", Kind::Array, "—", "显式入口表，启用 CALL1。省略时沿用旧协议"),
    field("programs.managed.submissions[].entries[].name", Kind::String, "—", "唯一函数名"),
    field("programs.managed.submissions[].entries[].rights", Kind::StringArray, "—", "入口权限上限，必须包含 fire 和 run"),
    field("programs.managed.submissions[].entries[].exclusive", Kind::Bool, "false", "独占整个程序实例"),
    field("programs.managed.submissions[].entries[].concurrency", Kind::Uint, "0", "非独占入口并发上限 1 到 4，独占时为 0"),
    field("programs.managed.submissions[].source", Kind::String, "—", "单文件源码路径；相对路径以配置文件所在目录为基准"),
    field("programs.managed.submissions[].language", Kind::String, "—", "源码语言：`rust` 或 `cpp`"),
    field("programs.managed.submissions[].trust", Kind::String, "—", "信任级别：只有 `trusted` 可部署，`untrusted` 一律拒绝"),
    field("sql_programs", Kind::Any, "{\"programs\":{}}", "命名只读 SQL Program：`programs.<name>.{query,bindings,nodes}`，供 `sql:<name>` 输入块读取"),
    field("preroll.capacity_bytes", Kind::Uint, "67108864", "帧时间轴容量（字节）"),
    field("preroll.retention_us", Kind::Uint, "10000000", "帧保持可取样的微秒数"),
    field("preroll.encode_threads", Kind::Uint, "2", "编码线程数；编码不在宿主线程上运行"),
    field("preroll.lead_us", Kind::Uint, "50000", "采集请求比理论时刻提前的微秒数；实际提前量不超过半个帧周期"),
    field("capture.change.enabled", Kind::Bool, "true", "启用有效 frame_change Trigger 的本地变化 watcher；关闭时不采样、不派发"),
    field("capture.change.voice_query_anchor", Kind::Bool, "false", "可信本地语音 Query 获准启动时，为已有权限的变化监听器请求锚点采样；不传递语音文本"),
    field("capture.change.sample_ms", Kind::Uint, "50", "watcher 本地采样间隔毫秒（1–10000）；是本地资源预算，不是模型请求频率"),
    field("capture.change.timeout_ms", Kind::Uint, "500", "watcher 单次在途采集最长等待毫秒（1–60000），超时放弃并记 Stale/Timeout"),
    field("capture.change.max_watchers", Kind::Uint, "16", "同时活跃的去重 watcher 上限（1–256）"),
    field("capture.change.max_frame_bytes", Kind::Uint, "8388608", "watcher 接受的最大单帧原始 RGBA 字节数；超限帧拒绝不缓冲"),
    field("tools.enabled", Kind::Bool, "true", "安装 `any_click` / `track_click` 并绑定它们的信号 Trigger"),
    field("tools.any_slot", Kind::NullableUint, "null", "`any` 工具 Trigger 的槽位；缺省用倒数第二个"),
    field("tools.track_slot", Kind::NullableUint, "null", "`track` 工具 Trigger 的槽位；缺省用最后一个"),
    field("tools.candidates.enabled", Kind::Bool, "false", "启用生产候选来源：宿主主动向设备适配器发 `candidates` 请求，校验后原子发布到 ToolState"),
    field("tools.candidates.refresh_ms", Kind::Uint, "250", "两次候选刷新请求的最小间隔（毫秒）"),
    field("tools.candidates.max_age_ms", Kind::Uint, "2000", "候选快照在预约时允许的最大年龄（毫秒）；超过即拒绝，不盲点"),
    field("tools.candidates.timeout_ms", Kind::Uint, "1000", "单个 candidates 请求有界等待超时（毫秒）；超时后另发新请求，旧回包视为迟到"),
    field("tools.candidates.roi", Kind::NullableObject, "null", "候选列出的 CSS 像素 ROI `{x,y,width,height}`；null 表示整个视口"),
    field("tools.vision.enabled", Kind::Bool, "false", "启用适配器视图生产者：周期 capture→解码→ToolState 视图池→按候选身份 bind_track"),
    field("tools.vision.refresh_ms", Kind::Uint, "100", "视图采集周期（毫秒）"),
    field("tools.vision.timeout_ms", Kind::Uint, "1000", "单个视图采集的有界等待超时（毫秒）"),
    field("tools.vision.max_age_ms", Kind::Uint, "800", "视图帧在 track 校验时允许的最大年龄（毫秒）"),
    field("tools.vision.roi", Kind::NullableObject, "null", "视图采集 CSS 像素 ROI `{x,y,width,height}`；null 表示整个视口"),
    field("tools.vision.tracks", Kind::Any, "[]", "命名追踪绑定列表：`{name,label,icon_px,speed_px_s,max_gap_us,max_error_px}`"),
    field("tracking.algorithms", Kind::Any, "两内置算法", "宿主发布的可选追踪/预测算法声明列表：`{name,version,kind,enabled}`；默认仅 `last_position@1` 与 `constant_velocity@1` 两内置（builtin）"),
    field("tracking.algorithms[].name", Kind::String, "—", "算法安全标识（ASCII 字母/数字/_/-，首字符字母或 _，≤64）；大小写敏感"),
    field("tracking.algorithms[].version", Kind::Uint, "1", "算法版本，正整数；与 name 组合唯一"),
    field("tracking.algorithms[].kind", Kind::String, "\"builtin\"", "算法来源：`builtin`（仅 last_position/constant_velocity@1）或 `trusted_rust`（工厂只能由宿主 Rust `Host::register_tracking_algorithm` 注册，JSON 不含代码/源码）"),
    field("tracking.algorithms[].enabled", Kind::Bool, "true", "该算法版本是否启用；禁用/删除后新调用拒绝，旧绑定在提交前复核失败零动作"),
    field("tracking.default.name", Kind::String, "\"last_position\"", "未指定算法时新建绑定使用默认算法名；必须指向已声明且 enabled 的算法"),
    field("tracking.default.version", Kind::Uint, "1", "默认算法的版本；必须与默认 name 一起精确指向已声明且 enabled 的条目"),
    field("symbols", Kind::Array, "[]", "静态符号目录；每项安装为一个 Symbols 协议可用符号，由 Trigger 的 input.tools.tail 选择"),
    field("symbols[].name", Kind::String, "—", "符号在工具目录里的名字"),
    field("symbols[].code", Kind::String, "—", "单个 ASCII 字母或数字，供 Symbols 输出绑定"),
    field("symbols[].label", Kind::String, "\"\"", "菜单里显示的动作说明"),
    field("symbols[].action", Kind::Any, "—", "内核动作对象，例如 {\"click\":{\"x\":1,\"y\":2}}"),
    field("triggers", Kind::Triggers, "[]", "初始 Trigger 列表；每一项是契约 `TriggerConfig` 加上宿主字段"),
    field("triggers[].slot", Kind::NullableUint, "null", "内核槽位；缺省取最小的空闲槽位"),
    field("triggers[].ring", Kind::NullableString, "null", "管理上限 Ring：`system`、`supervisor`、`reactor`；缺省取 `identity.ring`"),
    field("triggers[].rights", Kind::StringArray, "null", "内核权限位名列表。省略时授予 `fire`、`renew`、`commit`，程序或宏目标加 `run`，frame_change 来源加 `view` 和 `capture`"),
    field("triggers[].owner", Kind::NullableString, "null", "创建者；缺省取 `identity.owner`"),
    field("triggers[].anchor", Kind::NullableString, "null", "上下文锚点：`base`、`self` 或本配置登记的 `T<n>`；缺省取 `context.anchor`"),
    field("triggers[].root_grants", Kind::Array, "[]", "宿主根授权：Trigger 登记后由宿主发出"),
    field("triggers[].root_grants[].holder", Kind::String, "—", "持有者：`self` 或本配置登记的 `T<n>`"),
    field("triggers[].root_grants[].target", Kind::String, "—", "目标：`self` 或本配置登记的 `T<n>`"),
    field("triggers[].root_grants[].right", Kind::String, "—", "契约权限名，如 `read`、`write:source.period_ms`、`text`、`fire`、`get`、`pause`"),
    field("triggers[].root_grants[].level", Kind::String, "\"use\"", "级别：`use`、`manage`、`manage_manage`"),
    field("triggers[].management", Kind::Bool, "false", "显式为 Ring 1 模型 Trigger 打开完整 `tg` 管理语法；仅 `ring=supervisor`、`target.kind=llm`、`inference.protocol=functions` 且 `input.tools.core=true` 时有效；不授予任何权限"),
    field("triggers[].execution", Kind::String, "\"normal\"", "执行档：`normal` 为普通按授权执行；`macro_only` 为可选纯宏档，仅 Ring 2 Symbols Trigger 可用，要求 `output.macros` 非空、`output.free_text=false`、`input.tools.core=false`、无 tail/工具块，只暴露 Ring 1 绑定且版本钉死的获授权宏；`macro_selector` 为 Ring 2 Functions 选择器档，同一 fail-closed 限制但唯一工具是 `run {\"op\":\"<id>@<version>\"}`，枚举每轮从 `output.macros` 允许清单与 live use grant 刷新"),
    field("triggers[].clearance", Kind::Uint, "0", "宿主专用上下文归档清除级别 0–255；与 content_classes 为 AND：节点 clearance 不得高于调用者，且类别位必须全部在调用者允许集合内。模型 tg get 不可见，不可编辑"),
    field("triggers[].content_classes", Kind::StringArray, "[]", "宿主专用内容类别凭证：`security`、`privacy`、`health` 的任意子集；缺省 []（无类别凭证，任何带标签节点均不可读）。与 clearance 同时满足才可读；只影响后续读取/锚点/SQL/编辑，模型 tg get 不可见且不可修改"),
    field("obs.bus_capacity", Kind::Uint, "4096", "事件总线环形缓冲容量"),
    field("obs.dir", Kind::NullableString, "null", "JSONL 落盘目录；缺省只在内存里保留事件"),
    field("obs.file", Kind::String, "\"events.jsonl\"", "`obs.dir` 里的文件名"),
    field("obs.jsonl", Kind::NullableString, "null", "JSONL 落盘文件的完整路径；与 `obs.dir` 二选一"),
    field("obs.rotate_bytes", Kind::Uint, "8388608", "单个 JSONL 文件的大小上限，超过即轮转"),
    field("obs.max_backups", Kind::Uint, "4", "轮转后保留的备份文件数"),
    field("obs.latency_samples", Kind::Uint, "64", "每个时延分桶保留的样本数"),
    field("audit.query_enabled", Kind::Bool, "false", "显式启用只读溯源工具 `trace` 和有界内存审计索引；默认关闭且不保留审计记录"),
    field("audit.capacity", Kind::Uint, "4096", "`trace` 审计索引保留的事件数上限（1–65536）；满时淘汰最旧记录并计入 `audit.dropped`"),
    field("audit.journal.path", Kind::NullableString, "null", "（可选）本地 durable audit journal 文件路径；null/省略=关闭（默认）。只追加已脱敏 AuditRecord/哈希链，不改写/轮转；不读取网络路径"),
    field(
        "audit.journal.max_bytes",
        Kind::Uint,
        "8388608",
        "（可选）journal 文件大小硬上限，1024–67108864 字节；1024 容量的有界异步队列满或达上限时新记录丢弃并计 dropped_capacity，已有字节不改写",
    ),
    field(
        "audit.journal.fsync_each_record",
        Kind::Bool,
        "false",
        "（可选）每条完整记录追加后 sync_data；false 仅 OS 缓存。慢盘不阻塞 emit；写入错误使 journal fail-stop，true 仍不承诺硬件断电/跨盘持久, 非 exactly-once",
    ),
    field("checkpoint.mode", Kind::Any, "off", "`off`（默认，零 I/O）或 `durable`（原子checkpoint持久）"),
    field("checkpoint.path", Kind::Any, "null", "durable 时必填的 checkpoint 文件路径；与 archive.path 不同"),
    field("checkpoint.fsync", Kind::Any, "FULL", "checkpoint fsync 级别；首版仅接受 FULL"),
    field("recovery.on_restart", Kind::Any, "pause", "重启策略；首版只实现 `pause`（恢复后等待宿主显式 resume，`resume_rebased` 未实现并拒绝）"),
    field("panel.port", Kind::Uint, "17391", "面板的回环端口；0 表示禁用面板"),
    field("panel.addr", Kind::String, "\"127.0.0.1\"", "面板绑定的回环地址"),
    field("security.policy", Kind::Any, "最小授权", "安全引擎策略 `security::Policy`，见 `docs/SECURITY.md`"),
    field("budget.model", Kind::Any, "null", "模型上限 `budget::ModelLimits`；缺省取所配模型的预置值"),
    field("budget.max_images", Kind::NullableUint, "null", "一轮最多发送的图像张数（跨 Feed）；缺省不设上限"),
    field("budget.max_bytes", Kind::NullableUint, "null", "一轮最多发送的图像字节数（跨 Feed）；缺省不设上限"),
    field("budget.max_tokens", Kind::NullableUint, "null", "一轮最多消耗的视觉 token（跨 Feed）；缺省不设上限"),
    field("notices", Kind::Any, "默认阈值", "宿主策略：模型可见易失提示的临期阈值（非 Trigger 配置，模型不可编辑，也不授予额外轮数/寿命）"),
    field("notices.aging_fire_remaining", Kind::Uint, "3", "周期 Trigger 剩余轮数不超过此值时附带 [TG_AGING] 提示"),
    field("notices.aging_fire_used_pct", Kind::Uint, "75", "周期 Trigger 已用比例达到此百分比时附带 [TG_AGING] 提示"),
    field("notices.aging_ttl_ms", Kind::Uint, "3000", "周期 Trigger 剩余有效寿命不超过此毫秒值时附带 [TG_AGING] 提示"),
    field("voice", Kind::Any, "默认关闭", "宿主本地可信语音控制面配置（非 Trigger 配置，模型不可编辑）；不改变 admission.voice_* 预留语义"),
    field("voice.enabled", Kind::Bool, "false", "是否启用可信本地 voice 控制面；关闭时 Query/Redirect/Stop 均被拒绝且无效果、无事件"),
    field("voice.channel", Kind::String, "\"voice\"", "保留给语音 Query transcript 的外部通道名；必须与唯一 rpm_class=voice 模型 Trigger 的 source.external.channel 一致（或后者为 */空通配）"),
    field("voice.max_pending", Kind::Uint, "8", "尚未准入的 Query/partial utterance 有界等待队列长度（1..=1024）；满了明确拒绝新 utterance"),
    field("voice.max_utterance_bytes", Kind::Uint, "8192", "送入模型请求的 transcript 原始字节上限（1..=1048576）；超长按 UTF-8 字符边界确定性截断并说明 original_bytes/truncated"),
];

fn field_doc(path: &str) -> Option<&'static FieldDoc> {
    FIELDS.iter().find(|doc| doc.path == path)
}

/// Whether the table documents fields under `path`: an object node that has
/// no row of its own.
fn has_children(path: &str) -> bool {
    let nested = format!("{path}.");
    let listed = format!("{path}[]");
    FIELDS
        .iter()
        .any(|doc| doc.path.starts_with(&nested) || doc.path.starts_with(&listed))
}

/// The table path of a path as written in a file. `concurrency` and
/// `observability` are T04's names of the `kernel` and `obs` sections.
fn canonical(path: &str) -> String {
    for (old, new) in [("concurrency", "kernel"), ("observability", "obs")] {
        if path == old {
            return new.to_owned();
        }
        if let Some(rest) = path.strip_prefix(old).and_then(|rest| rest.strip_prefix('.')) {
            return format!("{new}.{rest}");
        }
    }
    path.to_owned()
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Every unknown field and every wrong JSON type of one object, against the
/// field table. Returns the object without the fields it refused, so the
/// caller can go on and report the semantic problems as well.
fn check_shape(value: &Value, path: &str, errors: &mut Vec<ConfigError>) -> Value {
    let Some(map) = value.as_object() else {
        errors.push(ConfigError::new(path, format!("expected an object, got {}", json_kind(value))));
        return Value::Null;
    };
    let mut clean = Map::new();
    for (key, child) in map {
        let written = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        let table = canonical(&written);
        let Some(doc) = field_doc(&table) else {
            if has_children(&table) {
                clean.insert(key.clone(), check_shape(child, &table, errors));
            } else {
                errors.push(ConfigError::new(&written, "unknown field"));
            }
            continue;
        };
        if !doc.kind.accepts(child) {
            errors.push(ConfigError::new(
                &written,
                format!("expected {}, got {}", doc.kind.label(), json_kind(child)),
            ));
            continue;
        }
        match doc.kind {
            Kind::Object | Kind::NullableObject => {
                if child.is_object() {
                    clean.insert(key.clone(), check_shape(child, &table, errors));
                } else {
                    clean.insert(key.clone(), Value::Null);
                }
            }
            Kind::Array => {
                let mut items = Vec::new();
                for item in child.as_array().into_iter().flatten() {
                    if item.is_object() {
                        items.push(check_shape(item, &format!("{table}[]"), errors));
                    } else {
                        errors.push(ConfigError::new(
                            format!("{table}[]"),
                            format!("expected an object, got {}", json_kind(item)),
                        ));
                    }
                }
                clean.insert(key.clone(), Value::Array(items));
            }
            _ => {
                clean.insert(key.clone(), child.clone());
            }
        }
    }
    Value::Object(clean)
}

fn section<T: DeserializeOwned>(map: &Map<String, Value>, key: &str, errors: &mut Vec<ConfigError>) -> Option<T> {
    let value = map.get(key)?;
    match serde_json::from_value(value.clone()) {
        Ok(value) => Some(value),
        Err(error) => {
            errors.push(ConfigError::new(key, error.to_string()));
            None
        }
    }
}

/// Every unknown field and wrong JSON type of a Trigger's contract part,
/// against the contract's own field registry.
fn check_contract(value: &Value, path: FieldPath, base: &str, errors: &mut Vec<ConfigError>) {
    match field::classify(&path) {
        NodeKind::Unknown => errors.push(ConfigError::new(format!("{base}.{path}"), "unknown field")),
        NodeKind::Leaf(spec) => {
            if !(spec.ty.accepts(value) || (value.is_null() && spec.optional())) {
                errors.push(ConfigError::new(
                    format!("{base}.{path}"),
                    format!("expected {}, got {}", spec.ty.label(), json_kind(value)),
                ));
            }
        }
        NodeKind::Struct => match value {
            Value::Object(map) => {
                for (key, child) in map {
                    check_contract(child, path.join_name(key), base, errors);
                }
            }
            Value::Null if field::is_optional_node(&path) => {}
            other => errors.push(ConfigError::new(
                format!("{base}.{path}"),
                format!("expected an object, got {}", json_kind(other)),
            )),
        },
        NodeKind::StructList => match value {
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    check_contract(item, path.join_index(index as u64), base, errors);
                }
            }
            other => errors.push(ConfigError::new(
                format!("{base}.{path}"),
                format!("expected an array, got {}", json_kind(other)),
            )),
        },
    }
}

fn kernel_ring(ring: ContractRing) -> Ring {
    match ring {
        ContractRing::System => Ring::System,
        ContractRing::Supervisor => Ring::Supervisor,
        ContractRing::Reactor => Ring::Reactor,
    }
}

fn instance_id(slot: usize) -> String {
    format!("T{}", slot + 1)
}

/// `true` for `base`, `self`, `T<n>[.<g>]`, `C<digits>` and `node:<id>`.
fn anchor_shaped(anchor: &str) -> bool {
    if anchor == "base" || anchor == "self" {
        return true;
    }
    if let Some(id) = anchor.strip_prefix("node:") {
        return !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || c.is_control());
    }
    if let Some(rest) = anchor.strip_prefix('T') {
        let (n, g) = rest.split_once('.').unwrap_or((rest, "1"));
        let positive = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok_and(|v| v > 0);
        return positive(n) && positive(g);
    }
    anchor.strip_prefix('C').is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// The contract rights an authorization name stands for, as `Harness` reads
/// it. `macro` and `policy` have no contract object and are refused.
fn grant_rights(name: &str) -> Option<Vec<Right>> {
    match name {
        "get" => Some(vec![Right::whole(Verb::Read)]),
        "pause" => Some(vec![Right::whole(Verb::Pause), Right::whole(Verb::Resume)]),
        "macro" | "policy" => None,
        other => Right::parse(other).ok().map(|right| vec![right]),
    }
}

/// Whether this host runs `function` of program `id`, and why not.
fn check_program_entry(id: u64, function: &str, programs: &ResolvedPrograms, managed: Option<&ManagedConfig>) -> Result<(), String> {
    if id == KERNEL_ID {
        return match Builtin::ALL.iter().find(|builtin| builtin.name() == function) {
            Some(_) => Ok(()),
            None => {
                let names: Vec<&str> = Builtin::ALL.iter().map(|builtin| builtin.name()).collect();
                Err(format!(
                    "the Kernel Program exports no entry `{function}` (exports: {})",
                    names.join(", ")
                ))
            }
        };
    }
    if let Some(&index) = programs.managed.get(&id) {
        if let Some(entries) = managed.and_then(|m| m.submissions.get(index))
            .and_then(|s| s.entries.as_ref())
        {
            return entries.iter().any(|e| e.name == function).then_some(())
                .ok_or_else(|| format!("undeclared managed entry `{function}`"));
        }
        // The host declares on the managed version the functions its Triggers
        // name, so any identifier is a function the worker may serve.
        return if is_identifier(function) {
            Ok(())
        } else {
            Err(format!("`{function}` is not a function name of letters, digits and underscores"))
        };
    }
    if id == ANY_PROGRAM || id == TRACK_PROGRAM {
        return if programs.trusted.contains(&id) && function == "click" {
            Ok(())
        } else {
            Err(format!("the tool program {id} exports only `click`"))
        };
    }
    let mut known: Vec<String> = programs.trusted.iter().map(|id| id.to_string()).collect();
    known.extend(programs.managed.keys().map(|id| id.to_string()));
    Err(format!(
        "program {id} is not installed by this host (installed: {})",
        known.join(", ")
    ))
}

fn is_identifier(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `self`, or the id of a Trigger this configuration registers.
fn resolve_name(
    name: &str,
    leaf: &str,
    own: &str,
    ids: &BTreeSet<String>,
    path: &str,
    errors: &mut Vec<ConfigError>,
) -> Option<String> {
    if name == "self" {
        return Some(own.to_owned());
    }
    if ids.contains(name) {
        return Some(name.to_owned());
    }
    errors.push(ConfigError::new(
        format!("{path}.{leaf}"),
        format!("`{name}` names no Trigger this configuration registers"),
    ));
    None
}

fn is_loopback_host(host: &str) -> bool {
    security::is_loopback_name(host)
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// An endpoint a model key may be sent to: https, or http on loopback only.
fn check_endpoint(url: &str) -> Result<(), String> {
    let parsed = security::parse_url(url).map_err(|error| format!("malformed URL: {}", error.describe()))?;
    if parsed.userinfo.is_some() {
        return Err("the URL must not carry userinfo".to_owned());
    }
    let host = parsed.host.filter(|host| !host.is_empty()).ok_or("the URL has no host")?;
    match parsed.scheme.to_ascii_lowercase().as_str() {
        "https" => Ok(()),
        "http" if is_loopback_host(host) => Ok(()),
        "http" => Err("plain http is only allowed for loopback addresses".to_owned()),
        other => Err(format!("unsupported scheme `{other}`; use https")),
    }
}

/// A Trigger entry after its host fields were applied.
struct Draft {
    index: usize,
    host: TriggerHostFields,
    config: TriggerConfig,
    effort_explicit: bool,
    rights: Rights,
}

// Some editors write a UTF-8 BOM. Only a configuration document may
// start with one, so keep the shared command parser unchanged.
fn parse_config_document(text: &str) -> Result<Value, Vec<ConfigError>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    super::unique_json::parse(text.as_bytes())
        .map_err(|error| vec![ConfigError::new("<document>", format!("invalid JSON: {error}"))])
}

impl HostConfig {
    /// Read, parse and shape-check a configuration file.
    pub fn load(path: &Path) -> Result<Self, Vec<ConfigError>> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| vec![ConfigError::new("<file>", format!("cannot read the configuration: {error}"))])?;
        Self::from_json_str(&text)
    }

    /// Read and fully validate a configuration file: shape, types and
    /// semantics in one report.
    pub fn check_file(path: &Path, now_us: u64) -> Result<(Self, Resolved), Vec<ConfigError>> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| vec![ConfigError::new("<file>", format!("cannot read the configuration: {error}"))])?;
        Self::check(&text, now_us)
    }

    /// Parse, shape-check and validate a document in one pass. A field the
    /// shape check refuses is left out of the semantic pass, so one run
    /// reports the unknown fields, the type errors and the semantic problems
    /// together.
    pub fn check(text: &str, now_us: u64) -> Result<(Self, Resolved), Vec<ConfigError>> {
        Self::check_with_clock(text, |_| now_us)
    }

    /// Validate a process startup using the document's `clock.start_us` plus
    /// elapsed boot time. Callers with an absolute host time use [`Self::check`].
    pub fn check_at_start(text: &str, elapsed_us: u64) -> Result<(Self, Resolved), Vec<ConfigError>> {
        Self::check_with_clock(text, |clock| clock.start_us.saturating_add(elapsed_us))
    }

    fn check_with_clock(
        text: &str,
        now_us: impl FnOnce(&ClockConfig) -> u64,
    ) -> Result<(Self, Resolved), Vec<ConfigError>> {
        let value = parse_config_document(text)?;
        let mut errors = Vec::new();
        let clean = check_shape(&value, "", &mut errors);
        let Some(config) = Self::from_cleaned(clean, &mut errors) else {
            errors.sort_by(|a, b| a.path.cmp(&b.path));
            return Err(errors);
        };
        match config.resolve(now_us(&config.clock)) {
            Ok(resolved) if errors.is_empty() => Ok((config, resolved)),
            Ok(_) => {
                errors.sort_by(|a, b| a.path.cmp(&b.path));
                Err(errors)
            }
            Err(more) => {
                errors.extend(more);
                errors.sort_by(|a, b| a.path.cmp(&b.path));
                Err(errors)
            }
        }
    }

    /// Parse and shape-check a configuration document: every unknown field
    /// and wrong JSON type is reported, section by section.
    pub fn from_json_str(text: &str) -> Result<Self, Vec<ConfigError>> {
        Self::from_value(parse_config_document(text)?)
    }

    /// Shape-check a parsed document and build the typed configuration.
    pub fn from_value(value: Value) -> Result<Self, Vec<ConfigError>> {
        let mut errors = Vec::new();
        let clean = check_shape(&value, "", &mut errors);
        match Self::from_cleaned(clean, &mut errors) {
            Some(config) if errors.is_empty() => Ok(config),
            _ => {
                errors.sort_by(|a, b| a.path.cmp(&b.path));
                Err(errors)
            }
        }
    }

    /// Build the typed configuration from a document whose shape was
    /// checked. Sections that fail to deserialize are reported and keep
    /// their defaults.
    fn from_cleaned(value: Value, errors: &mut Vec<ConfigError>) -> Option<Self> {
        let Value::Object(map) = value else {
            errors.push(ConfigError::new("<document>", "the configuration must be a JSON object"));
            return None;
        };
        for (alias, name) in [("kernel", "concurrency"), ("obs", "observability")] {
            if map.contains_key(alias) && map.contains_key(name) {
                errors.push(ConfigError::new(
                    alias,
                    format!("`{alias}` and `{name}` name the same section; keep one"),
                ));
            }
        }
        let mut config = HostConfig::default();
        if let Some(value) = section(&map, "clock", errors) {
            config.clock = value;
        }
        if let Some(value) = section(&map, "concurrency", errors) {
            config.concurrency = value;
        } else if let Some(value) = section(&map, "kernel", errors) {
            config.concurrency = value;
        }
        if let Some(value) = section(&map, "device", errors) {
            config.device = value;
        }
        if let Some(value) = section(&map, "model", errors) {
            config.model = value;
        }
        if let Some(value) = section(&map, "model_routes", errors) {
            config.model_routes = value;
        }
        if let Some(value) = section(&map, "archive", errors) {
            config.archive = value;
        }
        if let Some(value) = section(&map, "programs", errors) {
            config.programs = value;
        }
        if let Some(value) = section(&map, "sql_programs", errors) {
            config.sql_programs = value;
        }
        if let Some(value) = section(&map, "preroll", errors) {
            config.preroll = value;
        }
        if let Some(value) = section(&map, "capture", errors) {
            config.capture = value;
        }
        if let Some(value) = section(&map, "tools", errors) {
            config.tools = value;
        }
        if let Some(value) = section(&map, "tracking", errors) {
            config.tracking = value;
        }
        if let Some(value) = section(&map, "symbols", errors) {
            config.symbols = value;
        }
        if let Some(value) = section(&map, "triggers", errors) {
            config.triggers = value;
        }
        if let Some(value) = section(&map, "observability", errors) {
            config.observability = value;
        } else if let Some(value) = section(&map, "obs", errors) {
            config.observability = value;
        }
        if let Some(value) = section(&map, "audit", errors) {
            config.audit = value;
        }
        if let Some(value) = section(&map, "checkpoint", errors) {
            config.checkpoint = value;
        }
        if let Some(value) = section(&map, "recovery", errors) {
            config.recovery = value;
        }
        if let Some(value) = section(&map, "panel", errors) {
            config.panel = value;
        }
        if let Some(value) = section(&map, "security", errors) {
            config.security = value;
        }
        if let Some(value) = section(&map, "budget", errors) {
            config.budget = value;
        }
        if let Some(value) = section(&map, "notices", errors) {
            config.notices = value;
        }
        if let Some(value) = section(&map, "voice", errors) {
            config.voice = value;
        }
        Some(config)
    }

    /// The slots the tool Triggers take, when they are installed.
    pub fn tool_slots(&self) -> Option<(usize, usize)> {
        if !self.tools.enabled || self.concurrency.slots < 3 {
            return None;
        }
        let slots = self.concurrency.slots;
        Some((
            self.tools.any_slot.unwrap_or(slots - 2),
            self.tools.track_slot.unwrap_or(slots - 1),
        ))
    }

    /// Validate the whole document. `now_us` is the host clock at start.
    pub fn resolve(&self, now_us: u64) -> Result<Resolved, Vec<ConfigError>> {
        let mut errors = Vec::new();
        self.check_archive(&mut errors);
        self.check_voice(&mut errors);
        self.check_kernel(&mut errors);
        self.check_device(&mut errors);
        let model = self.model.as_ref().and_then(|m| Self::check_model(m, &mut errors));
        let mut model_routes = Vec::new();
        if !self.model_routes.is_empty() && self.model.is_none() {
            errors.push(ConfigError::new("model_routes", "additional routes require a default model"));
        }
        for (index, entry) in self.model_routes.iter().enumerate() {
            let mut issues = Vec::new();
            let candidate = Self::check_model(&entry.model, &mut issues);
            for error in issues {
                errors.push(ConfigError::new(format!("model_routes[{index}].{}", error.path), error.message));
            }
            if let Some(route) = candidate {
                if model.iter().chain(model_routes.iter().map(|(m, _)| m))
                    .any(|other| other.provider() == route.provider() && other.model() == route.model())
                {
                    errors.push(ConfigError::new(format!("model_routes[{index}]"), "duplicate provider and model"));
                }
                model_routes.push((route, entry.capabilities));
            }
        }
        let programs = self.check_programs(&mut errors);
        self.check_tools(&mut errors);
        self.check_tracking(&mut errors);
        self.check_capture_change(&mut errors);
        self.check_symbols(&mut errors);
        self.check_panel(&mut errors);
        self.check_observability(&mut errors);
        self.check_audit(&mut errors);
        self.check_checkpoint(&mut errors);
        self.check_budget(&mut errors);
        let triggers = self.plan_triggers(now_us, model.as_ref(), &model_routes, &programs, &mut errors);
        if let Some(managed) = &self.programs.managed {
            let find = |id: &str| triggers.iter().find(|t| t.managed && t.id == id);
            for (i, id) in managed.roi_inputs.iter().enumerate() {
                let valid = managed.roi_protocol && find(id).is_some_and(|source| {
                    source.rights.contains(Rights::VIEW)
                        && matches!(source.config.capture.feeds.as_slice(), [feed]
                            if feed.roi.is_some() && feed.window.latest.is_some())
                });
                if !valid {
                    errors.push(ConfigError::new(format!("programs.managed.roi_inputs[{i}]"),
                        "requires roi_protocol and a Managed Trigger with VIEW and one explicit latest ROI"));
                }
            }
            for (i, RelayGrant { from, to }) in managed.relay_grants.iter().enumerate() {
                let valid = managed.roi_relay && from != to
                    && find(from).is_some_and(|t| t.rights.contains(Rights::SIGNAL | Rights::DELEGATE_FRAME))
                    && find(to).is_some_and(|t| {
                        t.config.source.kind == crate::contract::config::SourceKind::Signal
                            && t.config.source.signal.as_ref()
                                .is_some_and(|s| s.name.is_empty() || s.name == "*")
                    });
                if !valid {
                    errors.push(ConfigError::new(format!("programs.managed.relay_grants[{i}]"),
                        "requires roi_relay, a Managed sender with SIGNAL and DELEGATE_FRAME and a distinct callable Managed signal target"));
                }
            }
        }
        if errors.is_empty() {
            Ok(Resolved {
                triggers,
                model,
                model_routes,
                programs,
            })
        } else {
            // One stable order for the whole report.
            errors.sort_by(|a, b| a.path.cmp(&b.path));
            Err(errors)
        }
    }

    /// The local voice control plane is host policy, bounded and disabled by
    /// default. These checks never change the existing admission.voice_*
    /// reserved-lane rules.
    fn check_voice(&self, errors: &mut Vec<ConfigError>) {
        use crate::voice::{MAX_PENDING_HARD, MAX_UTTERANCE_BYTES_HARD, MAX_VOICE_CHANNEL_BYTES};
        let voice = &self.voice;
        if voice.channel.trim().is_empty() || voice.channel.len() > MAX_VOICE_CHANNEL_BYTES {
            errors.push(ConfigError::new(
                "voice.channel",
                format!("the voice channel must be 1..={MAX_VOICE_CHANNEL_BYTES} non-blank bytes"),
            ));
        }
        if voice.max_pending == 0 || voice.max_pending > MAX_PENDING_HARD {
            errors.push(ConfigError::new(
                "voice.max_pending",
                format!("voice.max_pending must be 1..={MAX_PENDING_HARD}, got {}", voice.max_pending),
            ));
        }
        if voice.max_utterance_bytes == 0 || voice.max_utterance_bytes > MAX_UTTERANCE_BYTES_HARD {
            errors.push(ConfigError::new(
                "voice.max_utterance_bytes",
                format!("voice.max_utterance_bytes must be 1..={MAX_UTTERANCE_BYTES_HARD}, got {}", voice.max_utterance_bytes),
            ));
        }
    }

    /// The archive mode contract: the default is a private temporary file on
    /// disk, `memory` is refused explicitly, and `durable` needs a path.
    #[cfg(not(feature = "sqlite"))]
    pub(super) fn standalone_archive_check(&self) -> Result<(), ConfigError> {
        let path = if self.archive.mode.is_some() || self.archive.path.is_some() {
            "archive"
        } else if self.checkpoint.mode != CheckpointMode::Off {
            "checkpoint.mode"
        } else if !self.sql_programs.programs.is_empty() {
            "sql_programs"
        } else {
            return Ok(());
        };
        Err(ConfigError::new(path, "this build has no SQL archive support"))
    }

    fn check_archive(&self, errors: &mut Vec<ConfigError>) {
        #[cfg(not(feature = "sqlite"))]
        if let Err(error) = self.standalone_archive_check() {
            errors.push(error);
        }
        if let Err((path, why)) = self.archive.resolved_mode() {
            errors.push(ConfigError::new(path, why));
        }
    }

    fn check_kernel(&self, errors: &mut Vec<ConfigError>) {
        let slots = self.concurrency.slots;
        if slots == 0 || slots > MAX_SLOTS {
            errors.push(ConfigError::new(
                "kernel.slots",
                format!("the slot count must be between 1 and {MAX_SLOTS}, got {slots}"),
            ));
        }
        if let Some(limits) = &self.concurrency.admission {
            if limits.base_rpm == 0 {
                errors.push(ConfigError::new("kernel.admission.base_rpm", "must be at least 1"));
            }
            if limits.base_rpm > limits.hard_rpm {
                errors.push(ConfigError::new(
                    "kernel.admission.hard_rpm",
                    format!("hard_rpm {} is below base_rpm {}", limits.hard_rpm, limits.base_rpm),
                ));
            }
            if limits.voice_rpm > limits.base_rpm {
                errors.push(ConfigError::new(
                    "kernel.admission.voice_rpm",
                    format!("voice_rpm {} exceeds base_rpm {}", limits.voice_rpm, limits.base_rpm),
                ));
            }
            if limits.concurrency == 0 {
                errors.push(ConfigError::new("kernel.admission.concurrency", "must be at least 1"));
            }
            if limits.voice_slots > limits.concurrency {
                errors.push(ConfigError::new(
                    "kernel.admission.voice_slots",
                    format!("voice_slots {} exceeds concurrency {}", limits.voice_slots, limits.concurrency),
                ));
            }
            if (limits.voice_slots == 0) != (limits.voice_rpm == 0) {
                errors.push(ConfigError::new(
                    "kernel.admission.voice_slots",
                    "the voice reservation needs both voice_rpm and voice_slots, or neither",
                ));
            }
        }
    }
    fn check_capture_change(&self, errors: &mut Vec<ConfigError>) {
        let c = &self.capture.change;
        if !(1..=10_000).contains(&c.sample_ms) {
            errors.push(ConfigError::new("capture.change.sample_ms", "must be between 1 and 10000"));
        }
        if !(1..=60_000).contains(&c.timeout_ms) {
            errors.push(ConfigError::new("capture.change.timeout_ms", "must be between 1 and 60000"));
        }
        if !(1..=256).contains(&c.max_watchers) {
            errors.push(ConfigError::new("capture.change.max_watchers", "must be between 1 and 256"));
        }
        if c.max_frame_bytes < 16 {
            errors.push(ConfigError::new("capture.change.max_frame_bytes", "must be at least 16 bytes"));
        }
    }
    fn check_symbols(&self, errors: &mut Vec<ConfigError>) {
        let mut names: Vec<&str> = Vec::new();
        for (index, symbol) in self.symbols.iter().enumerate() {
            let base = format!("symbols[{index}]");
            if symbol.name.is_empty()
                || symbol.name.len() > 128
                || symbol.name.chars().any(char::is_whitespace)
            {
                errors.push(ConfigError::new(
                    format!("{base}.name"),
                    "a symbol name must be 1–128 bytes without whitespace",
                ));
            } else if names.contains(&symbol.name.as_str()) {
                errors.push(ConfigError::new(
                    format!("{base}.name"),
                    format!("symbol name `{}` is declared more than once", symbol.name),
                ));
            } else {
                names.push(&symbol.name);
            }
            let code = symbol.code.as_bytes();
            if code.len() != 1 || !code[0].is_ascii_alphanumeric() {
                errors.push(ConfigError::new(
                    format!("{base}.code"),
                    "a symbol code must be one ASCII letter or digit",
                ));
            }
            if symbol.label.len() > 64 || symbol.label.chars().any(char::is_control) {
                errors.push(ConfigError::new(
                    format!("{base}.label"),
                    "a symbol label is at most 64 bytes without control characters",
                ));
            }
            match serde_json::from_value::<crate::tools::Action>(symbol.action.clone()) {
                Ok(action) => {
                    if super::intents::effect_of_action(&action).is_none() {
                        errors.push(ConfigError::new(
                            format!("{base}.action"),
                            "the action has no host effect mapping (check the target and action kind)",
                        ));
                    }
                }
                Err(_) => {
                    errors.push(ConfigError::new(
                        format!("{base}.action"),
                        "the action must be a kernel action object such as {\"click\":{\"x\":1,\"y\":2}}",
                    ));
                }
            }
        }
    }

    fn check_device(&self, errors: &mut Vec<ConfigError>) {
        if self.device.kind == DeviceKind::Stdio {
            let device = &self.device;
            if device.command.first().is_none_or(|path| path.trim().is_empty()) {
                errors.push(ConfigError::new("device.command", "stdio needs an executable file path"));
            }
            if device.command.iter().any(|arg| arg.contains('\0')) {
                errors.push(ConfigError::new("device.command", "a device argument contains a null character"));
            }
            let defaults = DeviceConfig::default();
            for (field, changed) in [
                ("device.node", device.node != defaults.node),
                ("device.adapter", device.adapter != defaults.adapter),
                ("device.url", !device.url.is_empty()),
                ("device.headless", !device.headless),
                ("device.user_data_dir", device.user_data_dir.is_some()),
                ("device.channel", device.channel.is_some()),
                ("device.allow_roots", !device.allow_roots.is_empty()),
                ("device.allow_origins", !device.allow_origins.is_empty()),
                ("device.viewport", device.viewport.is_some()),
                ("device.device_scale_factor", device.device_scale_factor.is_some()),
            ] {
                if changed {
                    errors.push(ConfigError::new(field, "this option requires device.kind browser"));
                }
            }
            return;
        }
        if !self.device.command.is_empty() {
            errors.push(ConfigError::new("device.command", "this option requires device.kind stdio"));
        }
        if self.device.node.trim().is_empty() {
            errors.push(ConfigError::new("device.node", "the Node.js executable must be named"));
        }
        if self.device.adapter.trim().is_empty() {
            errors.push(ConfigError::new("device.adapter", "the adapter script must be named"));
        }
        if self.device.url.trim().is_empty() {
            errors.push(ConfigError::new("device.url", "the page the adapter opens must be named"));
        }
        if self.device.capture_quality > 100 {
            errors.push(ConfigError::new(
                "device.capture_quality",
                "browser capture quality must be between 0 and 100",
            ));
        }
        // An empty profile path would resolve to the configuration directory.
        // An empty channel would bypass the adapter's default channel.
        for (field, value) in [
            ("device.user_data_dir", &self.device.user_data_dir),
            ("device.channel", &self.device.channel),
        ] {
            if value.as_deref().is_some_and(|s| s.trim().is_empty() || s.contains('\0')) {
                errors.push(ConfigError::new(field, "omit this option or supply a nonblank value without null characters"));
            }
        }
        for (field, values) in [
            ("device.allow_roots", &self.device.allow_roots),
            ("device.allow_origins", &self.device.allow_origins),
        ] {
            for value in values {
                if value.trim().is_empty() || value.contains('\0') {
                    errors.push(ConfigError::new(field, "each entry must be nonblank and contain no null characters"));
                }
            }
        }
        if let Some(viewport) = &self.device.viewport {
            let size = viewport.split_once('x').is_some_and(|(w, h)| {
                let positive = |side: &str| {
                    !side.is_empty()
                        && side.bytes().all(|byte| byte.is_ascii_digit())
                        && side.parse::<u32>().is_ok_and(|value| value > 0)
                };
                positive(w) && positive(h)
            });
            if viewport != "native" && !size {
                errors.push(ConfigError::new(
                    "device.viewport",
                    "the viewport must be `native` or look like `1280x720` with positive sides",
                ));
            }
        }
        if let Some(scale) = self.device.device_scale_factor {
            if !scale.is_finite() || scale <= 0.0 {
                errors.push(ConfigError::new(
                    "device.device_scale_factor",
                    "the device scale factor must be a positive finite number",
                ));
            }
        }
    }

    fn check_model(model: &ModelConfig, errors: &mut Vec<ConfigError>) -> Option<ResolvedModel> {
        match model {
            ModelConfig::Http(http) => {
                if http.provider.trim().is_empty() {
                    errors.push(ConfigError::new("model.provider", "the provider must be named"));
                }
                if http.model.trim().is_empty() {
                    errors.push(ConfigError::new("model.model", "the model must be named"));
                }
                let preset = match http.provider.as_str() {
                    "deepseek-official" => Some(ProviderConfig::deepseek_official()),
                    "opendesign-amr" => Some(ProviderConfig::opendesign_amr()),
                    _ => None,
                };
                let mut provider = match (preset, &http.base_url) {
                    (Some(preset), _) => Some(preset),
                    (None, Some(_)) => Some(ProviderConfig {
                        name: http.provider.clone(),
                        endpoint: String::new(),
                        accept_event_stream: true,
                        send_tools: true,
                        max_output_tokens: None,
                        models: None,
                        connect_timeout: Duration::from_secs(8),
                        response_timeout: Duration::from_secs(30),
                        stream_timeout: Duration::from_secs(90),
                        idle_timeout: None,
                        idle_connection_age: Duration::from_secs(90),
                    }),
                    (None, None) => {
                        errors.push(ConfigError::new(
                            "model.provider",
                            format!(
                                "unknown provider `{}`; known providers are `deepseek-official` and `opendesign-amr`, a custom provider needs `base_url`",
                                http.provider
                            ),
                        ));
                        None
                    }
                };
                if let (Some(provider), Some(send)) = (&mut provider, http.send_tools) {
                    provider.send_tools = send;
                }
                if let Some(base_url) = &http.base_url {
                    match check_endpoint(base_url) {
                        Ok(()) => {
                            if let Some(provider) = &mut provider {
                                provider.endpoint = base_url.clone();
                            }
                        }
                        Err(why) => errors.push(ConfigError::new("model.base_url", why)),
                    }
                }
                if let Some(models) = provider.as_ref().and_then(|provider| provider.models.as_ref())
                    && !models.iter().any(|rule| rule.name == http.model)
                {
                    let served: Vec<&str> = models.iter().map(|rule| rule.name.as_str()).collect();
                    errors.push(ConfigError::new(
                        "model.model",
                        format!(
                            "model `{}` is not served by provider `{}` (serves: {})",
                            http.model,
                            http.provider,
                            served.join(", ")
                        ),
                    ));
                }
                let key = match (&http.key_env, &http.key_file) {
                    (Some(_), Some(_)) => {
                        errors.push(ConfigError::new(
                            "model.key_env",
                            "give exactly one key source: `key_env` or `key_file`",
                        ));
                        None
                    }
                    (None, None) => {
                        errors.push(ConfigError::new(
                            "model.key_env",
                            "no key source: set `key_env` (an environment variable name) or `key_file` (a path)",
                        ));
                        None
                    }
                    (Some(name), None) => {
                        if name.is_empty()
                            || name.contains(['=', '\0'])
                            || name.chars().any(|c| c.is_whitespace() || c.is_control())
                        {
                            errors.push(ConfigError::new(
                                "model.key_env",
                                "an environment variable name must be non-empty and carry no whitespace, `=` or control character",
                            ));
                            None
                        } else if RESERVED_ENV.iter().any(|reserved| reserved.eq_ignore_ascii_case(name)) {
                            errors.push(ConfigError::new(
                                "model.key_env",
                                format!(
                                    "`{name}` is a system variable the host and its children need; name a variable of your own"
                                ),
                            ));
                            None
                        } else {
                            Some(KeySource::Env(name.clone()))
                        }
                    }
                    (None, Some(path)) => {
                        if path.trim().is_empty() {
                            errors.push(ConfigError::new("model.key_file", "the key file path must be non-empty"));
                            None
                        } else {
                            Some(KeySource::File(path.clone()))
                        }
                    }
                };
                if http.max_output == Some(0) {
                    errors.push(ConfigError::new("model.max_output", "must be at least 1"));
                }
                if http.target_ttfa_ms == Some(0) {
                    errors.push(ConfigError::new("model.target_ttfa_ms", "must be at least 1"));
                }
                let key = key?;
                let provider = provider?;
                Some(ResolvedModel::Http {
                    provider,
                    model: http.model.clone(),
                    key,
                    effort: http.effort,
                    max_output: http.max_output,
                    target_ttfa_ms: http.target_ttfa_ms,
                })
            }
            ModelConfig::Script(script) => {
                if script.path.trim().is_empty() {
                    errors.push(ConfigError::new("model.path", "the script file must be named"));
                }
                Some(ResolvedModel::Script {
                    path: script.path.clone(),
                    model: script.model_name().to_owned(),
                    provider: script.provider_name().to_owned(),
                })
            }
        }
    }

    fn check_programs(&self, errors: &mut Vec<ConfigError>) -> ResolvedPrograms {
        let mut trusted = BTreeSet::new();
        trusted.insert(KERNEL_ID);
        for (index, name) in self.programs.trusted.iter().enumerate() {
            let path = format!("programs.trusted[{index}]");
            match TRUSTED_PROGRAMS.iter().find(|(known, _)| known == name) {
                Some((_, id)) => {
                    if (*id == ANY_PROGRAM || *id == TRACK_PROGRAM) && !self.tools.enabled {
                        errors.push(ConfigError::new(
                            path,
                            format!("`{name}` is a tool program and needs `tools.enabled`: true"),
                        ));
                    }
                    trusted.insert(*id);
                }
                None => {
                    let known: Vec<&str> = TRUSTED_PROGRAMS.iter().map(|(name, _)| *name).collect();
                    errors.push(ConfigError::new(
                        path,
                        format!("unknown in-process program `{name}`; this host provides {}", known.join(", ")),
                    ));
                }
            }
        }
        let mut managed = BTreeMap::new();
        if let Some(config) = &self.programs.managed {
            if (config.roi_tiles || config.roi_relay) && !config.roi_protocol {
                errors.push(ConfigError::new(
                    "programs.managed.roi_protocol",
                    "roi_tiles and roi_relay require roi_protocol",
                ));
            }
            if !matches!(config.runtime.as_str(), "app_container" | "trusted_low_integrity") {
                errors.push(ConfigError::new(
                    "programs.managed.runtime",
                    format!("unknown runtime `{}`; use `app_container` or `trusted_low_integrity`", config.runtime),
                ));
            }
            if config.submissions.is_empty() {
                errors.push(ConfigError::new(
                    "programs.managed.submissions",
                    "no source to deploy: list at least one managed program",
                ));
            } else if config.submissions.len() > config.max_workers {
                errors.push(ConfigError::new(
                    "programs.managed.submissions",
                    "submission count exceeds programs.managed.max_workers",
                ));
            }
            for (index, submission) in config.submissions.iter().enumerate() {
                let path = format!("programs.managed.submissions[{index}]");
                if submission.trust == TrustLevel::Untrusted {
                    errors.push(ConfigError::new(
                        format!("{path}.trust"),
                        "untrusted sources are never deployed: the compiler is not sandboxed, only host-reviewed sources are accepted",
                    ));
                }
                if !matches!(submission.language.as_str(), "rust" | "cpp") {
                    errors.push(ConfigError::new(
                        format!("{path}.language"),
                        format!("unsupported language `{}`; use `rust` or `cpp`", submission.language),
                    ));
                }
                if let Some(entries) = &submission.entries {
                    let mut seen = BTreeSet::new();
                    if entries.is_empty() {
                        errors.push(ConfigError::new(format!("{path}.entries"), "entry list cannot be empty"));
                    }
                    for (i, entry) in entries.iter().enumerate() {
                        if !seen.insert(&entry.name) {
                            errors.push(ConfigError::new(format!("{path}.entries[{i}].name"), "duplicate entry"));
                        }
                        if let Err(why) = entry.resolve() {
                            errors.push(ConfigError::new(format!("{path}.entries[{i}]"), why));
                        }
                    }
                }
                if submission.source.trim().is_empty() {
                    errors.push(ConfigError::new(format!("{path}.source"), "the source file must be named"));
                }
                let id = config.id_base.checked_add(index as u64);
                match id {
                    Some(id) if id != 0 && !trusted.contains(&id) => {
                        managed.insert(id, index);
                    }
                    _ => errors.push(ConfigError::new(
                        "programs.managed.id_base",
                        format!(
                            "revision {} collides with a reserved in-process program id",
                            id.unwrap_or(u64::MAX)
                        ),
                    )),
                }
            }
        }
        ResolvedPrograms { trusted, managed }
    }

    /// Validate the host tracking algorithm declarations: safe identifier
    /// names, positive versions, uniqueness of (name,version), builtin names
    /// limited to the two host methods at version 1, and a default that names
    /// a declared enabled algorithm. Whether a trusted_rust entry actually has
    /// a host-registered factory is known only to Host (JSON declares metadata,
    /// never code).
    fn check_tracking(&self, errors: &mut Vec<ConfigError>) {
        use crate::host::tracking::{is_builtin_algorithm, is_safe_algorithm_name};
        let tracking = &self.tracking;
        let mut seen = BTreeSet::new();
        for (index, entry) in tracking.algorithms.iter().enumerate() {
            let path = format!("tracking.algorithms[{index}]");
            if !is_safe_algorithm_name(&entry.name) {
                errors.push(ConfigError::new(
                    format!("{path}.name"),
                    "a tracking algorithm name must be a non-empty safe identifier (ASCII letters/digits/_/-, starting with a letter or _, at most 64 characters)",
                ));
            }
            if entry.version == 0 {
                errors.push(ConfigError::new(format!("{path}.version"), "an algorithm version must be a positive integer"));
            }
            if entry.kind == TrackingAlgorithmKind::Builtin && !is_builtin_algorithm(&entry.name, entry.version) {
                errors.push(ConfigError::new(
                    path.clone(),
                    "kind=builtin is only valid for last_position and constant_velocity version 1; other algorithms need kind=trusted_rust and a host-registered factory",
                ));
            }
            if entry.kind == TrackingAlgorithmKind::TrustedRust && is_builtin_algorithm(&entry.name, entry.version) {
                errors.push(ConfigError::new(
                    path.clone(),
                    "last_position@1 and constant_velocity@1 are reserved builtin ids and must be declared kind=builtin, never trusted_rust; higher versions of those names may be trusted_rust",
                ));
            }
            if !seen.insert((entry.name.clone(), entry.version)) {
                errors.push(ConfigError::new(path.clone(), format!("duplicate tracking algorithm (name={}, version={}); (name,version) must be unique", entry.name, entry.version)));
            }
        }
        let chosen = &tracking.default_algorithm;
        if !is_safe_algorithm_name(&chosen.name) || chosen.version == 0 {
            errors.push(ConfigError::new("tracking.default", "the default tracking algorithm must name a safe identifier and a positive version"));
        } else {
            match tracking.algorithms.iter().find(|entry| entry.name == chosen.name && entry.version == chosen.version) {
                None => errors.push(ConfigError::new(
                    "tracking.default",
                    format!("default tracking algorithm {}@{} is unknown (not declared in tracking.algorithms)", chosen.name, chosen.version),
                )),
                Some(entry) if !entry.enabled => errors.push(ConfigError::new(
                    "tracking.default",
                    format!("default tracking algorithm {}@{} is disabled", chosen.name, chosen.version),
                )),
                Some(_) => {}
            }
        }
    }

    fn check_tools(&self, errors: &mut Vec<ConfigError>) {
        let slots = self.concurrency.slots;
        let feed = &self.tools.candidates;
        if feed.enabled {
            if !self.tools.enabled {
                errors.push(ConfigError::new(
                    "tools.candidates.enabled",
                    "the candidate feed needs tools.enabled: the tool Triggers authorize it",
                ));
            }
            if feed.refresh_ms == 0 {
                errors.push(ConfigError::new(
                    "tools.candidates.refresh_ms",
                    "the refresh interval must be at least 1 ms",
                ));
            }
            if feed.max_age_ms == 0 {
                errors.push(ConfigError::new(
                    "tools.candidates.max_age_ms",
                    "a candidate snapshot must have a positive maximum age",
                ));
            }
            if feed.timeout_ms == 0 || feed.timeout_ms <= feed.refresh_ms {
                errors.push(ConfigError::new(
                    "tools.candidates.timeout_ms",
                    "the request timeout must be greater than the refresh interval",
                ));
            }
            if let Some(roi) = feed.roi
                && (roi.width == 0 || roi.height == 0 || roi.x < 0 || roi.y < 0)
            {
                errors.push(ConfigError::new(
                    "tools.candidates.roi",
                    "the listing rectangle must have positive size and non-negative origin",
                ));
            }
        }
        let vision = &self.tools.vision;
        if vision.enabled {
            if !self.tools.enabled {
                errors.push(ConfigError::new(
                    "tools.vision.enabled",
                    "the adapter view producer needs tools.enabled: the track tool Trigger authorizes it",
                ));
            }
            if vision.refresh_ms == 0 || vision.max_age_ms == 0 || vision.timeout_ms <= vision.refresh_ms {
                errors.push(ConfigError::new(
                    "tools.vision",
                    "refresh_ms and max_age_ms must be positive and timeout_ms greater than refresh_ms",
                ));
            }
            let mut names = BTreeSet::new();
            for (index, track) in vision.tracks.iter().enumerate() {
                let path = format!("tools.vision.tracks[{index}]");
                if track.name.trim().is_empty()
                    || track.name.len() > 8192
                    || track.name.chars().any(char::is_control)
                    || !names.insert(track.name.clone())
                {
                    errors.push(ConfigError::new(
                        path.clone(),
                        "a track needs a non-blank, unique name without control characters and at most 8192 bytes",
                    ));
                }
                if track.label.is_empty() {
                    errors.push(ConfigError::new(path.clone(), "a track needs a candidate label"));
                }
                if track.icon_px < 5 || track.icon_px > 63 || track.icon_px % 2 == 0 {
                    errors.push(ConfigError::new(path.clone(), "icon_px must be odd and in 5..=63"));
                }
                if track.speed_px_s == 0 || track.max_gap_us < vision.max_age_ms.saturating_mul(1_000) || track.max_error_px == 0 {
                    errors.push(ConfigError::new(path, "speed_px_s and max_error_px must be positive and max_gap_us at least max_age_ms"));
                }
            }
        }
        if !self.tools.enabled {
            return;
        }
        if slots < 3 {
            errors.push(ConfigError::new(
                "tools.enabled",
                format!("the two tool Triggers need at least 3 slots, the kernel has {slots}"),
            ));
            return;
        }
        let (any, track) = self.tool_slots().expect("at least three slots");
        if any >= slots {
            errors.push(ConfigError::new("tools.any_slot", format!("slot {any} is outside the {slots} slots")));
        }
        if track >= slots {
            errors.push(ConfigError::new("tools.track_slot", format!("slot {track} is outside the {slots} slots")));
        }
        if any == track {
            errors.push(ConfigError::new("tools.track_slot", format!("both tool Triggers ask for slot {any}")));
        }
    }

    fn check_panel(&self, errors: &mut Vec<ConfigError>) {
        match self.panel.addr.parse::<IpAddr>() {
            Ok(addr) if addr.is_loopback() => {}
            Ok(_) => errors.push(ConfigError::new("panel.addr", "the panel binds loopback addresses only")),
            Err(_) => errors.push(ConfigError::new(
                "panel.addr",
                format!("`{}` is not an IP address; use `127.0.0.1` or `::1`", self.panel.addr),
            )),
        }
    }

    fn check_observability(&self, errors: &mut Vec<ConfigError>) {
        let obs = &self.observability;
        if obs.jsonl.is_some() && obs.dir.is_some() {
            errors.push(ConfigError::new("obs.jsonl", "give either `jsonl` or `dir`, not both"));
        }
        if obs.rotate_bytes < MIN_ROTATE_BYTES {
            errors.push(ConfigError::new(
                "obs.rotate_bytes",
                format!("the rotation size must be at least {MIN_ROTATE_BYTES} bytes"),
            ));
        }
        if obs.file.is_empty() || obs.file.contains(['/', '\\', ':']) || obs.file == "." || obs.file == ".." {
            errors.push(ConfigError::new("obs.file", "the file name must be a plain name inside `obs.dir`"));
        }
    }

    fn check_audit(&self, errors: &mut Vec<ConfigError>) {
        // Retention is never unbounded; audit is off unless explicitly opted in.
        if self.audit.capacity == 0 || self.audit.capacity > 65_536 {
            errors.push(ConfigError::new(
                "audit.capacity",
                "audit.capacity must be between 1 and 65536 records",
            ));
        }
        if let Some(path) = self.audit.journal.path.as_deref() {
            if path.trim().is_empty() {
                errors.push(ConfigError::new("audit.journal.path", "audit.journal.path must be a non-empty local file path when set; use null to disable"));
            }
        }
        if self.audit.journal.max_bytes < 1024 || self.audit.journal.max_bytes > 64 * 1024 * 1024 {
            errors.push(ConfigError::new("audit.journal.max_bytes", "audit.journal.max_bytes must be between 1024 and 67108864 bytes"));
        }
    }

    fn check_checkpoint(&self, errors: &mut Vec<ConfigError>) {
        if self.recovery.on_restart != RecoveryRestartMode::Pause {
            errors.push(ConfigError::new("recovery.on_restart", "recovery.on_restart=resume_rebased is not implemented in checkpoint schema v1; use pause"));
        }
        let path = self.checkpoint.path.as_deref().map(str::trim).filter(|p| !p.is_empty());
        if self.checkpoint.mode == CheckpointMode::Durable {
            let Some(path) = path else {
                errors.push(ConfigError::new("checkpoint.path", "checkpoint.path is required when checkpoint.mode=durable"));
                return;
            };
            match self.archive.resolved_mode() {
                Ok(ArchiveMode::Durable) if self.archive.path.as_deref().is_some_and(|p| !p.trim().is_empty()) => {}
                _ => errors.push(ConfigError::new("checkpoint.mode", "checkpoint.mode=durable requires archive.path with durable archive mode so committed context nodes survive with the checkpoint")),
            }
            if let Some(archive_path) = self.archive.path.as_deref().map(str::trim) {
                let same = std::path::Path::new(path) == std::path::Path::new(archive_path);
                if same || path.eq_ignore_ascii_case(archive_path) {
                    errors.push(ConfigError::new("checkpoint.path", "checkpoint.path must not be the archive.path file"));
                }
            }
        }
        let _ = self.checkpoint.fsync; // only FULL exists in the enum; invalid values fail JSON parsing
    }

    fn check_budget(&self, errors: &mut Vec<ConfigError>) {
        if let Some(limits) = &self.budget.model
            && let Err(why) = limits.validate()
        {
            errors.push(ConfigError::new("budget.model", why));
        }
    }

    /// The model limits in force: the configured ones, else the preset of the
    /// model, else the default preset.
    fn model_limits(&self, model: Option<&ResolvedModel>) -> ModelLimits {
        if let Some(limits) = &self.budget.model {
            return limits.clone();
        }
        model
            .and_then(|model| ModelLimits::preset(model.model()))
            .unwrap_or_default()
    }

    fn plan_triggers(
        &self,
        now_us: u64,
        model: Option<&ResolvedModel>,
        routes: &[(ResolvedModel, crate::transport::ModelCapabilities)],
        programs: &ResolvedPrograms,
        errors: &mut Vec<ConfigError>,
    ) -> Vec<PlannedTrigger> {
        let slots = self.concurrency.slots;
        let reserved: BTreeSet<usize> = self.tool_slots().map(|(any, track)| [any, track].into_iter().collect()).unwrap_or_default();


        // Parse every entry and apply its host fields.
        let mut drafts: Vec<Draft> = Vec::new();
        for (index, entry) in self.triggers.iter().enumerate() {
            let base = format!("triggers[{index}]");
            let Some(map) = entry.as_object() else {
                errors.push(ConfigError::new(&base, format!("a trigger entry must be an object, got {}", json_kind(entry))));
                continue;
            };
            let mut host_map = Map::new();
            let mut contract_map = Map::new();
            for (key, value) in map {
                if HOST_TRIGGER_KEYS.contains(&key.as_str()) {
                    host_map.insert(key.clone(), value.clone());
                } else {
                    contract_map.insert(key.clone(), value.clone());
                }
            }
            let host: TriggerHostFields = match serde_json::from_value(Value::Object(host_map)) {
                Ok(host) => host,
                Err(error) => {
                    errors.push(ConfigError::new(&base, format!("host fields: {error}")));
                    continue;
                }
            };
            let host_before = errors.len();
            let _allowed_classes: ContentClass = host.content_classes.iter().enumerate().fold(
                ContentClass::NONE,
                |mask, (position, name)| match ContentClass::parse_name(name) {
                    Some(class) => mask | class,
                    None => {
                        errors.push(ConfigError::new(
                            format!("{base}.content_classes[{position}]"),
                            format!("unknown content class `{name}`; use `security`, `privacy` or `health`"),
                        ));
                        mask
                    }
                },
            );
            if errors.len() != host_before {
                continue;
            }
            let before = errors.len();
            check_contract(&Value::Object(contract_map.clone()), FieldPath::root(), &base, errors);
            if errors.len() != before {
                // One entry, one stable order: by path.
                errors[before..].sort_by(|a, b| a.path.cmp(&b.path));
                continue;
            }
            let mut config = match TriggerConfig::from_value(&Value::Object(contract_map.clone())) {
                Ok(config) => config,
                Err(error) => {
                    errors.push(ConfigError::new(&base, format!("invalid trigger configuration: {error}")));
                    continue;
                }
            };
            let given = |section: &str, leaf: &str| -> Option<&Value> {
                contract_map.get(section).and_then(|value| value.get(leaf))
            };
            if given("identity", "id").is_some_and(|id| !id.as_str().is_some_and(str::is_empty)) {
                errors.push(ConfigError::new(
                    format!("{base}.identity.id"),
                    "the instance id is assigned at registration; leave it out",
                ));
            }
            let ring = match (host.ring, given("identity", "ring")) {
                (Some(ring), Some(other)) if serde_json::from_value::<ContractRing>(other.clone()).ok() != Some(ring) => {
                    errors.push(ConfigError::new(
                        format!("{base}.ring"),
                        "the host field `ring` and `identity.ring` disagree; keep one",
                    ));
                    ring
                }
                (Some(ring), _) => ring,
                (None, _) => config.identity.ring,
            };
            config.identity.ring = ring;
            match (host.owner.as_deref(), given("identity", "owner").and_then(Value::as_str)) {
                (Some(owner), Some(other)) if owner != other => errors.push(ConfigError::new(
                    format!("{base}.owner"),
                    "the host field `owner` and `identity.owner` disagree; keep one",
                )),
                (Some(owner), _) => config.identity.owner = owner.to_owned(),
                (None, _) => {}
            }
            match (host.anchor.as_deref(), given("context", "anchor").and_then(Value::as_str)) {
                (Some(anchor), Some(other)) if anchor != other => errors.push(ConfigError::new(
                    format!("{base}.anchor"),
                    "the host field `anchor` and `context.anchor` disagree; keep one",
                )),
                (Some(anchor), _) => config.context.anchor = anchor.to_owned(),
                (None, _) => {}
            }
            let effort_explicit = given("inference", "effort").is_some();
            let rights = match &host.rights {
                None => Kernel::instance_rights(&config),
                Some(names) => {
                    let mut rights = Rights::default();
                    let mut seen = BTreeSet::new();
                    for (position, name) in names.iter().enumerate() {
                        match RIGHT_NAMES.iter().find(|(known, _)| known == name) {
                            Some((_, bit)) => {
                                if !seen.insert(name.as_str()) {
                                    errors.push(ConfigError::new(
                                        format!("{base}.rights[{position}]"),
                                        format!("duplicate right `{name}`"),
                                    ));
                                }
                                rights = rights | *bit;
                            }
                            None => {
                                let known: Vec<&str> = RIGHT_NAMES.iter().map(|(name, _)| *name).collect();
                                errors.push(ConfigError::new(
                                    format!("{base}.rights[{position}]"),
                                    format!("unknown right `{name}`; known rights are {}", known.join(", ")),
                                ));
                            }
                        }
                    }
                    if !rights.contains(Rights::FIRE) {
                        errors.push(ConfigError::new(format!("{base}.rights"), "a Trigger needs `fire`"));
                    }
                    if config.target.kind != TargetKind::Llm && !rights.contains(Rights::RUN) {
                        errors.push(ConfigError::new(
                            format!("{base}.rights"),
                            "a program or macro target needs `run`",
                        ));
                    }
                    rights
                }
            };
            drafts.push(Draft {
                index,
                host,
                config,
                effort_explicit,
                rights,
            });
        }

        // Assign slots: explicit ones first, the rest take the lowest free one.
        // A refused explicit slot still gets a free one, so the rest of the
        // entry is checked against a real id.
        let mut claimed: BTreeSet<usize> = reserved.clone();
        let mut by_slot: BTreeMap<usize, usize> = BTreeMap::new();
        for (position, draft) in drafts.iter().enumerate() {
            let Some(slot) = draft.host.slot else { continue };
            let base = format!("triggers[{}]", draft.index);
            if slot >= slots {
                errors.push(ConfigError::new(format!("{base}.slot"), format!("slot {slot} is outside the {slots} slots")));
            } else if reserved.contains(&slot) {
                errors.push(ConfigError::new(
                    format!("{base}.slot"),
                    format!("slot {slot} is taken by a tool Trigger"),
                ));
            } else if !claimed.insert(slot) {
                errors.push(ConfigError::new(format!("{base}.slot"), format!("slot {slot} is taken by another trigger")));
            } else {
                by_slot.insert(slot, position);
            }
        }
        for (position, draft) in drafts.iter().enumerate() {
            if by_slot.values().any(|owner| *owner == position) {
                continue;
            }
            match (0..slots).find(|slot| !claimed.contains(slot)) {
                Some(slot) => {
                    claimed.insert(slot);
                    by_slot.insert(slot, position);
                }
                None => errors.push(ConfigError::new(
                    format!("triggers[{}]", draft.index),
                    format!("no free slot: the kernel has {slots} slots"),
                )),
            }
        }
        let ids: BTreeSet<String> = by_slot.keys().map(|slot| instance_id(*slot)).collect();
        let rings: BTreeMap<String, ContractRing> = by_slot
            .iter()
            .map(|(slot, position)| (instance_id(*slot), drafts[*position].config.identity.ring))
            .collect();
        // Indices of the Triggers that bind to the managed program.
        let mut managed_bound = BTreeMap::<u64, usize>::new();
        // Managed Triggers that ask for an exclusive OS-terminated instance.
        let mut managed_exclusive = Vec::new();
        // Indices of the Triggers that own the single reserved voice lane and
        // the single temporary raise. The admission state has one owner for
        // each; a second declaration is refused instead of silently replacing
        // the first at registration time.
        let mut voice_bound: Option<usize> = None;
        let mut burst_bound: Option<usize> = None;

        // Semantic checks, now that every id is known.
        let mut planned = Vec::new();
        for (position, draft) in drafts.iter().enumerate() {
            let base = format!("triggers[{}]", draft.index);
            let Some((&slot, _)) = by_slot.iter().find(|(_, owner)| **owner == position) else {
                continue;
            };
            let id = instance_id(slot);
            let mut config = draft.config.clone();
            let target = config.target.kind;
            let mut managed = false;

            // Never match half a route or pick the first endpoint by name.
            // Missing components use the primary pair, just as assembly does.
            let model = model.map(|primary| {
                let provider = config.inference.provider.as_deref().unwrap_or(primary.provider());
                let name = config.inference.model.as_deref().unwrap_or(primary.model());
                routes.iter().map(|(route, _)| route)
                    .find(|route| route.provider() == provider && route.model() == name)
                    .unwrap_or(primary)
            });
            let limits = self.model_limits(model);
            match target {
                TargetKind::Llm => match model {
                    None => errors.push(ConfigError::new(
                        format!("{base}.target.kind"),
                        "the target is the model but `model` is null; configure a model or target a program",
                    )),
                    Some(model) => {
                        // Reject a known menu/route mismatch before the device,
                        // admission and timers start. Runtime checks still cover
                        // later edits and dynamically assembled menus.
                        if let ResolvedModel::Http { provider, .. } = model
                            && !provider.send_tools
                            && config.inference.protocol == contract::config::Protocol::Functions
                            && (config.input.tools.core || !config.input.tools.tail.is_empty())
                        {
                            errors.push(ConfigError::new(
                                format!("{base}.inference.protocol"),
                                "functions needs tool forwarding for this menu; use compact/symbols or enable model.send_tools on a compatible endpoint",
                            ));
                        }
                        if let Some(name) = &config.inference.model
                            && name != model.model()
                        {
                            errors.push(ConfigError::new(
                                format!("{base}.inference.model"),
                                format!("`{name}` is not the configured model `{}`", model.model()),
                            ));
                        }
                        if let Some(name) = &config.inference.provider
                            && name != model.provider()
                        {
                            errors.push(ConfigError::new(
                                format!("{base}.inference.provider"),
                                format!("`{name}` is not the configured provider `{}`", model.provider()),
                            ));
                        }
                        if !draft.effort_explicit
                            && let Some(effort) = model.default_effort()
                        {
                            config.inference.effort = effort;
                        }
                        let allowed = model.allowed_efforts();
                        if !allowed.is_empty() && !allowed.iter().any(|effort| *effort == config.inference.effort.as_str()) {
                            errors.push(ConfigError::new(
                                format!("{base}.inference.effort"),
                                format!(
                                    "effort `{}` is not allowed for model `{}` (allowed: {}); set `inference.effort` or `model.effort`",
                                    config.inference.effort,
                                    model.model(),
                                    allowed.join(", ")
                                ),
                            ));
                        }
                        // Check the amount the Trigger actually reserves, including a
                        // route default when the Trigger does not set its own cap.
                        if let Some(max_output) = config.inference.max_output.or_else(|| model.default_max_output()) {
                            if max_output > limits.max_output.min(u64::from(u32::MAX)) as u32 {
                                errors.push(ConfigError::new(
                                    format!("{base}.inference.max_output"),
                                    format!("{max_output} exceeds the model limit {}", limits.max_output),
                                ));
                            }
                            config.inference.max_output = Some(max_output);
                        }
                        if config.inference.target_ttfa_ms.is_none()
                            && let ResolvedModel::Http { target_ttfa_ms, .. } = model
                        {
                            config.inference.target_ttfa_ms = *target_ttfa_ms;
                        }
                    }
                },
                TargetKind::Program => {
                    let Some(program) = config.target.program.clone() else {
                        continue;
                    };
                    if program.id == KERNEL_ID
                        && let Some(builtin) = Builtin::ALL.iter().find(|builtin| builtin.name() == program.function)
                        && !draft.rights.contains(builtin.rights())
                    {
                        errors.push(ConfigError::new(
                            format!("{base}.rights"),
                            format!("the Kernel Program entry `{}` needs the right it names", builtin.name()),
                        ));
                    }
                    if let Err(why) = check_program_entry(program.id, &program.function, programs, self.programs.managed.as_ref()) {
                        let leaf = if why.starts_with("program ") {
                            "target.program.id"
                        } else {
                            "target.program.function"
                        };
                        errors.push(ConfigError::new(format!("{base}.{leaf}"), why));
                    } else if programs.managed.contains_key(&program.id) {
                        managed = true;
                        if let Some(entry) = self.programs.managed.as_ref()
                            .and_then(|m| m.submissions[programs.managed[&program.id]].entries.as_ref())
                            .and_then(|entries| entries.iter().find(|e| e.name == program.function))
                            .and_then(|e| e.resolve().ok())
                        {
                            if !entry.rights.contains(draft.rights) {
                                errors.push(ConfigError::new(format!("{base}.rights"), "Trigger exceeds entry rights"));
                            }
                            if entry.access == crate::entries::Access::Exclusive
                                && config.target.policy == contract::config::Policy::Parallel
                            {
                                errors.push(ConfigError::new(format!("{base}.target.policy"), "parallel conflicts with exclusive entry"));
                            }
                        }
                        *managed_bound.entry(program.id).or_default() += 1;
                        if config.target.exclusive_instance {
                            managed_exclusive.push((program.id, draft.index));
                        }
                    }
                }
                TargetKind::Macro => {}
            }

            // Host policy, not a permission: the complete management grammar
            // is only meaningful for a Ring 1 model Trigger that actually
            // receives the Functions `tg` tool. Refuse an opt-in that could
            // silently do nothing instead of accepting it.
            if draft.host.management {
                let why = if config.identity.ring != ContractRing::Supervisor {
                    Some("the complete management grammar is only available to a Ring 1 (`supervisor`) Trigger; Ring 0 already has it and Ring 2 only renews")
                } else if config.target.kind != TargetKind::Llm {
                    Some("the management grammar needs a model round: `target.kind` must be `llm`")
                } else if config.inference.protocol != contract::config::Protocol::Functions {
                    Some("the management grammar needs `inference.protocol: \"functions\"` so the `tg` tool is offered")
                } else if !config.input.tools.core {
                    Some("the management grammar needs `input.tools.core: true` so the `tg` tool is offered")
                } else {
                    None
                };
                if let Some(why) = why {
                    errors.push(ConfigError::new(format!("{base}.management"), why));
                }
            }

            // Optional pure-macro execution tier. It is fail-closed: every
            // surface that could reach a direct action or a tool-selection
            // round has to be absent before a Ring 2 Trigger may opt in.
            if matches!(draft.host.execution, ExecutionMode::MacroOnly | ExecutionMode::MacroSelector) {
                let selector = draft.host.execution == ExecutionMode::MacroSelector;
                let expected_protocol = if selector {
                    contract::config::Protocol::Functions
                } else {
                    contract::config::Protocol::Symbols
                };
                let why = if config.identity.ring != ContractRing::Reactor {
                    Some("the pure-macro execution tier is only available to a Ring 2 (`reactor`) Trigger")
                } else if config.target.kind != TargetKind::Llm {
                    Some("the pure-macro execution tier needs a model round: `target.kind` must be `llm`")
                } else if config.inference.protocol != expected_protocol {
                    Some(if selector {
                        "the macro_selector tier needs `inference.protocol: \"functions\"`: its only tool is `run`"
                    } else {
                        "the pure-macro execution tier needs `inference.protocol: \"symbols\"`: a Symbols round has no function tools and no tg"
                    })
                } else if config.input.tools.core {
                    Some("the pure-macro execution tier requires `input.tools.core: false`")
                } else if !config.input.tools.tail.is_empty() {
                    Some("the pure-macro execution tier requires an empty `input.tools.tail`")
                } else if config.input.blocks.iter().any(|block| block.enabled && block.kind == contract::config::BlockKind::Tools) {
                    Some("the pure-macro execution tier forbids enabled `tools` input blocks: static symbols are not macro actions")
                } else if config.output.free_text {
                    Some("the pure-macro execution tier requires `output.free_text: false`")
                } else if config.output.macros.is_empty() {
                    Some("the pure-macro execution tier requires a non-empty `output.macros` allowlist of the macros it may run")
                } else {
                    None
                };
                if let Some(why) = why {
                    errors.push(ConfigError::new(format!("{base}.execution"), why));
                }
            }

            if let Err(violations) = contract::validate_at(&config, now_us) {
                for violation in violations {
                    errors.push(ConfigError::new(
                        format!("{base}.{}", violation.path),
                        format!("{} ({})", violation.message, violation.rule),
                    ));
                }
            }

            // Budget fields are host-side admission effects. Check them against
            // the admission this host actually configures before any timer or
            // round exists.
            if target == TargetKind::Llm {
                let budget = &config.limits.budget;
                let wants_voice = budget.rpm_class == contract::config::RpmClass::Voice;
                if wants_voice || budget.burst.is_some() {
                    match &self.concurrency.admission {
                        None => errors.push(ConfigError::new(
                            format!("{base}.limits.budget"),
                            "the budget fields need kernel.admission: this host has no model quota to reserve or raise",
                        )),
                        Some(admission) => {
                            if wants_voice
                                && (admission.voice_slots == 0 || admission.voice_rpm == 0)
                            {
                                errors.push(ConfigError::new(
                                    format!("{base}.limits.budget.rpm_class"),
                                    "rpm_class=voice needs kernel.admission.voice_slots and voice_rpm above zero",
                                ));
                            }
                            if let Some(extra) = budget.burst
                                && u64::from(extra)
                                    > admission.hard_rpm.saturating_sub(admission.base_rpm) as u64
                            {
                                errors.push(ConfigError::new(
                                    format!("{base}.limits.budget.burst"),
                                    "burst exceeds kernel.admission.hard_rpm - base_rpm",
                                ));
                            }
                        }
                    }
                }
                // The reserved voice lane and the temporary raise each have
                // one live owner in the kernel admission. Refuse a second
                // Trigger declaring the same owner field before any slot is
                // bound; otherwise the later registration would silently
                // replace the first.
                if wants_voice {
                    if let Some(first) = voice_bound {
                        errors.push(ConfigError::new(
                            format!("{base}.limits.budget.rpm_class"),
                            format!(
                                "only one Trigger may own the reserved voice lane; `triggers[{first}]` already declares rpm_class=voice"
                            ),
                        ));
                    } else {
                        voice_bound = Some(draft.index);
                    }
                }
                if budget.burst.is_some() {
                    if let Some(first) = burst_bound {
                        errors.push(ConfigError::new(
                            format!("{base}.limits.budget.burst"),
                            format!(
                                "only one Trigger may hold the temporary raise; `triggers[{first}]` already declares limits.budget.burst"
                            ),
                        ));
                    } else {
                        burst_bound = Some(draft.index);
                    }
                }
            }

            // A block that reads from a program names one this host runs.
            for (position, block) in config.input.blocks.iter().enumerate() {
                let Some(source) = block.source.as_deref() else {
                    continue;
                };
                let path = format!("{base}.input.blocks[{position}].source");
                if let Some(rest) = source.strip_prefix("program:") {
                    let parsed = rest
                        .split_once('.')
                        .and_then(|(id, function)| Some((id.parse::<u64>().ok()?, function)));
                    match parsed {
                        Some((id, function)) => {
                            if let Err(why) = check_program_entry(id, function, programs, self.programs.managed.as_ref()) {
                                errors.push(ConfigError::new(path, why));
                            }
                        }
                        None => errors.push(ConfigError::new(path, "expected `program:<id>.<name>`")),
                    }
                } else if source.starts_with("sql:") {
                    #[cfg(feature = "sqlite")]
                    {
                        if let Some(name) = source.strip_prefix("sql:") {
                            if name.is_empty()
                                || name.len() > 124
                                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                            {
                                errors.push(ConfigError::new(
                                    path,
                                    "expected `sql:<name>` with an ASCII identifier of at most 124 bytes",
                                ));
                            } else if let Some(draft) = self.sql_programs.programs.get(name) {
                                match crate::sql_source::Program::new(&draft.query)
                                    .and_then(|p| {
                                        p.with_bindings(
                                            &draft.bindings.iter().map(String::as_str).collect::<Vec<_>>(),
                                        )
                                    })
                                    .and_then(|p| match &draft.nodes {
                                        Some(nodes) => p.over_nodes(nodes),
                                        None => Ok(p),
                                    }) {
                                    Ok(_) => {}
                                    Err(why) => errors.push(ConfigError::new(
                                        path,
                                        format!("sql program `{name}` is invalid: {why}"),
                                    )),
                                }
                            } else {
                                errors.push(ConfigError::new(
                                    path,
                                    format!("sql program `{name}` is not defined under sql_programs"),
                                ));
                            }
                        }
                    }
                    #[cfg(not(feature = "sqlite"))]
                    {
                        errors.push(ConfigError::new(
                            path,
                            "this build has no SQL archive support, so a `sql:` block has nothing to read",
                        ));
                    }
                }
            }

            if anchor_shaped(&config.context.anchor) && config.context.anchor != "base" && config.context.anchor != "self" {
                let anchor = &config.context.anchor;
                if let Some(rest) = anchor.strip_prefix('T') {
                    let (n, g) = rest.split_once('.').unwrap_or((rest, "1"));
                    let known = n.parse::<usize>().ok().is_some_and(|n| ids.contains(&instance_id(n - 1)));
                    if g != "1" || !known {
                        errors.push(ConfigError::new(
                            format!("{base}.anchor"),
                            format!("anchor `{anchor}` names no Trigger this configuration registers"),
                        ));
                    }
                } else {
                    errors.push(ConfigError::new(
                        format!("{base}.anchor"),
                        format!("anchor `{anchor}` cannot be resolved: this host keeps no checkpoint or node directory"),
                    ));
                }
            }

            let mut grants = Vec::new();
            for (position, grant) in draft.host.root_grants.iter().enumerate() {
                let path = format!("{base}.root_grants[{position}]");
                let holder = resolve_name(&grant.holder, "holder", &id, &ids, &path, errors);
                let target_name = resolve_name(&grant.target, "target", &id, &ids, &path, errors);
                let name = grant.right.trim();
                match grant_rights(name) {
                    Some(rights) => {
                        if let (Some(holder), Some(target_name)) = (holder, target_name) {
                            // The host is trusted, but a holder may only be
                            // given what its own Ring could manage.
                            if let (Some(holder_ring), Some(target_ring)) = (rings.get(&holder), rings.get(&target_name))
                                && !contract::perm::may_manage(*holder_ring, *target_ring)
                            {
                                errors.push(ConfigError::new(
                                    format!("{path}.holder"),
                                    format!(
                                        "Ring {holder_ring} may not manage Ring {target_ring}: the holder's Ring must be at least as high as the target's"
                                    ),
                                ));
                                continue;
                            }
                            grants.push(PlannedGrant {
                                holder,
                                target: target_name,
                                op: format!("{}{}", grant.level.mark(), name),
                                level: grant.level,
                                rights,
                            });
                        }
                    }
                    None => errors.push(ConfigError::new(
                        format!("{path}.right"),
                        format!("unknown permission `{name}`; use a contract verb such as `read`, `fire` or `new`, optionally with a field prefix"),
                    )),
                }
            }

            planned.push(PlannedTrigger {
                index: draft.index,
                slot,
                id,
                ring: kernel_ring(config.identity.ring),
                rights: draft.rights,
                config: Arc::new(config),
                grants,
                managed,
                management: draft.host.management,
                execution: draft.host.execution,
                clearance: draft.host.clearance,
                content_classes: draft.host.content_classes.iter().fold(ContentClass::NONE, |mask, name| {
                    ContentClass::parse_name(name).map_or(mask, |class| mask | class)
                }),
            });
        }
        // Several Triggers may share one managed program (their lane policies
        // and the kernel's per-Trigger queues keep them apart). An exclusive
        // instance is a private OS job for one revocation boundary, though: a
        // worker shared with another Trigger cannot be terminated on behalf of
        // one caller. Refuse the combination before anything is deployed.
        for (program, index) in managed_exclusive {
            if managed_bound[&program] > 1 {
                errors.push(ConfigError::new(
                    format!("triggers[{index}].target.exclusive_instance"),
                    "an exclusive instance needs the managed program to itself: only one Trigger may bind it",
                ));
            }
        }
        planned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "sqlite"))]
    #[test]
    fn standalone_rejects_archive_requests_before_opening_storage() {
        use crate::host::{Host, HostDeps, testing::{RecordingDevice, scene}};
        for (input, path) in [
            (r#"{"archive":{"path":"unavailable.sqlite"}}"#, "archive"),
            (r#"{"archive":{"mode":"ephemeral"}}"#, "archive"),
            (r#"{"checkpoint":{"mode":"durable"}}"#, "checkpoint.mode"),
            (r#"{"sql_programs":{"programs":{"daily":{"query":"SELECT 1"}}}}"#, "sql_programs"),
        ] {
            let config = parse(input);
            let errors = config.resolve(0).unwrap_err();
            assert!(errors.iter().any(|e| e.path == path && e.message.contains("no SQL archive")));
            let deps = HostDeps::new(std::sync::Arc::new(RecordingDevice::new(scene("about:blank", 1, 1))));
            assert!(matches!(Host::try_new(config, deps), Err(e) if e.contains("no SQL archive")));
        }
    }

    fn parse(text: &str) -> HostConfig {
        let mut config = HostConfig::from_json_str(text).expect("the document parses");
        // Every test that resolves a configuration gives the device a page.
        if config.device.url.is_empty() {
            config.device.url = "page.html".to_owned();
        }
        config
    }

    fn capture_trigger() -> &'static str {
        r#"{
            "source": {"kind": "once", "at_ms": 0},
            "limits": {"max_fires": 1},
            "target": {"kind": "program", "program": {"id": 18446744073709551615, "function": "capture"}},
            "rights": ["fire", "renew", "commit", "run", "view"]
        }"#
    }

    #[test]
    fn a_partial_document_keeps_the_defaults_of_every_other_section() {
        let config = parse(r#"{"kernel":{"slots":4}}"#);
        assert_eq!(config.concurrency.slots, 4);
        assert_eq!(config.concurrency.receipt_limit, 1024);
        assert_eq!(config.device.capture_format, "jpeg");
        assert!(config.device.headless);
        assert!(config.device.viewport.is_none());
        assert!(config.device.device_scale_factor.is_none());
        assert!(config.model.is_none());
        assert_eq!(config.security.policy, security::Policy::default());
        assert_eq!(config.panel.port, DEFAULT_PANEL_PORT);
    }

    #[test]
    fn browser_profile_channel_and_source_policy_must_be_named_if_set() {
        let defaults = parse("{}").device;
        let nulls = parse(r#"{"device":{"user_data_dir":null,"channel":null,"allow_roots":[],"allow_origins":[]}}"#);
        assert!(nulls.resolve(0).is_ok());
        assert_eq!(nulls.device, defaults);
        assert!(defaults.user_data_dir.is_none() && defaults.channel.is_none());

        let named = parse(r#"{"device":{"user_data_dir":"profiles/site A","channel":"custom-channel","allow_roots":["browser"],"allow_origins":["http://127.0.0.1:8080"]}}"#);
        assert!(named.resolve(0).is_ok());
        assert_eq!(named.device.user_data_dir.as_deref(), Some("profiles/site A"));
        assert_eq!(named.device.channel.as_deref(), Some("custom-channel"));
        assert_eq!(named.device.allow_roots, ["browser"]);
        assert_eq!(named.device.allow_origins, ["http://127.0.0.1:8080"]);

        for field in ["user_data_dir", "channel"] {
            for invalid in ["", " \t", "a\0b"] {
                let mut config = serde_json::json!({"device":{"url":"about:blank"}});
                config["device"][field] = invalid.into();
                let errors = HostConfig::check(&config.to_string(), 0).err()
                    .unwrap_or_else(|| panic!("accepted device.{field}={invalid:?}"));
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert_eq!(errors[0].path, format!("device.{field}"));
            }
        }
        for field in ["allow_roots", "allow_origins"] {
            for invalid in ["", " \t", "a\0b"] {
                let mut config = serde_json::json!({"device":{"url":"about:blank"}});
                config["device"][field] = serde_json::json!([invalid]);
                let errors = HostConfig::check(&config.to_string(), 0).err()
                    .unwrap_or_else(|| panic!("accepted device.{field}={invalid:?}"));
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert_eq!(errors[0].path, format!("device.{field}"));
            }
        }
    }

    #[test]
    fn browser_capture_quality_matches_the_adapter_range() {
        let mut config = parse("{}");
        for format in ["jpeg", "png"] {
            config.device.capture_format = format.into();
            for quality in [0, 100] {
                config.device.capture_quality = quality;
                assert!(config.resolve(0).is_ok(), "{format} quality {quality}");
            }
            for quality in [101, 255] {
                config.device.capture_quality = quality;
                let errors = config.resolve(0).unwrap_err();
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert_eq!(errors[0].path, "device.capture_quality");
            }
        }
        let (stdio, _) = HostConfig::check(
            r#"{"device":{"kind":"stdio","command":["custom"],"capture_quality":255}}"#, 0,
        ).unwrap();
        assert_eq!(stdio.device.capture_quality, 255);
    }

    #[test]
    fn device_viewport_and_scale_are_checked() {
        let config = parse(r#"{"device":{"viewport":"1024x768","device_scale_factor":1.5}}"#);
        assert_eq!(config.device.viewport.as_deref(), Some("1024x768"));
        assert_eq!(config.device.device_scale_factor, Some(1.5));
        assert!(config.resolve(0).is_ok());
        let native = parse(r#"{"device":{"viewport":"native","device_scale_factor":2}}"#);
        assert_eq!(native.device.viewport.as_deref(), Some("native"));
        assert_eq!(native.device.device_scale_factor, Some(2.0));
        assert!(native.resolve(0).is_ok());
        for (text, path) in [
            (r#"{"device":{"viewport":"1280"}}"#, "device.viewport"),
            (r#"{"device":{"viewport":"0x720"}}"#, "device.viewport"),
            (r#"{"device":{"viewport":"1280x0"}}"#, "device.viewport"),
            (r#"{"device":{"viewport":"1280X720"}}"#, "device.viewport"),
            (r#"{"device":{"viewport":"Native"}}"#, "device.viewport"),
            (r#"{"device":{"device_scale_factor":0}}"#, "device.device_scale_factor"),
            (r#"{"device":{"device_scale_factor":-1.5}}"#, "device.device_scale_factor"),
        ] {
            let errors = parse(text).resolve(0).unwrap_err();
            assert!(
                errors.iter().any(|error| error.path == path),
                "{text} should fail at {path}: {errors:?}"
            );
        }
    }

    #[test]
    fn t04_section_names_still_parse() {
        let config = parse(r#"{"concurrency":{"slots":4},"observability":{"bus_capacity":8}}"#);
        assert_eq!(config.concurrency.slots, 4);
        assert_eq!(config.observability.bus_capacity, 8);
    }

    #[test]
    fn drag_symbol_checks_source_identity_before_admission() {
        let check = |action: &str| {
            let raw = format!(
                r#"{{"device":{{"url":"page.html"}},"symbols":[
                    {{"name":"move_item","label":"drag item","code":"d","action":{action}}}
                ]}}"#
            );
            HostConfig::check(&raw, 0)
        };
        check(r#"{"drag_object":{"object":7,"to_x":3,"to_y":4}}"#).unwrap();
        for (action, path) in [
            (r#"{"drag_object":{"object":7,"object":8,"to_x":3,"to_y":4}}"#, "<document>"),
            (r#"{"drag_object":{"object":0,"to_x":3,"to_y":4}}"#, "symbols[0].action"),
            (r#"{"drag":{"from_x":1,"from_y":2,"to_x":1000,"to_x":3,"to_y":4}}"#, "<document>"),
        ] {
            let errors = check(action).err().expect("refuse the symbol");
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].path, path, "{action}");
        }
    }

    #[test]
    fn duplicate_config_fields_are_rejected_before_shape_checking() {
        for raw in [
            r#"{"kernel":{"slots":4},"kernel":{"slots":8}}"#,
            r#"{"kernel":{"slots":4,"sl\u006fts":8}}"#,
            r#"{"symbols":[{"name":"point","label":"here","code":"x","action":{"click":{"x":1,"x":2,"y":3}}}]}"#,
        ] {
            assert!(HostConfig::from_json_str(raw).is_err(), "{raw}");
            let errors = HostConfig::check(raw, 0).err().expect("reject duplicate keys");
            assert_eq!(errors[0].path, "<document>", "{raw}");
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        assert!(serde_json::from_str::<HostConfig>(r#"{"clock":{"tick":1}}"#).is_err());
        let errors = HostConfig::from_json_str(r#"{"clock":{"tick":1},"kernal":{},"device":{"urll":"x"}}"#).unwrap_err();
        let paths: Vec<&str> = errors.iter().map(|error| error.path.as_str()).collect();
        assert_eq!(paths, ["clock.tick", "device.urll", "kernal"]);
    }

    #[test]
    fn wrong_types_are_reported_with_their_path() {
        let errors = HostConfig::from_json_str(r#"{"kernel":{"slots":"many"},"panel":{"port":-1},"tools":{"enabled":1}}"#).unwrap_err();
        let paths: Vec<&str> = errors.iter().map(|error| error.path.as_str()).collect();
        assert_eq!(paths, ["kernel.slots", "panel.port", "tools.enabled"]);
    }

    #[test]
    fn stdio_device_uses_an_argument_list_and_preserves_browser_defaults() {
        let config = HostConfig::from_value(serde_json::json!({"device":{
            "kind":"stdio", "command":["device", "", "one argument", "--flag"]
        }})).unwrap();
        assert_eq!(config.device.kind, DeviceKind::Stdio);
        assert_eq!(config.device.command, ["device", "", "one argument", "--flag"]);
        let mut errors = Vec::new();
        config.check_device(&mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        let value = serde_json::to_value(&config).unwrap();
        assert_eq!(HostConfig::from_value(value).unwrap(), config);
        let old = serde_json::to_value(DeviceConfig::default()).unwrap();
        assert_eq!(old["kind"], "browser");
        assert!(old.get("command").is_none());
    }

    #[test]
    fn stdio_device_rejects_mixed_launchers_and_malformed_arguments() {
        use serde_json::json;
        for (device, field) in [
            (json!({"kind":"stdio"}), "device.command"),
            (json!({"kind":"stdio","command":"device --flag"}), "device.command"),
            (json!({"kind":"stdio","command":[7]}), "device.command"),
            (json!({"kind":"stdio","command":[" "]}), "device.command"),
            (json!({"kind":"stdio","command":["device","a\0b"]}), "device.command"),
            (json!({"kind":"stdio","command":["device"],"url":"page"}), "device.url"),
            (json!({"kind":"stdio","command":["device"],"channel":"chrome"}), "device.channel"),
            (json!({"kind":"stdio","command":["device"],"viewport":"1024x768"}), "device.viewport"),
            (json!({"kind":"stdio","command":["device"],"device_scale_factor":1.5}), "device.device_scale_factor"),
            (json!({"kind":"stdio","command":["device"],"headless":false}), "device.headless"),
            (json!({"kind":"stdio","command":["device"],"node":"other"}), "device.node"),
            (json!({"kind":"stdio","command":["device"],"adapter":"other"}), "device.adapter"),
            (json!({"kind":"stdio","command":["device"],"user_data_dir":"dir"}), "device.user_data_dir"),
            (json!({"kind":"stdio","command":["device"],"allow_roots":["browser"]}), "device.allow_roots"),
            (json!({"kind":"stdio","command":["device"],"allow_origins":["http://127.0.0.1"]}), "device.allow_origins"),
            (json!({"url":"page","command":["device"]}), "device.command"),
        ] {
            let errors = HostConfig::check(&json!({"device":device}).to_string(), 0).unwrap_err();
            assert!(errors.iter().any(|error| error.path == field), "{field}: {errors:?}");
        }
    }

    #[test]
    fn the_document_round_trips() {
        let config = HostConfig::default();
        let text = serde_json::to_string(&config).unwrap();
        assert_eq!(HostConfig::from_json_str(&text).unwrap(), config);
    }

    #[test]
    fn amr_eco_host_applies_the_selected_model_limit_to_the_effective_output() {
        use serde_json::{Value, json};
        let mut value = json!({
            "device":{"url":"about:blank"},
            "model": {
                "kind":"http", "provider":"opendesign-amr", "model":"deepseek-v4.1-flash-eco-1214",
                "key_env":"HRT_EXAMPLE_KEY", "effort":"max", "max_output":384000
            },
            "triggers":[{
                "source":{"kind":"once","at_ms":0}, "limits":{"max_fires":1},
                "target":{"kind":"llm"}, "inference":{"protocol":"functions"},
                "input":{"blocks":[{"kind":"text","text":"review"}],"tools":{"core":false}}
            }]
        });
        let resolve = |input: &Value| HostConfig::from_value(input.clone()).unwrap().resolve(0);
        let resolved = resolve(&value).unwrap();
        let inference = &resolved.triggers[0].config.inference;
        assert_eq!(inference.max_output, Some(384_000));
        assert_eq!(inference.effort.as_str(), "max");
        value["model"]["max_output"] = json!(384_001);
        assert!(resolve(&value).is_err());
        value["triggers"][0]["inference"]["max_output"] = json!(384_000);
        assert!(resolve(&value).is_ok(), "the trigger overrides its route default");
        value["triggers"][0]["inference"]["max_output"] = json!(384_001);
        assert!(resolve(&value).is_err());
        value["triggers"][0]["inference"]["max_output"] = json!(4096);
        value["budget"] = json!({"model":{"max_output":2048}});
        assert!(resolve(&value).is_err(), "explicit host limits still win");
    }

    #[test]
    fn tool_forwarding_is_per_endpoint_and_preserves_model_rules() {
        let mut value = serde_json::json!({"model":{
            "kind":"http","provider":"opendesign-amr","model":"minimax-m4",
            "key_env":"HRT_KEY","effort":"high"
        }});
        for (choice, send) in [(None, false), (Some(true), true), (Some(false), false)] {
            if let Some(enabled) = choice {
                value["model"]["send_tools"] = enabled.into();
            }
            let resolved = parse(&value.to_string()).resolve(0).unwrap();
            let Some(ResolvedModel::Http { provider, .. }) = resolved.model else { panic!() };
            assert_eq!(provider.send_tools, send);
            let mut expected = ProviderConfig::opendesign_amr();
            expected.send_tools = send;
            assert_eq!(provider, expected);
        }
        value["triggers"] = serde_json::json!([{
            "source":{"kind":"once", "at_ms":0}, "limits":{"max_fires":1},
            "target":{"kind":"llm"}
        }]);
        let errors = parse(&value.to_string()).resolve(0).unwrap_err();
        assert!(errors.iter().any(|e| e.path == "triggers[0].inference.protocol"
            && e.message.contains("model.send_tools")));
        value["triggers"][0]["inference"] = serde_json::json!({"protocol":"compact"});
        assert!(parse(&value.to_string()).resolve(0).is_ok());
        value["model"]["send_tools"] = "yes".into();
        assert!(HostConfig::from_json_str(&value.to_string()).is_err());
    }

    #[test]
    fn the_model_section_is_null_http_or_script() {
        assert!(parse(r#"{"model":null}"#).model.is_none());
        let http = parse(
            r#"{"model":{"kind":"http","provider":"opendesign-amr","model":"minimax-m4","key_env":"HRT_KEY","effort":"high"}}"#,
        );
        assert!(matches!(http.model, Some(ModelConfig::Http(_))));
        let script = parse(r#"{"model":{"kind":"script","path":"scripts/model.json"}}"#);
        assert!(matches!(script.model, Some(ModelConfig::Script(_))));
        assert!(HostConfig::from_json_str(r#"{"model":{"kind":"grpc"}}"#).is_err());
        assert!(HostConfig::from_json_str(r#"{"model":{"kind":"script","path":"x","extra":1}}"#).is_err());
    }

    #[test]
    fn a_pure_program_configuration_resolves() {
        let config = parse(&format!(r#"{{"device":{{"url":"page.html"}},"triggers":[{}]}}"#, capture_trigger()));
        let resolved = config.resolve(0).expect("the configuration is valid");
        assert!(resolved.model.is_none());
        assert_eq!(resolved.triggers.len(), 1);
        let trigger = &resolved.triggers[0];
        assert_eq!(trigger.id, "T1");
        assert_eq!(trigger.slot, 0);
        assert_eq!(trigger.ring, Ring::Reactor);
        assert!(trigger.rights.contains(Rights::VIEW));
        assert!(!trigger.managed);
    }

    #[test]
    fn every_problem_of_a_document_is_reported() {
        let text = format!(
            r#"{{
                "model": {{"kind":"http","provider":"nowhere","model":"m"}},
                "triggers": [
                    {{"source":{{"kind":"periodic","period_ms":100}},"limits":{{"max_fires":2}},
                      "target":{{"kind":"program","program":{{"id":7,"function":"click"}}}},
                      "context":{{"anchor":"T9"}}, "rights":["fire","run","nope"],
                      "root_grants":[{{"holder":"T4","target":"self","right":"read"}}]}},
                    {{"target":{{"kind":"llm"}},"limits":{{"max_fires":1}},"source":{{"kind":"once","at_ms":0}}}},
                    {{"source":{{"kind":"once","at_ms":0}},"limits":{{"max_fires":1}},
                      "target":{{"kind":"program","program":{{"id":18446744073709551615,"function":"fly"}}}}}}
                ]
            }}"#
        );
        let errors = parse(&text).resolve(0).unwrap_err();
        let paths: Vec<&str> = errors.iter().map(|error| error.path.as_str()).collect();
        for expected in [
            "model.provider",
            "model.key_env",
            "triggers[0].target.program.id",
            "triggers[0].anchor",
            "triggers[0].rights[2]",
            "triggers[0].root_grants[0].holder",
            "triggers[1].target.kind",
            "triggers[2].target.program.function",
        ] {
            assert!(paths.contains(&expected), "missing {expected} in {paths:?}");
        }
    }

    #[test]
    fn one_pass_reports_shape_and_semantic_problems_together() {
        let text = r#"{
            "kernal": {"slots": 4},
            "device": {"url": "page.html"},
            "panel": {"port": "many"},
            "model": {"kind": "http", "provider": "deepseek-official", "model": "deepseek-chat"},
            "triggers": [{"source": {"kind": "once", "at_ms": 0}, "limits": {"max_fires": 1},
                          "target": {"kind": "program", "program": {"id": 7, "function": "click"}}}]
        }"#;
        let errors = HostConfig::check(text, 0).unwrap_err();
        let paths: Vec<&str> = errors.iter().map(|error| error.path.as_str()).collect();
        assert_eq!(
            paths,
            ["kernal", "model.key_env", "panel.port", "triggers[0].target.program.id"]
        );
        assert!(HostConfig::check(r#"{"device": {"url": "page.html"}}"#, 0).is_ok());
    }

    #[test]
    fn a_root_grant_may_not_go_against_the_ring_direction() {
        let cap = capture_trigger().trim_start_matches('{').trim_end_matches('}');
        let text = format!(
            r#"{{"triggers":[
                {{"ring":"supervisor",{cap}}},
                {{"ring":"reactor","root_grants":[{{"holder":"self","target":"T1","right":"read"}}],{cap}}},
                {{"ring":"supervisor","root_grants":[{{"holder":"self","target":"T2","right":"read"}}],{cap}}}
            ]}}"#
        );
        let errors = parse(&text).resolve(0).unwrap_err();
        let paths: Vec<&str> = errors.iter().map(|error| error.path.as_str()).collect();
        assert_eq!(paths, ["triggers[1].root_grants[0].holder"]);
        assert!(errors[0].message.contains("Ring reactor may not manage Ring supervisor"));
    }

    #[test]
    fn input_blocks_must_name_programs_this_host_runs() {
        let cap = capture_trigger().trim_start_matches('{').trim_end_matches('}');
        let text = |source: &str| {
            format!(
                r#"{{"programs":{{"trusted":["any_click"]}},"triggers":[
                    {{"input":{{"blocks":[{{"kind":"audio","source":"{source}"}}]}},{cap}}}]}}"#
            )
        };
        assert!(parse(&text("program:18446744073709551615.capture")).resolve(0).is_ok());
        assert!(parse(&text("program:4611686018427387904.click")).resolve(0).is_ok());
        for (source, expected) in [
            ("program:999.foo", "program 999 is not installed"),
            ("program:18446744073709551615.fly", "exports no entry `fly`"),
            ("program:4611686018427387904.look", "exports only `click`"),
            #[cfg(feature = "sqlite")]
            ("sql:daily", "not defined under sql_programs"),
            #[cfg(not(feature = "sqlite"))]
            ("sql:daily", "no SQL archive support"),
        ] {
            let errors = parse(&text(source)).resolve(0).unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|error| error.path == "triggers[0].input.blocks[0].source" && error.message.contains(expected)),
                "{source}: {errors:?}"
            );
        }
    }

    #[test]
    #[cfg(feature = "sqlite")]
    fn sql_program_bindings_require_valid_definitions() {
        // A Program defined under `sql_programs` makes the block valid.
        let model = r#""model":{"kind":"http","provider":"opendesign-amr","model":"minimax-m4","key_env":"HRT_KEY","effort":"high","send_tools":true}"#;
        let defined = format!(
            r#"{{{model},"sql_programs":{{"programs":{{"daily":{{"query":"SELECT 1","bindings":["x"],"nodes":[1]}}}}}},"triggers":[{{"source":{{"kind":"once","at_ms":0}},"limits":{{"max_fires":1}},"target":{{"kind":"llm"}},"input":{{"blocks":[{{"kind":"sql","source":"sql:daily"}}]}}}}]}}"#
        );
        assert!(parse(&defined).resolve(0).is_ok(), "{:?}", parse(&defined).resolve(0).unwrap_err());
        // Invalid names, unknown names and invalid Programs are refused.
        let check = |programs: &str, source: &str, expected: &str| {
            let text = format!(
                r#"{{"sql_programs":{programs},"triggers":[{{"source":{{"kind":"once","at_ms":0}},"limits":{{"max_fires":1}},"target":{{"kind":"program","program":{{"id":18446744073709551615,"function":"capture"}}}},"rights":["fire","renew","commit","run","view"],"input":{{"blocks":[{{"kind":"sql","source":"{source}"}}]}}}}]}}"#
            );
            let errors = parse(&text).resolve(0).unwrap_err();
            assert!(
                errors.iter().any(|error| error.path == "triggers[0].input.blocks[0].source" && error.message.contains(expected)),
                "{source}: {errors:?}"
            );
        };
        check(r#"{}"#, "sql:", "expected `sql:<name>`");
        check(r#"{}"#, "sql:a-b", "expected `sql:<name>`");
        check(r#"{"programs":{"bad":{"query":""}}}"#, "sql:bad", "sql program `bad` is invalid");
        check(
            r#"{"programs":{"bad":{"query":"SELECT 1","nodes":[]}}}"#,
            "sql:bad",
            "sql program `bad` is invalid",
        );
    }

    #[test]
    fn managed_named_entries_are_closed_and_do_not_elevate_triggers() {
        use serde_json::json;
        let valid = json!({
            "programs":{"managed":{"id_base":100,"submissions":[{
                "source":"a.rs","language":"rust","trust":"trusted","entries":[
                    {"name":"predict","exclusive":false,"concurrency":2,"rights":["fire","run","renew"]},
                    {"name":"reset","exclusive":true,"rights":["fire","run"]}
                ]
            }]}},
            "triggers":[{"source":{"kind":"once","at_ms":0},"limits":{"max_fires":1},
                "target":{"kind":"program","policy":"parallel","program":{"id":100,"function":"predict"}},
                "rights":["fire","run"]}]
        });
        let plan = parse(&valid.to_string()).resolve(0).unwrap();
        assert!(!plan.triggers[0].rights.contains(Rights::RENEW));
        for (path, value) in [
            ("/triggers/0/target/program/function", json!("unknown")),
            ("/triggers/0/target/program/function", json!("reset")),
            ("/triggers/0/rights", json!(["fire","run","view"])),
            ("/programs/managed/submissions/0/entries", json!([])),
            ("/programs/managed/submissions/0/entries/1/name", json!("predict")),
            ("/programs/managed/submissions/0/entries/0/concurrency", json!(5)),
            ("/programs/managed/submissions/0/entries/0/exclusive", json!(true)),
            ("/programs/managed/submissions/0/entries/0/rights", json!(["fire","run","view","view"])),
            ("/programs/managed/submissions/0/entries/0/rights", json!(["fire","run","unknown"])),
            ("/programs/managed/submissions/0/entries/0/rights", json!(["fire"])),
        ] {
            let mut bad = valid.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(parse(&bad.to_string()).resolve(0).is_err(), "{path}");
        }
    }

    #[test]
    fn several_triggers_share_the_managed_program_with_distinct_policies() {
        let managed = r#""programs":{"managed":{"id_base":100,"submissions":[{"source":"a.rs","language":"rust","trust":"trusted"}]}}"#;
        let trigger = |policy: &str, exclusive: bool| {
            format!(
                r#"{{"source":{{"kind":"once","at_ms":0}},"limits":{{"max_fires":1}},
                    "target":{{"kind":"program","policy":"{policy}","exclusive_instance":{exclusive},"program":{{"id":100,"function":"run"}}}},
                    "rights":["fire","renew","commit","run"]}}"#
            )
        };
        // Several Triggers share the one managed program; the kernel lanes keep
        // them apart and each Trigger keeps its own queue policy.
        let shared = format!(
            r#"{{{managed},"triggers":[{},{},{}]}}"#,
            trigger("ordered", false),
            trigger("parallel", false),
            trigger("exclusive", false)
        );
        for key in ["roi_tiles", "roi_relay"] {
            let mut source: serde_json::Value = serde_json::from_str(&shared).unwrap();
            source["programs"]["managed"][key] = true.into();
            assert!(parse(&source.to_string()).resolve(0).unwrap_err().iter()
                .any(|error| error.path == "programs.managed.roi_protocol"));
            source["programs"]["managed"]["roi_protocol"] = true.into();
            assert!(parse(&source.to_string()).resolve(0).is_ok());
        }
        let mut denied: serde_json::Value = serde_json::from_str(&shared).unwrap();
        let m = &mut denied["programs"]["managed"];
        m["roi_protocol"] = true.into();
        m["roi_relay"] = true.into();
        m["roi_inputs"] = serde_json::json!(["T1", "T99"]);
        m["relay_grants"] = serde_json::json!([{"from":"T1","to":"T2"}, {"from":"T1","to":"T1"}]);
        let errors = parse(&denied.to_string()).resolve(0).unwrap_err();
        for field in ["roi_inputs[0]", "roi_inputs[1]", "relay_grants[0]", "relay_grants[1]"] {
            assert!(errors.iter().any(|e| e.path == format!("programs.managed.{field}")));
        }
        let mut independent: serde_json::Value = serde_json::from_str(&shared).unwrap();
        independent["programs"]["managed"]["max_workers"] = 2.into();
        let second = independent["programs"]["managed"]["submissions"][0].clone();
        independent["programs"]["managed"]["submissions"].as_array_mut().unwrap().push(second);
        independent["triggers"][0]["target"]["exclusive_instance"] = true.into();
        independent["triggers"][0]["target"]["program"]["id"] = 101.into();
        assert_eq!(parse(&independent.to_string()).resolve(0).unwrap().programs.managed.len(), 2);
        let resolved = parse(&shared).resolve(0).expect("three Triggers share one managed program");
        assert_eq!(resolved.triggers.iter().filter(|trigger| trigger.managed).count(), 3);
        assert!(parse(&format!(r#"{{{managed},"triggers":[{}]}}"#, trigger("ordered", true))).resolve(0).is_ok());
        let mixed = format!(r#"{{{managed},"triggers":[{},{}]}}"#,
            trigger("latest", false), trigger("ordered", false));
        assert_eq!(parse(&mixed).resolve(0).unwrap().triggers.len(), 2);
        // An exclusive OS instance cannot be shared with another Trigger.
        let errors = parse(&format!(
            r#"{{{managed},"triggers":[{},{}]}}"#,
            trigger("ordered", true),
            trigger("ordered", false)
        ))
            .resolve(0)
            .unwrap_err();
        assert!(
            errors.iter().any(|error| {
                error.path == "triggers[0].target.exclusive_instance"
                    && error.message.contains("only one Trigger")
            }),
            "{errors:?}"
        );
    }

    #[test]
    fn a_trigger_must_be_bounded_and_shaped_like_the_contract() {
        let errors = parse(r#"{"triggers":[{"source":{"kind":"once","at_ms":0},"target":{"kind":"llm"}}]}"#)
            .resolve(0)
            .unwrap_err();
        assert!(errors.iter().any(|error| error.path == "triggers[0].limits"));
        let errors = parse(r#"{"triggers":[{"sorce":{}}]}"#).resolve(0).unwrap_err();
        assert!(errors.iter().any(|error| error.path == "triggers[0].sorce"));
        let errors = parse(r#"{"triggers":[{"source":{"kind":"sometimes"},"limits":{"max_fires":1}}]}"#)
            .resolve(0)
            .unwrap_err();
        assert!(errors.iter().any(|error| error.path == "triggers[0].source.kind"));
    }

    #[test]
    fn unknown_fields_inside_a_trigger_are_all_reported() {
        let errors = parse(
            r#"{"triggers":[{"source":{"kind":"once","at_ms":0,"at_s":1},"limits":{"max_fires":1,"max_fire":2},
                 "target":{"kind":"program","program":{"id":18446744073709551615,"function":"capture","ver":1}},
                 "slott":0}]}"#,
        )
        .resolve(0)
        .unwrap_err();
        let paths: Vec<&str> = errors.iter().map(|error| error.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "triggers[0].limits.max_fire",
                "triggers[0].slott",
                "triggers[0].source.at_s",
                "triggers[0].target.program.ver"
            ]
        );
    }

    #[test]
    fn host_fields_win_over_the_contract_and_must_not_disagree() {
        let config = parse(&format!(
            r#"{{"triggers":[{{"ring":"supervisor","owner":"ops","anchor":"self",{}}}]}}"#,
            capture_trigger().trim_start_matches('{').trim_end_matches('}')
        ));
        let resolved = config.resolve(0).unwrap();
        let trigger = &resolved.triggers[0];
        assert_eq!(trigger.ring, Ring::Supervisor);
        assert_eq!(trigger.config.identity.ring, ContractRing::Supervisor);
        assert_eq!(trigger.config.identity.owner, "ops");
        assert_eq!(trigger.config.context.anchor, "self");

        let clash = parse(
            r#"{"triggers":[{"ring":"system","identity":{"ring":"reactor"},"source":{"kind":"once","at_ms":0},
                 "limits":{"max_fires":1},"target":{"kind":"llm"}}]}"#,
        );
        let errors = clash.resolve(0).unwrap_err();
        assert!(errors.iter().any(|error| error.path == "triggers[0].ring"));
    }

    #[test]
    fn slots_avoid_the_tool_triggers_and_anchor_by_id() {
        let text = format!(
            r#"{{"kernel":{{"slots":4}},"triggers":[{},{}]}}"#,
            capture_trigger(),
            r#"{"source":{"kind":"once","at_ms":0},"limits":{"max_fires":1},"target":{"kind":"llm"},
                "anchor":"T1","root_grants":[{"holder":"self","target":"T1","right":"read","level":"manage"}]}"#
        );
        let errors = parse(&text).resolve(0).unwrap_err();
        // No model is configured, so the second Trigger is refused; the slots
        // and the anchor still resolved.
        assert!(errors.iter().any(|error| error.path == "triggers[1].target.kind"));
        assert!(!errors.iter().any(|error| error.path.ends_with(".anchor")));

        let taken = format!(
            r#"{{"kernel":{{"slots":4}},"triggers":[{{"slot":2,{}}}]}}"#,
            capture_trigger().trim_start_matches('{').trim_end_matches('}')
        );
        let errors = parse(&taken).resolve(0).unwrap_err();
        assert!(errors.iter().any(|error| error.path == "triggers[0].slot"));
    }

    #[test]
    fn root_grants_name_registered_triggers_and_contract_rights() {
        let text = format!(
            r#"{{"triggers":[{{"root_grants":[{{"holder":"self","target":"self","right":"write:source.period_ms","level":"manage_manage"}},{{"holder":"self","target":"self","right":"get"}}],{}}}]}}"#,
            capture_trigger().trim_start_matches('{').trim_end_matches('}')
        );
        let resolved = parse(&text).resolve(0).unwrap();
        let grants = &resolved.triggers[0].grants;
        assert_eq!(grants[0].op, "@@write:source.period_ms");
        assert_eq!(grants[0].holder, "T1");
        assert_eq!(grants[1].op, "get");
        assert_eq!(grants[1].rights, vec![Right::whole(Verb::Read)]);

        let bad = format!(
            r#"{{"triggers":[{{"root_grants":[{{"holder":"self","target":"self","right":"macro"}},{{"holder":"self","target":"self","right":"fly"}}],{}}}]}}"#,
            capture_trigger().trim_start_matches('{').trim_end_matches('}')
        );
        let errors = parse(&bad).resolve(0).unwrap_err();
        assert_eq!(errors.iter().filter(|error| error.path.ends_with(".right")).count(), 2);
    }

    #[test]
    fn a_model_target_needs_a_model_and_matching_parameters() {
        let trigger = r#"{"source":{"kind":"once","at_ms":0},"limits":{"max_fires":1},"target":{"kind":"llm"}}"#;
        let errors = parse(&format!(r#"{{"triggers":[{trigger}]}}"#)).resolve(0).unwrap_err();
        assert!(errors.iter().any(|error| error.path == "triggers[0].target.kind"));

        let model = r#""model":{"kind":"http","provider":"opendesign-amr","model":"minimax-m4","key_env":"HRT_KEY","effort":"high","send_tools":true}"#;
        let resolved = parse(&format!(r#"{{{model},"triggers":[{trigger}]}}"#)).resolve(0).unwrap();
        assert_eq!(resolved.triggers[0].config.inference.effort, Effort::High);

        let errors = parse(&format!(
            r#"{{{model},"triggers":[{{"source":{{"kind":"once","at_ms":0}},"limits":{{"max_fires":1}},"target":{{"kind":"llm"}},
                 "inference":{{"model":"other","provider":"elsewhere","effort":"none"}}}}]}}"#
        ))
        .resolve(0)
        .unwrap_err();
        let paths: Vec<&str> = errors.iter().map(|error| error.path.as_str()).collect();
        assert_eq!(
            paths,
            ["triggers[0].inference.effort", "triggers[0].inference.model", "triggers[0].inference.provider"]
        );
    }

    #[test]
    fn a_key_source_is_required_and_unique() {
        let base = |extra: &str| {
            format!(
                r#"{{"model":{{"kind":"http","provider":"deepseek-official","model":"deepseek-chat"{extra}}}}}"#
            )
        };
        assert!(parse(&base(r#","key_env":"HRT_KEY""#)).resolve(0).is_ok());
        assert!(parse(&base(r#","key_file":"key.txt""#)).resolve(0).is_ok());
        let errors = parse(&base("")).resolve(0).unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path, "model.key_env");
        let errors = parse(&base(r#","key_env":"A","key_file":"b""#)).resolve(0).unwrap_err();
        assert_eq!(errors[0].path, "model.key_env");
    }

    #[test]
    fn a_key_variable_may_not_be_a_system_variable() {
        let model = |name: &str| {
            format!(
                r#"{{"model":{{"kind":"http","provider":"deepseek-official","model":"deepseek-chat","key_env":"{name}"}}}}"#
            )
        };
        for name in ["PATH", "path", "SystemRoot", "SYSTEMROOT", "TEMP", "NODE_OPTIONS"] {
            let errors = parse(&model(name)).resolve(0).unwrap_err();
            assert_eq!(errors.len(), 1, "{name}: {errors:?}");
            assert_eq!(errors[0].path, "model.key_env");
            assert!(errors[0].message.contains("system variable"), "{name}: {}", errors[0].message);
        }
        assert!(parse(&model("HRT_MODEL_KEY")).resolve(0).is_ok());
        assert!(parse(&model("PathFinder")).resolve(0).is_ok());
    }

    #[test]
    fn an_endpoint_must_be_https_or_loopback_http() {
        let model = |base_url: &str| {
            format!(
                r#"{{"model":{{"kind":"http","provider":"custom","model":"m","key_env":"K","base_url":"{base_url}"}}}}"#
            )
        };
        assert!(parse(&model("https://example.test/v1/responses")).resolve(0).is_ok());
        assert!(parse(&model("http://127.0.0.1:8080/v1/responses")).resolve(0).is_ok());
        for bad in ["http://example.test/v1", "ftp://example.test/v1", "https://user:pw@example.test/v1", "not a url"] {
            let errors = parse(&model(bad)).resolve(0).unwrap_err();
            assert_eq!(errors[0].path, "model.base_url", "{bad}");
        }
    }

    #[test]
    fn admission_limits_are_checked_before_the_kernel_sees_them() {
        let errors = parse(r#"{"kernel":{"admission":{"base_rpm":0}}}"#).resolve(0).unwrap_err();
        assert!(errors.iter().any(|error| error.path == "kernel.admission.base_rpm"));
        let errors = parse(r#"{"kernel":{"admission":{"base_rpm":10,"hard_rpm":5}}}"#).resolve(0).unwrap_err();
        assert!(errors.iter().any(|error| error.path == "kernel.admission.hard_rpm"));
        let errors = parse(r#"{"kernel":{"admission":{"voice_rpm":10}}}"#).resolve(0).unwrap_err();
        assert!(errors.iter().any(|error| error.path == "kernel.admission.voice_slots"));
    }

    #[test]
    fn programs_must_be_known_and_trusted() {
        let errors = parse(r#"{"programs":{"trusted":["nope"]}}"#).resolve(0).unwrap_err();
        assert_eq!(errors[0].path, "programs.trusted[0]");
        let errors = parse(r#"{"tools":{"enabled":false},"programs":{"trusted":["any_click"]}}"#)
            .resolve(0)
            .unwrap_err();
        assert_eq!(errors[0].path, "programs.trusted[0]");
        let errors = parse(
            r#"{"programs":{"managed":{"submissions":[{"source":"a.rs","language":"rust","trust":"untrusted"}]}}}"#,
        )
        .resolve(0)
        .unwrap_err();
        assert_eq!(errors[0].path, "programs.managed.submissions[0].trust");
        let errors = parse(
            r#"{"programs":{"managed":{"submissions":[{"source":"b.rs","language":"go","trust":"trusted"}]}}}"#,
        )
        .resolve(0)
        .unwrap_err();
        assert_eq!(errors[0].path, "programs.managed.submissions[0].language");
        let errors = parse(
            r#"{"programs":{"managed":{"submissions":[{"source":"a.rs","language":"rust","trust":"trusted"},{"source":"b.rs","language":"rust","trust":"trusted"}]}}}"#,
        )
        .resolve(0)
        .unwrap_err();
        assert_eq!(errors[0].path, "programs.managed.submissions");
        let resolved = parse(
            r#"{"programs":{"managed":{"id_base":100,"submissions":[{"source":"a.rs","language":"rust","trust":"trusted"}]}}}"#,
        )
        .resolve(0)
        .unwrap();
        assert_eq!(resolved.programs.managed.get(&100), Some(&0));
    }

    #[test]
    fn panel_and_observability_are_bounded() {
        let errors = parse(r#"{"panel":{"addr":"0.0.0.0"},"obs":{"rotate_bytes":10,"file":"a/b"}}"#)
            .resolve(0)
            .unwrap_err();
        let paths: Vec<&str> = errors.iter().map(|error| error.path.as_str()).collect();
        assert_eq!(paths, ["obs.file", "obs.rotate_bytes", "panel.addr"]);
        assert!(parse(r#"{"panel":{"port":0}}"#).resolve(0).is_ok());
    }

    #[test]
    fn the_field_table_is_sorted_and_unique() {
        let mut seen = BTreeSet::new();
        for doc in FIELDS {
            assert!(seen.insert(doc.path), "duplicate field {}", doc.path);
            assert!(!doc.doc.is_empty(), "{} has no documentation", doc.path);
        }
    }

    #[test]
    fn management_is_an_explicit_ring_one_model_opt_in() {
        let model = r#""model":{"kind":"script","path":"script.json"}"#;
        let llm = r#"{"source":{"kind":"once","at_ms":1000},"limits":{"max_fires":1,"expires_at_us":9000000},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"coordinate"}]}}"#;
        let inner = &llm[1..llm.len() - 1];
        // Omitted means closed: the config-only path keeps the Ring 1 default grammar.
        let default = parse(&format!(r#"{{{model},"triggers":[{{"ring":"supervisor",{inner}}}]}}"#))
            .resolve(0)
            .unwrap();
        assert!(!default.triggers[0].management);
        assert_eq!(default.triggers[0].ring, Ring::Supervisor);
        // Explicit opt-in is recorded for the host registrar.
        let enabled = parse(&format!(
            r#"{{{model},"triggers":[{{"ring":"supervisor","management":true,{inner}}}]}}"#
        ))
        .resolve(0)
        .unwrap();
        assert!(enabled.triggers[0].management);
        assert_eq!(enabled.triggers[0].ring, Ring::Supervisor);

        // A direct macro target exists, but it is not a Ring 1 LLM target: the
        // management switch cannot act on it and must still be refused.
        let macro_trigger = r#"{"source":{"kind":"once","at_ms":1000},"limits":{"max_fires":1,"expires_at_us":9000000},"target":{"kind":"macro","macro":{"id":7,"version":1}}}"#;
        // Every shape that cannot act on the switch is refused, not ignored.
        for (label, text) in [
            (
                "reactor",
                format!(r#"{{{model},"triggers":[{{"ring":"reactor","management":true,{inner}}}]}}"#),
            ),
            (
                "system",
                format!(r#"{{{model},"triggers":[{{"ring":"system","management":true,{inner}}}]}}"#),
            ),
            (
                "compact",
                format!(
                    r#"{{{model},"triggers":[{{"ring":"supervisor","management":true,{}}}]}}"#,
                    inner.replace(r#""protocol":"functions""#, r#""protocol":"compact""#)
                ),
            ),
            (
                "no core tools",
                format!(
                    r#"{{{model},"triggers":[{{"ring":"supervisor","management":true,{}}}]}}"#,
                    inner.replace(
                        r#""blocks":[{"kind":"text","text":"coordinate"}]"#,
                        r#""blocks":[{"kind":"text","text":"coordinate"}],"tools":{"core":false}"#
                    )
                ),
            ),
            (
                "program target",
                format!(
                    r#"{{"triggers":[{{"ring":"supervisor","management":true,{}}}]}}"#,
                    capture_trigger().trim_start_matches('{').trim_end_matches('}')
                ),
            ),
            (
                "direct macro target",
                format!(
                    r#"{{{model},"triggers":[{{"ring":"supervisor","management":true,{}}}]}}"#,
                    &macro_trigger[1..macro_trigger.len() - 1]
                ),
            ),
        ] {
            let errors = parse(&text).resolve(0).unwrap_err();
            assert!(
                errors.iter().any(|error| error.path == "triggers[0].management"),
                "{label}: {errors:?}"
            );
        }
        let wrong_type = parse(&format!(
            r#"{{{model},"triggers":[{{"management":"yes",{inner}}}]}}"#
        ))
        .resolve(0)
        .unwrap_err();
        assert!(wrong_type.iter().any(|error| error.path == "triggers[0]"), "{wrong_type:?}");

        // Without the inapplicable switch a direct macro target resolves: the
        // old "not implemented" expectation was stale after direct macros landed.
        let direct = parse(&format!(r#"{{{model},"triggers":[{macro_trigger}]}}"#))
            .resolve(0)
            .unwrap();
        assert!(!direct.triggers[0].management, "management stays closed by default");
        assert_eq!(direct.triggers[0].config.target.kind, TargetKind::Macro);
        let reference = direct.triggers[0].config.target.r#macro.as_ref().expect("direct macro reference resolves");
        assert_eq!(reference.id, 7);
        assert_eq!(reference.version, Some(1));
    }

    #[test]
    fn macro_only_execution_tier_is_explicit_and_fail_closed() {
        let model = r#""model":{"kind":"script","path":"script.json"}"#;
        let pure = r#""ring":"reactor","execution":"macro_only","source":{"kind":"external","external":{"channel":"r2"}},"limits":{"max_fires":5,"expires_at_us":9000000},"target":{"kind":"llm"},"inference":{"protocol":"symbols"},"input":{"blocks":[{"kind":"text","text":"only macros"}],"tools":{"core":false,"tail":[]}},"output":{"actions":["click"],"macros":["T2.A"],"free_text":false}"#;
        let resolved = parse(&format!(r#"{{{model},"triggers":[{{{pure}}}]}}"#)).resolve(0).unwrap();
        assert_eq!(resolved.triggers[0].execution, ExecutionMode::MacroOnly);
        assert_eq!(resolved.triggers[0].ring, Ring::Reactor);
        let normal = pure.replace(r#""execution":"macro_only","#, "");
        let resolved = parse(&format!(r#"{{{model},"triggers":[{{{normal}}}]}}"#)).resolve(0).unwrap();
        assert_eq!(resolved.triggers[0].execution, ExecutionMode::Normal);
        for (label, changed) in [
            ("supervisor", pure.replace(r#""ring":"reactor""#, r#""ring":"supervisor""#)),
            ("functions", pure.replace(r#""protocol":"symbols""#, r#""protocol":"functions""#)),
            ("core", pure.replace(r#""core":false"#, r#""core":true"#)),
            ("tail", pure.replace(r#""tail":[]"#, r#""tail":["click"]"#)),
            (
                "tools block",
                pure.replace(
                    r#""blocks":[{"kind":"text","text":"only macros"}]"#,
                    r#""blocks":[{"kind":"text","text":"only macros"},{"kind":"tools","params":{"names":["tap"]}}]"#,
                ),
            ),
            ("free_text", pure.replace(r#""free_text":false"#, r#""free_text":true"#)),
            ("empty allowlist", pure.replace(r#""macros":["T2.A"]"#, r#""macros":[]"#)),
        ] {
            let errors = parse(&format!(r#"{{{model},"triggers":[{{{changed}}}]}}"#))
                .resolve(0)
                .unwrap_err();
            assert!(
                errors.iter().any(|error| error.path == "triggers[0].execution"),
                "{label}: {errors:?}"
            );
        }
        let wrong = parse(&format!(
            r#"{{{model},"triggers":[{{{}}}]}}"#,
            pure.replace(r#""execution":"macro_only""#, r#""execution":"strict""#)
        ))
        .resolve(0)
        .unwrap_err();
        assert!(wrong.iter().any(|error| error.path == "triggers[0]"), "{wrong:?}");
    }

    #[test]
    fn macro_selector_tier_is_explicit_functions_only_and_fail_closed() {
        let model = r#""model":{"kind":"script","path":"script.json"}"#;
        let selector = r#""ring":"reactor","execution":"macro_selector","source":{"kind":"external","external":{"channel":"r2"}},"limits":{"max_fires":5,"expires_at_us":9000000},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"only macros"}],"tools":{"core":false,"tail":[]}},"output":{"actions":["click"],"macros":["fast"],"free_text":false}"#;
        let resolved = parse(&format!(r#"{{{model},"triggers":[{{{selector}}}]}}"#)).resolve(0).unwrap();
        assert_eq!(resolved.triggers[0].execution, ExecutionMode::MacroSelector);
        assert_eq!(resolved.triggers[0].ring, Ring::Reactor);
        for (label, changed) in [
            ("symbols", selector.replace(r#""protocol":"functions""#, r#""protocol":"symbols""#)),
            ("supervisor", selector.replace(r#""ring":"reactor""#, r#""ring":"supervisor""#)),
            ("core", selector.replace(r#""core":false"#, r#""core":true"#)),
            ("tail", selector.replace(r#""tail":[]"#, r#""tail":["click"]"#)),
            (
                "tools block",
                selector.replace(
                    r#""blocks":[{"kind":"text","text":"only macros"}]"#,
                    r#""blocks":[{"kind":"text","text":"only macros"},{"kind":"tools","params":{"names":["tap"]}}]"#,
                ),
            ),
            ("free_text", selector.replace(r#""free_text":false"#, r#""free_text":true"#)),
            ("empty allowlist", selector.replace(r#""macros":["fast"]"#, r#""macros":[]"#)),
        ] {
            let errors = match parse(&format!(r#"{{{model},"triggers":[{{{changed}}}]}}"#)).resolve(0) {
                Ok(_) => panic!("{label}: accepted a malformed selector"),
                Err(errors) => errors,
            };
            assert!(
                errors.iter().any(|error| error.path == "triggers[0].execution"),
                "{label}: {errors:?}"
            );
        }
    }
}

impl HostConfig {
    /// Startup validation for checkpoint/recovery configuration. Off mode never
    /// creates or opens a path and therefore performs zero checkpoint I/O.
    /// Startup validation and resolved path for Host::try_new/tests.
    pub fn checkpoint_startup_path(&self) -> Result<Option<std::path::PathBuf>, String> {
        let mut errors = Vec::new();
        self.check_checkpoint(&mut errors);
        if let Some(first) = errors.first() {
            return Err(format!("{}: {}", first.path, first.message));
        }
        match self.checkpoint.mode {
            CheckpointMode::Off => Ok(None),
            CheckpointMode::Durable => Ok(Some(std::path::PathBuf::from(self.checkpoint.path.as_deref().unwrap_or_default().trim()))),
        }
    }
}

