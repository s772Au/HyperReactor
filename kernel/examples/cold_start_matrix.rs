//! Reproducible cold-start and missed-deadline matrix on the real Host.
//!
//! The runner constructs a fresh Host per sample with an injected ManualClock
//! and a RecordingDevice (optionally wrapped to delay capture delivery).
//! Model rounds use the real ScriptedTransport; the three view-publication
//! cases configure no model transport. It never sleeps, opens a network socket,
//! uses a browser or calls a real model. Host event times are virtual
//! microseconds on the injected clock; wall_us is the runner's own Instant
//! duration and is only a diagnostic, not an online latency claim. See
//! docs/COLD-START-MATRIX.md. Rows are streamed to the JSONL output and the
//! summary is aggregated incrementally under a hard per-case iteration cap.
//!
//! cargo run --locked --offline --all-features --manifest-path kernel/Cargo.toml \
//!   --example cold_start_matrix -- --samples 200 --warmup 5 \
//!   --jsonl cold-start.jsonl --summary cold-start.summary.json

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{
        self, Candidate, Caps, CaptureReply, Device, DeviceMessage, DeviceRequest, Frame,
        ImageGeometry, Rect, ResponseBody, SceneInfo, Scale, Ticket,
    },
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, FeedSpec, FeedWindow, LatestWindow, Protocol,
            RpmClass, SourceKind, TargetKind,
        },
    },
    host::{
        Host, HostDeps, ManualClock,
        assembly::{PreparedBlock, PreparedImage, PreparedSample, capture_feed_key},
        config::{CandidateFeedConfig, CandidateRoi, HostConfig, VisionConfig},
        testing::{RecordingDevice, SyntheticFrames, pixels, scene},
    },
    obs::{EventKind, ObsEvent},
    security::{Mode, Rule},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent, testing::{ScriptedTransport, Step}},
    triggers::Event,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

pub const ROW_SCHEMA: &str = "cold-start-matrix-row-v1";
pub const SUMMARY_SCHEMA: &str = "cold-start-matrix-summary-v1";
pub const DEFAULT_SAMPLES: usize = 200;
pub const DEFAULT_WARMUP: usize = 5;
/// Hard per-case iteration cap. Every sample drives a fresh real Host (whose
/// ephemeral archive and worker threads dominate the cost), so unbounded
/// `--samples`/`--warmup` would turn into an hours-long run and a multi-GB
/// JSONL file. 2000 iterations per case x 11 cases = 22000 rows (~20 MB of
/// JSONL at the measured ~922 bytes/row).
pub const MAX_ITERATIONS_PER_CASE: usize = 2_000;
pub const MAX_TOTAL_ROWS: usize = MAX_ITERATIONS_PER_CASE * 11;
pub const COLD_CLOCK_START_US: u64 = 6_000_000;

const MAX_PUMP_STEPS: usize = 400_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Case {
    ColdOverdueHoldSnapshot,
    ColdOverdueTimeoutNoSnapshot,
    CaptureStartedAfterDeadline,
    CaptureReplyLateSameTick,
    LateCaptureNoRecaptureStopped,
    DispatchAgeBelow,
    DispatchAgeEqual,
    DispatchAgeAbove,
    PublishAgeBelow,
    PublishAgeEqual,
    PublishAgeAbove,
}

impl Case {
    pub const ALL: [Case; 11] = [
        Case::ColdOverdueHoldSnapshot,
        Case::ColdOverdueTimeoutNoSnapshot,
        Case::CaptureStartedAfterDeadline,
        Case::CaptureReplyLateSameTick,
        Case::LateCaptureNoRecaptureStopped,
        Case::DispatchAgeBelow,
        Case::DispatchAgeEqual,
        Case::DispatchAgeAbove,
        Case::PublishAgeBelow,
        Case::PublishAgeEqual,
        Case::PublishAgeAbove,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Case::ColdOverdueHoldSnapshot => "cold_overdue_hold_snapshot",
            Case::ColdOverdueTimeoutNoSnapshot => "cold_overdue_timeout_no_snapshot",
            Case::CaptureStartedAfterDeadline => "capture_started_after_deadline",
            Case::CaptureReplyLateSameTick => "capture_reply_late_same_tick",
            Case::LateCaptureNoRecaptureStopped => "late_capture_no_recapture_stopped",
            Case::DispatchAgeBelow => "dispatch_age_below",
            Case::DispatchAgeEqual => "dispatch_age_equal",
            Case::DispatchAgeAbove => "dispatch_age_above",
            Case::PublishAgeBelow => "publish_age_below",
            Case::PublishAgeEqual => "publish_age_equal",
            Case::PublishAgeAbove => "publish_age_above",
        }
    }

    pub fn axis(self) -> &'static str {
        match self {
            Case::ColdOverdueHoldSnapshot | Case::ColdOverdueTimeoutNoSnapshot => {
                "nonzero_clock_overdue_periodic_trigger_hold"
            }
            Case::CaptureStartedAfterDeadline => "capture_delay_after_deadline",
            Case::CaptureReplyLateSameTick => "late_reply_same_tick",
            Case::LateCaptureNoRecaptureStopped => "trigger_stopped_before_late_reply",
            Case::DispatchAgeBelow | Case::DispatchAgeEqual | Case::DispatchAgeAbove => {
                "frame_age_final_dispatch"
            }
            Case::PublishAgeBelow | Case::PublishAgeEqual | Case::PublishAgeAbove => {
                "frame_age_publication"
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Cold,
    Warm,
}

impl Class {
    pub fn id(self) -> &'static str {
        match self {
            Class::Cold => "cold",
            Class::Warm => "warm",
        }
    }
    pub fn measured(self) -> bool {
        self == Class::Warm
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Row {
    pub schema: String,
    pub case: String,
    pub axis: String,
    pub class: Class,
    pub measured: bool,
    /// 0-based iteration within the case over cold + warm runs.
    pub iteration: u64,
    /// 0-based index within its class (cold warmup index or measured warm sample).
    pub run: u64,
    pub clock_start_us: u64,
    pub due_at: Option<u64>,
    pub next_wake_us_initial: Option<u64>,
    pub observations: u64,
    pub rounds_started: u64,
    pub rounds_completed: u64,
    pub rounds_aborted: u64,
    pub opportunity_us: Option<u64>,
    pub trigger_fired_us: Option<u64>,
    pub trigger_fired_seq: Option<u64>,
    pub candidate_published_us: Option<u64>,
    pub candidate_published_seq: Option<u64>,
    pub capture_start_us: Option<u64>,
    pub capture_end_us: Option<u64>,
    pub observation_us: Option<u64>,
    pub dispatch_us: Option<u64>,
    pub commit_us: Option<u64>,
    pub abort_us: Option<u64>,
    pub reject_us: Option<u64>,
    pub frame_age_us: Option<u64>,
    pub outcome: String,
    pub reason: Option<String>,
    pub completed: bool,
    pub aborted: bool,
    pub failed: bool,
    pub effect_rejected: u64,
    pub frame_missing: u64,
    pub vision_rejected: u64,
    pub candidate_rejected: u64,
    pub rejected: u64,
    pub steps: u64,
    pub wall_us: u64,
    pub virtual_metric: String,
    pub virtual_us: Option<u64>,
}

impl Row {
    fn new(case: Case, clock_start_us: u64, class: Class, iteration: u64, run: u64) -> Self {
        Self {
            schema: ROW_SCHEMA.to_owned(),
            case: case.id().to_owned(),
            axis: case.axis().to_owned(),
            class,
            measured: class.measured(),
            iteration,
            run,
            clock_start_us,
            due_at: None,
            next_wake_us_initial: None,
            observations: 0,
            rounds_started: 0,
            rounds_completed: 0,
            rounds_aborted: 0,
            opportunity_us: None,
            trigger_fired_us: None,
            trigger_fired_seq: None,
            candidate_published_us: None,
            candidate_published_seq: None,
            capture_start_us: None,
            capture_end_us: None,
            observation_us: None,
            dispatch_us: None,
            commit_us: None,
            abort_us: None,
            reject_us: None,
            frame_age_us: None,
            outcome: String::new(),
            reason: None,
            completed: false,
            aborted: false,
            failed: false,
            effect_rejected: 0,
            frame_missing: 0,
            vision_rejected: 0,
            candidate_rejected: 0,
            rejected: 0,
            steps: 0,
            wall_us: 0,
            virtual_metric: String::new(),
            virtual_us: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub samples: usize,
    pub warmup: usize,
    pub jsonl: Option<PathBuf>,
    pub summary: Option<PathBuf>,
}

pub fn usage() -> &'static str {
    "cold_start_matrix [--samples N] [--warmup M] [--jsonl PATH] [--summary PATH]\n\
     \x20 --samples N  measured warm samples per case, 1..=2000 (default 200)\n\
     \x20 --warmup M   cold pre-warmup iterations per case, 0..=2000 (default 5)\n\
     \x20              --warmup + --samples must be <= 2000 per case\n\
     \x20              hard cap: 11 cases x 2000 = 22000 rows (~20 MB JSONL)\n\
     \x20 --jsonl PATH write raw JSONL rows to PATH (streamed)\n\
     \x20 --summary PATH write the summary JSON to PATH (default: stdout)\n\
     \x20 --jsonl and --summary must resolve to different paths; each output parent\n\
     \x20 directory must exist and be writable, and the target must not be a\n\
     \x20 directory. Outputs are written to sibling temp files and atomically renamed.\n\
     \x20 Exits: 0 ok; 2 invalid arguments/output paths/limits before the matrix;\n\
     \x20 1 expectation failure or runtime output failure.\n\
     Runs every case on a fresh real Host with ManualClock and RecordingDevice;\n\
     model cases use ScriptedTransport (publication cases configure no model\n\
     transport). No sleep, browser, network or real model is used."
}

pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut samples: Option<usize> = None;
    let mut warmup: Option<usize> = None;
    let mut jsonl: Option<PathBuf> = None;
    let mut summary: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        let mut take = |name: &str| -> Result<String, String> {
            i += 1;
            args.get(i).cloned().ok_or_else(|| format!("missing value for {name}"))
        };
        match arg {
            "--samples" => {
                if samples.is_some() { return Err("duplicate --samples".into()); }
                let text = take(arg)?;
                let value: usize = text.parse().map_err(|_| "--samples must be an integer".to_owned())?;
                if value == 0 { return Err("--samples must be at least 1".into()); }
                if value > MAX_ITERATIONS_PER_CASE {
                    return Err(format!("--samples {value} exceeds the hard limit of {MAX_ITERATIONS_PER_CASE} measured samples per case ({MAX_TOTAL_ROWS} total rows)"));
                }
                samples = Some(value);
            }
            "--warmup" => {
                if warmup.is_some() { return Err("duplicate --warmup".into()); }
                let text = take(arg)?;
                let value: usize = text.parse().map_err(|_| "--warmup must be a non-negative integer".to_owned())?;
                if value > MAX_ITERATIONS_PER_CASE {
                    return Err(format!("--warmup {value} exceeds the hard limit of {MAX_ITERATIONS_PER_CASE} cold iterations per case ({MAX_TOTAL_ROWS} total rows)"));
                }
                warmup = Some(value);
            }
            "--jsonl" => {
                if jsonl.is_some() { return Err("duplicate --jsonl".into()); }
                let value = take(arg)?;
                if value.is_empty() { return Err("--jsonl path must not be empty".into()); }
                jsonl = Some(PathBuf::from(value));
            }
            "--summary" => {
                if summary.is_some() { return Err("duplicate --summary".into()); }
                let value = take(arg)?;
                if value.is_empty() { return Err("--summary path must not be empty".into()); }
                summary = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown argument {other}")),
        }
        i += 1;
    }
    let samples = samples.unwrap_or(DEFAULT_SAMPLES);
    let warmup = warmup.unwrap_or(DEFAULT_WARMUP);
    let total = warmup
        .checked_add(samples)
        .ok_or("warmup + samples overflows")?;
    if total > MAX_ITERATIONS_PER_CASE {
        return Err(format!(
            "warmup + samples = {total} exceeds the per-case iteration limit of {MAX_ITERATIONS_PER_CASE} ({MAX_TOTAL_ROWS} total rows across 11 cases)"
        ));
    }
    Ok(Options { samples, warmup, jsonl, summary })
}

// ---------------------------------------------------------------------------
// Output path validation, preflight and atomic sibling-temp writes
// ---------------------------------------------------------------------------

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Make an output path absolute and collapse `.`/`..` lexically. The target
/// need not exist yet; parent existence is checked separately.
pub fn normalize_output_path(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("output path must not be empty".into());
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("cannot resolve current directory for output path {}: {error}", path.display()))?
            .join(path)
    };
    let mut prefix: Option<OsString> = None;
    let mut rooted = false;
    let mut stack: Vec<OsString> = Vec::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix_part) => prefix = Some(prefix_part.as_os_str().to_os_string()),
            Component::RootDir => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => {
                stack.pop();
            }
            Component::Normal(part) => stack.push(part.to_os_string()),
        }
    }
    if stack.is_empty() {
        return Err(format!("output path {} does not name a file", path.display()));
    }
    if !rooted {
        return Err(format!("output path {} cannot be normalized to an absolute path", path.display()));
    }
    let mut out = PathBuf::new();
    if let Some(prefix) = prefix {
        out.push(prefix);
    }
    out.push(std::path::MAIN_SEPARATOR.to_string());
    for part in stack {
        out.push(part);
    }
    Ok(out)
}

pub fn output_paths_equivalent(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn validate_output_target(label: &str, path: &Path) -> Result<PathBuf, String> {
    if path.is_dir() {
        return Err(format!("{label} output path {} is a directory", path.display()));
    }
    if path.file_name().is_none() {
        return Err(format!("{label} output path {} does not name a file", path.display()));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("{label} output path {} has no parent directory", path.display()))?;
    if !parent.is_dir() {
        return Err(format!("{label} output parent directory {} does not exist or is not a directory", parent.display()));
    }
    Ok(parent.to_path_buf())
}

/// One output reserved in its target's parent directory. The temp file is
/// created during preflight (proving the parent is writable), data is written
/// and synced there, and only then atomically renamed onto the target. Drop
/// removes an uncommitted temp file, so failed writes leave no half file and
/// do not disturb an existing target.
#[derive(Debug)]
pub struct PreparedOutput {
    target: PathBuf,
    temp: PathBuf,
    committed: bool,
}

impl PreparedOutput {
    fn prepare(label: &str, target: PathBuf) -> Result<Self, String> {
        let parent = validate_output_target(label, &target)?;
        for _ in 0..1000 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temp = parent.join(format!(".hrt-cold-start-{}-{id}.tmp", std::process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&temp) {
                Ok(file) => {
                    drop(file);
                    return Ok(Self { target, temp, committed: false });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(format!(
                        "{label} output parent directory {} is not writable: cannot create a temporary file: {error}",
                        parent.display()
                    ));
                }
            }
        }
        Err(format!(
            "{label} output parent directory {} is not writable: cannot allocate a unique temporary file",
            parent.display()
        ))
    }
    pub fn target(&self) -> &Path {
        &self.target
    }
    pub fn temp(&self) -> &Path {
        &self.temp
    }
    pub fn open_temp(&self) -> Result<File, String> {
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.temp)
            .map_err(|error| format!("cannot open temporary output {} for {}: {error}", self.temp.display(), self.target.display()))
    }
    pub fn write_temp(&self, bytes: &[u8]) -> Result<(), String> {
        let mut file = self.open_temp()?;
        file.write_all(bytes)
            .map_err(|error| format!("cannot write {}: {error}", self.target.display()))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync {}: {error}", self.target.display()))?;
        Ok(())
    }
    pub fn commit(mut self) -> Result<(), String> {
        fs::rename(&self.temp, &self.target)
            .map_err(|error| format!("cannot atomically replace {}: {error}", self.target.display()))?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for PreparedOutput {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

/// Validate both output paths and reserve sibling temp files before any sample runs.
pub fn prepare_outputs(options: &Options) -> Result<(Option<PreparedOutput>, Option<PreparedOutput>), String> {
    let jsonl = options.jsonl.as_deref().map(normalize_output_path).transpose()?;
    let summary = options.summary.as_deref().map(normalize_output_path).transpose()?;
    if let (Some(a), Some(b)) = (&jsonl, &summary)
        && output_paths_equivalent(a, b)
    {
        return Err(format!(
            "--jsonl and --summary resolve to the same output path {}; choose two different files",
            a.display()
        ));
    }
    if let Some(path) = &jsonl {
        validate_output_target("--jsonl", path)?;
    }
    if let Some(path) = &summary {
        validate_output_target("--summary", path)?;
    }
    let jsonl = match jsonl {
        Some(path) => Some(PreparedOutput::prepare("--jsonl", path)?),
        None => None,
    };
    let summary = match summary {
        Some(path) => Some(PreparedOutput::prepare("--summary", path)?),
        None => None,
    };
    Ok((jsonl, summary))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Quantiles {
    pub n: usize,
    pub unit: String,
    pub denominator: String,
    pub min: Option<u64>,
    pub p50: Option<u64>,
    pub p95: Option<u64>,
    pub p99: Option<u64>,
    pub p99_9: Option<u64>,
    pub max: Option<u64>,
}

/// Nearest-rank quantile: sorted[ceil(numerator * n / denominator) - 1].
pub fn nearest_rank(sorted: &[u64], numerator: u64, denominator: u64) -> Option<u64> {
    if sorted.is_empty() || denominator == 0 {
        return None;
    }
    let n = sorted.len() as u64;
    let rank = n.saturating_mul(numerator).div_ceil(denominator).max(1);
    sorted.get((rank - 1) as usize).copied()
}

pub fn quantiles(values: &[u64], unit: &str, denominator: &str) -> Quantiles {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    Quantiles {
        n,
        unit: unit.to_owned(),
        denominator: denominator.to_owned(),
        min: sorted.first().copied(),
        p50: nearest_rank(&sorted, 50, 100),
        p95: nearest_rank(&sorted, 95, 100),
        p99: nearest_rank(&sorted, 99, 100),
        p99_9: nearest_rank(&sorted, 999, 1000),
        max: sorted.last().copied(),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClassSummary {
    pub rows: usize,
    pub measured_rows: usize,
    pub completed: usize,
    pub aborted: usize,
    pub failed: usize,
    pub rejected_runs: u64,
    pub rounds_started: u64,
    pub rounds_completed: u64,
    pub rounds_aborted: u64,
    pub effect_rejected: u64,
    pub frame_missing: u64,
    pub vision_rejected: u64,
    pub candidate_rejected: u64,
    pub rejected_events: u64,
    pub outcomes: BTreeMap<String, usize>,
    pub virtual_metric: Option<String>,
    pub metrics: BTreeMap<String, Quantiles>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaseSummary {
    pub case: String,
    pub axis: String,
    pub cold: ClassSummary,
    pub warm: ClassSummary,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Totals {
    pub rows: usize,
    pub cold_rows: usize,
    pub warm_rows: usize,
    pub failed: usize,
    pub completed: usize,
    pub aborted: usize,
    pub rejected_runs: u64,
    pub rejected_events: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Summary {
    pub schema: String,
    pub samples: usize,
    pub warmup: usize,
    pub max_iterations_per_case: usize,
    pub max_total_rows: usize,
    pub total_rows: usize,
    pub wall_elapsed_us: u64,
    pub quantile_rule: String,
    pub clock_source: String,
    pub notes: Vec<String>,
    pub cases: Vec<CaseSummary>,
    pub totals: Totals,
    pub failed: bool,
    pub failure_reasons: Vec<String>,
}

#[derive(Debug, Default)]
struct ClassAccumulator {
    rows: usize,
    measured_rows: usize,
    completed: usize,
    aborted: usize,
    failed: usize,
    rejected_runs: u64,
    rounds_started: u64,
    rounds_completed: u64,
    rounds_aborted: u64,
    effect_rejected: u64,
    frame_missing: u64,
    vision_rejected: u64,
    candidate_rejected: u64,
    rejected_events: u64,
    outcomes: BTreeMap<String, usize>,
    virtual_metric: Option<String>,
    wall: Vec<u64>,
    steps: Vec<u64>,
    frame_age: Vec<u64>,
    virtual_values: Vec<u64>,
}

impl ClassAccumulator {
    fn add(&mut self, row: &Row) {
        self.rows += 1;
        if row.measured { self.measured_rows += 1; }
        if row.completed { self.completed += 1; }
        if row.aborted { self.aborted += 1; }
        if row.failed { self.failed += 1; }
        if row.rejected > 0 { self.rejected_runs += 1; }
        self.rounds_started += row.rounds_started;
        self.rounds_completed += row.rounds_completed;
        self.rounds_aborted += row.rounds_aborted;
        self.effect_rejected += row.effect_rejected;
        self.frame_missing += row.frame_missing;
        self.vision_rejected += row.vision_rejected;
        self.candidate_rejected += row.candidate_rejected;
        self.rejected_events += row.rejected;
        *self.outcomes.entry(row.outcome.clone()).or_insert(0) += 1;
        self.wall.push(row.wall_us);
        self.steps.push(row.steps);
        if let Some(age) = row.frame_age_us { self.frame_age.push(age); }
        if let Some(value) = row.virtual_us {
            self.virtual_values.push(value);
            self.virtual_metric.get_or_insert_with(|| row.virtual_metric.clone());
        }
    }

    fn finish(self) -> ClassSummary {
        let mut metrics = BTreeMap::new();
        metrics.insert("wall_us".into(), quantiles(&self.wall, "microseconds on std::time::Instant", "rows in class"));
        metrics.insert("steps".into(), quantiles(&self.steps, "host step calls (operation count)", "rows in class"));
        metrics.insert("frame_age_us".into(), quantiles(&self.frame_age, "microseconds on host ManualClock", "rows in class with frame_age_us present"));
        let metric_name = self.virtual_metric.as_deref().unwrap_or("none");
        metrics.insert("virtual_us".into(), quantiles(&self.virtual_values, &format!("microseconds on host ManualClock ({metric_name})"), "rows in class with virtual_us present"));
        ClassSummary {
            rows: self.rows,
            measured_rows: self.measured_rows,
            completed: self.completed,
            aborted: self.aborted,
            failed: self.failed,
            rejected_runs: self.rejected_runs,
            rounds_started: self.rounds_started,
            rounds_completed: self.rounds_completed,
            rounds_aborted: self.rounds_aborted,
            effect_rejected: self.effect_rejected,
            frame_missing: self.frame_missing,
            vision_rejected: self.vision_rejected,
            candidate_rejected: self.candidate_rejected,
            rejected_events: self.rejected_events,
            outcomes: self.outcomes,
            virtual_metric: self.virtual_metric,
            metrics,
        }
    }
}

#[derive(Debug, Default)]
struct CaseAccumulator {
    cold: ClassAccumulator,
    warm: ClassAccumulator,
}

/// Incremental summary aggregation. Rows are never retained: each class keeps
/// only small count maps and the per-metric u64 vectors needed for quantiles.
pub struct Aggregator {
    cases: Vec<CaseAccumulator>,
}

impl Aggregator {
    pub fn new() -> Self {
        Self { cases: Case::ALL.iter().map(|_| CaseAccumulator::default()).collect() }
    }

    pub fn add(&mut self, row: &Row) {
        if let Some(index) = Case::ALL.iter().position(|case| case.id() == row.case) {
            match row.class {
                Class::Cold => self.cases[index].cold.add(row),
                Class::Warm => self.cases[index].warm.add(row),
            }
        }
    }

    pub fn finish(self, samples: usize, warmup: usize, wall_elapsed_us: u64) -> Summary {
        let mut cases = Vec::with_capacity(Case::ALL.len());
        let mut totals = Totals::default();
        let mut failed = false;
        let mut failure_reasons = Vec::new();
        for (case, accumulator) in Case::ALL.into_iter().zip(self.cases.into_iter()) {
            let cold = accumulator.cold.finish();
            let warm = accumulator.warm.finish();
            totals.rows += cold.rows + warm.rows;
            totals.cold_rows += cold.rows;
            totals.warm_rows += warm.rows;
            totals.failed += cold.failed + warm.failed;
            totals.completed += cold.completed + warm.completed;
            totals.aborted += cold.aborted + warm.aborted;
            totals.rejected_runs += cold.rejected_runs + warm.rejected_runs;
            totals.rejected_events += cold.rejected_events + warm.rejected_events;
            if cold.failed + warm.failed > 0 {
                failed = true;
                failure_reasons.push(format!("{}: failed={}", case.id(), cold.failed + warm.failed));
            }
            cases.push(CaseSummary { case: case.id().to_owned(), axis: case.axis().to_owned(), cold, warm });
        }
        Summary {
            schema: SUMMARY_SCHEMA.to_owned(),
            samples,
            warmup,
            max_iterations_per_case: MAX_ITERATIONS_PER_CASE,
            max_total_rows: MAX_TOTAL_ROWS,
            total_rows: totals.rows,
            wall_elapsed_us,
            quantile_rule: "nearest-rank: sorted[ceil(p*n)-1], p50=50/100, p95=95/100, p99=99/100, p99.9=999/1000; n is the metric's explicit denominator; failed rows stay in denominators, no filtering or winsorizing".to_owned(),
            clock_source: "host::ManualClock (virtual microseconds); wall_us uses std::time::Instant and is a diagnostic only".to_owned(),
            notes: vec![
                "Every sample constructs a fresh Host, ManualClock and RecordingDevice; model rounds use the real ScriptedTransport, while the three view-publication cases configure no model transport. There is no browser, network, provider or sleep.".to_owned(),
                "cold = the first --warmup iterations of each case in this process (reported separately, not silently dropped); warm = the --samples measured iterations after warmup. Both classes replay the full fresh-Host cold-start scenario.".to_owned(),
                "Rows are streamed one at a time to the JSONL temp file and dropped; the summary aggregates incrementally and keeps only small per-class metric vectors. Hard limits: warmup+samples <= 2000 per case, 11 cases <= 22000 rows (~20 MB raw JSONL at the measured ~922 bytes/row).".to_owned(),
                "This matrix is a deterministic single-step/controllable-clock diagnostic. Host-clock quantiles are fixed boundaries, steps are operation counts and wall_us is offline harness timing, not an online performance promise.".to_owned(),
            ],
            cases,
            totals,
            failed,
            failure_reasons,
        }
    }
}

pub fn summarize(rows: &[Row], samples: usize, warmup: usize) -> Summary {
    let mut aggregator = Aggregator::new();
    let mut wall_elapsed_us = 0u64;
    for row in rows {
        wall_elapsed_us = wall_elapsed_us.saturating_add(row.wall_us);
        aggregator.add(row);
    }
    aggregator.finish(samples, warmup, wall_elapsed_us)
}

fn events(host: &Host) -> Vec<ObsEvent> {
    host.bus().snapshot(0)
}

fn first_event<'a>(events: &'a [ObsEvent], kind: &EventKind) -> Option<&'a ObsEvent> {
    events.iter().find(|event| &event.kind == kind)
}

fn count_event(events: &[ObsEvent], kind: &EventKind) -> u64 {
    events.iter().filter(|event| &event.kind == kind).count() as u64
}

fn fill_events(row: &mut Row, events: &[ObsEvent], handle: Option<Handle>) {
    let fired = events
        .iter()
        .find(|event| event.kind == EventKind::TriggerFired && handle.is_none_or(|h| event.trigger == Some(h)));
    row.trigger_fired_us = fired.map(|event| event.at_us);
    row.trigger_fired_seq = fired.map(|event| event.seq);
    row.opportunity_us = events
        .iter()
        .find(|event| {
            event.kind == EventKind::Other("trigger.tick".to_owned())
                && event.trigger.is_some_and(|t| handle.is_some_and(|h| t == h))
                && event.data["outcome"] == json!("fired")
        })
        .and_then(|event| event.data["opportunity_us"].as_u64())
        .or_else(|| {
            events
                .iter()
                .find(|event| {
                    event.kind == EventKind::Other("round.timeline".to_owned())
                        && handle.is_some_and(|h| event.trigger == Some(h))
                })
                .and_then(|event| event.data["opportunity_us"].as_u64())
        });
    let published = events
        .iter()
        .find(|event| event.kind == EventKind::Other("candidate.published".to_owned()));
    row.candidate_published_us = published.map(|event| event.at_us);
    row.candidate_published_seq = published.map(|event| event.seq);
    row.dispatch_us = first_event(events, &EventKind::EffectDispatched).map(|event| event.at_us);
    row.commit_us = first_event(events, &EventKind::RoundCommitted).map(|event| event.at_us);
    row.abort_us = first_event(events, &EventKind::RoundAborted).map(|event| event.at_us);
    row.reject_us = first_event(events, &EventKind::EffectRejected).map(|event| event.at_us);
    row.rounds_started = count_event(events, &EventKind::RoundStarted);
    row.rounds_completed = count_event(events, &EventKind::RoundFinished);
    row.rounds_aborted = count_event(events, &EventKind::RoundAborted);
    row.effect_rejected = count_event(events, &EventKind::EffectRejected);
    row.frame_missing = count_event(events, &EventKind::FrameMissing);
    row.vision_rejected = events
        .iter()
        .filter(|event| event.kind == EventKind::Other("vision.rejected".to_owned()))
        .count() as u64;
    row.candidate_rejected = events
        .iter()
        .filter(|event| event.kind == EventKind::Other("candidate.rejected".to_owned()))
        .count() as u64;
    row.rejected = row.effect_rejected + row.frame_missing + row.vision_rejected + row.candidate_rejected;
}

fn candidate_item(id: u64, label: &str, x: i32, y: i32, w: u32, h: u32, generation: u64) -> Candidate {
    Candidate {
        object_id: id,
        kind: "button".to_owned(),
        label: label.to_owned(),
        x, y, w, h,
        selected: false,
        generation,
    }
}

fn open_policy(mut config: HostConfig) -> HostConfig {
    for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
        config.security.policy.set(rule, Mode::Off);
    }
    config
}

fn call_step(call_id: &str, name: &str, arguments: &str) -> Step {
    Step::Event(TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    })
}

fn completed_step() -> Step {
    Step::Event(TransportEvent::Completed { usage: None })
}

fn cold_start_host(device: Arc<RecordingDevice>, timeout_ms: u64) -> (Host, Arc<ManualClock>) {
    let mut config = open_policy(HostConfig::default());
    config.clock.start_us = COLD_CLOCK_START_US;
    config.concurrency.slots = 8;
    config.tools.candidates = CandidateFeedConfig { enabled: true, refresh_ms: 20, max_age_ms: 1_000, timeout_ms, roi: None };
    let transport = ScriptedTransport::new(vec![vec![
        call_step("cold-any", "any", r#"{"ids":[1],"count":1}"#),
        completed_step(),
    ]]);
    let clock = Arc::new(ManualClock::new(COLD_CLOCK_START_US));
    let mut deps = HostDeps::new(device);
    deps.model = Some(Arc::new(transport));
    deps.clock = clock.clone();
    (Host::new(config, deps), clock)
}

fn cold_start_trigger() -> TriggerConfig {
    let mut trigger = TriggerConfig::default();
    trigger.source.kind = SourceKind::Periodic;
    trigger.source.first_ms = Some(100);
    trigger.source.period_ms = Some(5_000);
    trigger.target.kind = TargetKind::Llm;
    trigger.inference.protocol = Protocol::Functions;
    trigger.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "Use any ids [1].".to_owned(), ..Default::default() }];
    trigger.input.tools.tail = vec!["any".to_owned(), "track".to_owned()];
    trigger.output.actions = vec!["any".to_owned(), "track".to_owned()];
    trigger.limits.max_fires = Some(1);
    trigger.limits.expires_at_us = Some(u64::MAX / 2);
    trigger.limits.budget.rpm_class = RpmClass::Reserved;
    trigger
}

fn pump_at(host: &mut Host, now: u64, steps: &mut u64, mut done: impl FnMut(&Host) -> bool) -> bool {
    for attempt in 0..MAX_PUMP_STEPS {
        if done(host) {
            return true;
        }
        host.step(now);
        *steps += 1;
        host.poll_device(now);
        if attempt % 8 == 7 {
            std::thread::yield_now();
        }
    }
    done(host)
}

fn step_at(host: &mut Host, now: u64, steps: &mut u64) {
    host.step(now);
    *steps += 1;
    host.poll_device(now);
}


// ---------------------------------------------------------------------------
// Capture fixtures (real RecordingDevice wrapped to script capture replies)
// ---------------------------------------------------------------------------

const NOW: u64 = 10_000_000;
const MS: u64 = 1_000;
const FRAME_NOW: u64 = 1_000_000;

fn small_scene() -> SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport { w: 64, h: 48, dpr: 1.0 };
    info
}

fn scene_800() -> SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport { w: 800, h: 600, dpr: 1.0 };
    info
}

#[derive(Clone, Copy, Debug)]
struct Reported {
    origin_dev: (i32, i32),
    scale: Scale,
    dpr: f64,
    viewport: (u32, u32),
    size: (u32, u32),
}

#[derive(Clone, Copy, Debug)]
struct CapturePlan {
    fixed: Option<Reported>,
    faithful: bool,
    late_from_us: Option<u64>,
    late_started_us: u64,
    hold_late: bool,
}

impl CapturePlan {
    fn fixed(geometry: Reported) -> Self {
        Self { fixed: Some(geometry), faithful: false, late_from_us: None, late_started_us: 0, hold_late: false }
    }
    fn faithful() -> Self {
        Self { fixed: None, faithful: true, late_from_us: None, late_started_us: 0, hold_late: false }
    }
    fn late(mut self, from: u64, started: u64) -> Self {
        self.late_from_us = Some(from);
        self.late_started_us = started;
        self
    }
    fn holding(mut self) -> Self {
        self.hold_late = true;
        self
    }
}

struct ScriptedDevice {
    inner: Arc<RecordingDevice>,
    plan: CapturePlan,
    viewport: (u32, u32),
    dpr: f64,
    requests: Mutex<HashMap<Ticket, adapter::CaptureRequest>>,
    held: Mutex<Vec<DeviceMessage>>,
    released: AtomicBool,
    late_held: AtomicBool,
    sequence: AtomicU64,
}

impl ScriptedDevice {
    fn new(inner: Arc<RecordingDevice>, plan: CapturePlan, info: &SceneInfo) -> Self {
        Self {
            inner,
            plan,
            viewport: (info.viewport.w, info.viewport.h),
            dpr: info.viewport.dpr,
            requests: Mutex::new(HashMap::new()),
            held: Mutex::new(Vec::new()),
            released: AtomicBool::new(false),
            late_held: AtomicBool::new(false),
            sequence: AtomicU64::new(0),
        }
    }
    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
    }
    fn fixed(&self, reported: Reported) -> Option<((u32, u32), Option<ImageGeometry>)> {
        let geometry = ImageGeometry::new(
            Rect { x: 0, y: 0, width: reported.viewport.0, height: reported.viewport.1 },
            reported.origin_dev.0,
            reported.origin_dev.1,
            reported.scale,
            reported.dpr,
            reported.size.0,
            reported.size.1,
            reported.viewport.0,
            reported.viewport.1,
        ).ok();
        Some((reported.size, geometry))
    }
    fn faithful(&self, request: &adapter::CaptureRequest) -> Option<((u32, u32), Option<ImageGeometry>)> {
        let clip = request.roi.unwrap_or(Rect { x: 0, y: 0, width: self.viewport.0, height: self.viewport.1 });
        let k = match request.scale { Scale::Device => self.dpr, Scale::Css => 1.0 };
        let half_up = |value: f64| (value + 0.5).floor();
        let origin = (half_up(f64::from(clip.x) * k) as i32, half_up(f64::from(clip.y) * k) as i32);
        let mut css_width = clip.width;
        let mut css_height = clip.height;
        if k != 1.0 {
            let far_x = (f64::from(clip.x) + f64::from(clip.width)) * k;
            let far_y = (f64::from(clip.y) + f64::from(clip.height)) * k;
            let right = f64::from(clip.x) + f64::from(clip.width);
            let bottom = f64::from(clip.y) + f64::from(clip.height);
            if right < f64::from(self.viewport.0) && f64::from(origin.0) + half_up(f64::from(css_width) * k) < (far_x - 0.5).ceil() {
                css_width += 1;
            }
            if bottom < f64::from(self.viewport.1) && f64::from(origin.1) + half_up(f64::from(css_height) * k) < (far_y - 0.5).ceil() {
                css_height += 1;
            }
        }
        let size = (half_up(f64::from(css_width) * k) as u32, half_up(f64::from(css_height) * k) as u32);
        let geometry = ImageGeometry::new(
            clip, origin.0, origin.1, request.scale, self.dpr, size.0, size.1, self.viewport.0, self.viewport.1,
        ).ok();
        Some((size, geometry))
    }
    fn rewrite(&self, reply: &mut CaptureReply, request: Option<&adapter::CaptureRequest>, late: bool) {
        if late {
            reply.started_us = self.plan.late_started_us;
            reply.finished_us = self.plan.late_started_us;
        }
        let reported = if self.plan.faithful {
            request.and_then(|request| self.faithful(request))
        } else {
            self.plan.fixed.and_then(|reported| self.fixed(reported))
        };
        if let Some((size, geometry)) = reported {
            let sequence = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
            reply.frame = Frame {
                w: size.0,
                h: size.1,
                format: "raw".to_owned(),
                bytes: pixels(size.0, size.1, sequence, reply.started_us),
            };
            reply.geometry = geometry;
        }
    }
}

impl Device for ScriptedDevice {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        let mut requests = self.requests.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ticket = self.inner.send(request.clone(), now_us);
        if let DeviceRequest::Capture(capture) = request {
            requests.insert(ticket, capture);
        }
        drop(requests);
        ticket
    }
    fn poll(&self) -> Vec<DeviceMessage> {
        let mut out = Vec::new();
        if self.released.load(Ordering::SeqCst) {
            out.extend(self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).drain(..));
        }
        for message in self.inner.poll() {
            match message {
                DeviceMessage::Response(mut response) => {
                    if let ResponseBody::Capture(reply) = &mut response.body {
                        let request = self.requests.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&response.ticket);
                        let late = self.plan.late_from_us.is_some_and(|from| response.sent_us >= from);
                        self.rewrite(reply, request.as_ref(), late);
                        let hold_this = self.plan.hold_late && late && !self.late_held.load(Ordering::SeqCst);
                        if hold_this {
                            self.late_held.store(true, Ordering::SeqCst);
                            self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(DeviceMessage::Response(response));
                            continue;
                        }
                    }
                    out.push(DeviceMessage::Response(response));
                }
                other => out.push(other),
            }
        }
        out
    }
    fn cancel(&self, tickets: &[Ticket]) { self.inner.cancel(tickets); }
    fn estop(&self, reason: &str) { self.inner.estop(reason); }
    fn caps(&self) -> Caps { self.inner.caps() }
}

struct HeldDevice {
    inner: Arc<RecordingDevice>,
    hold: AtomicBool,
    held: Mutex<Vec<DeviceMessage>>,
    pass: Mutex<Vec<DeviceMessage>>,
}

impl HeldDevice {
    fn new(inner: Arc<RecordingDevice>) -> Self {
        Self { inner, hold: AtomicBool::new(true), held: Mutex::new(Vec::new()), pass: Mutex::new(Vec::new()) }
    }
    fn held_len(&self) -> usize {
        self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }
    fn release_all(&self) {
        let mut held = self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.pass.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend(held.drain(..));
        self.hold.store(false, Ordering::SeqCst);
    }
}

impl Device for HeldDevice {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        self.inner.send(request, now_us)
    }
    fn poll(&self) -> Vec<DeviceMessage> {
        let mut out = std::mem::take(&mut *self.pass.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let fresh = self.inner.poll();
        if !self.hold.load(Ordering::SeqCst) {
            out.extend(fresh);
            return out;
        }
        let mut keep = Vec::new();
        let mut held = self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for message in fresh {
            match &message {
                DeviceMessage::Response(response) if matches!(response.body, ResponseBody::Capture(_) | ResponseBody::Candidates(_)) => held.push(message),
                _ => keep.push(message),
            }
        }
        drop(held);
        out.extend(keep);
        out
    }
    fn cancel(&self, tickets: &[Ticket]) { self.inner.cancel(tickets); }
    fn estop(&self, reason: &str) { self.inner.estop(reason); }
    fn caps(&self) -> Caps { self.inner.caps() }
}

fn view_capture_reply() -> CaptureReply {
    let (w, h) = (200u32, 150u32);
    let mut rgb = vec![0u8; (w * h * 3) as usize];
    for (i, px) in rgb.chunks_exact_mut(3).enumerate() {
        let x = (i as u32) % w;
        let y = (i as u32) / w;
        px[0] = 8 + (x % 8) as u8;
        px[1] = 16 + (y % 8) as u8;
        px[2] = 24;
    }
    #[cfg(feature = "browser-host")]
    let frame = {
        use jpeg_encoder::{ColorType, Encoder};
        let mut bytes = Vec::new();
        Encoder::new(&mut bytes, 98).encode(&rgb, w as u16, h as u16, ColorType::Rgb).unwrap();
        Frame { w, h, format: "jpeg".to_owned(), bytes }
    };
    #[cfg(not(feature = "browser-host"))]
    let frame = {
        let bytes = rgb.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect();
        Frame { w, h, format: "raw".to_owned(), bytes }
    };
    let roi = Rect { x: 0, y: 0, width: w, height: h };
    CaptureReply {
        frame,
        geometry: Some(ImageGeometry::new(roi, 0, 0, Scale::Css, 1.0, w, h, 800, 600).unwrap()),
        started_us: FRAME_NOW,
        finished_us: FRAME_NOW,
    }
}

fn preroll_trigger(first_ms: u64, period_ms: u64, preroll_ms: u64, fps: f64) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(first_ms);
    config.source.period_ms = Some(period_ms);
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    config.target.kind = TargetKind::Program;
    config.target.program = Some(hyperreactor_kernel::contract::config::ProgramRef {
        id: 17, version: None, function: "predict".to_owned(),
    });
    config.capture.feeds = vec![FeedSpec {
        id: 1,
        window: FeedWindow { preroll_ms: Some(preroll_ms), fps: Some(fps), ..FeedWindow::default() },
        formats: vec!["raw".to_owned()],
        ..FeedSpec::default()
    }];
    config
}

fn model_trigger(first_ms: u64, period_ms: u64, preroll_ms: u64, fps: f64) -> TriggerConfig {
    let mut config = preroll_trigger(first_ms, period_ms, preroll_ms, fps);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    config
}

fn pool_trigger() -> TriggerConfig {
    let mut config = preroll_trigger(11_000, 1_000, 200, 10.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    config
}

fn fixed_64x48() -> Reported {
    Reported { origin_dev: (0, 0), scale: Scale::Device, dpr: 1.0, viewport: (64, 48), size: (64, 48) }
}

fn capture_count(device: &Arc<RecordingDevice>) -> usize {
    device.requests().iter().filter(|(_, request, _)| matches!(request, DeviceRequest::Capture(_))).count()
}

fn world_with_preroll(plan: CapturePlan, trigger: TriggerConfig, steps: &mut u64) -> (Host, Arc<RecordingDevice>, Arc<ScriptedDevice>, Arc<ManualClock>, Handle, u64) {
    let device = Arc::new(RecordingDevice::new(small_scene()));
    device.set_frames(SyntheticFrames::new(64, 48).with_step(0));
    let mut config = HostConfig::default();
    config.clock.start_us = NOW;
    config.tools.enabled = false;
    config.concurrency.slots = 8;
    let scripted = Arc::new(ScriptedDevice::new(device.clone(), plan, &small_scene()));
    let mut deps = HostDeps::new(scripted.clone() as Arc<dyn Device>);
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    deps.model = Some(Arc::new(ScriptedTransport::repeating(vec![Step::Event(TransportEvent::Completed { usage: None })])));
    let mut host = Host::new(config, deps);
    let observed = pump_at(&mut host, NOW, steps, |h| h.scene().observed);
    assert!(observed, "the host observed the scene");
    let handle = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW).expect("a periodic model trigger");
    let due = host.kernel().next_due_us(handle).expect("a due timer");
    (host, device, scripted, clock, handle, due)
}

fn event_reason(events: &[ObsEvent], kind: &EventKind) -> Option<String> {
    first_event(events, kind).and_then(|event| event.data["reason"].as_str().map(str::to_owned))
}

fn frame_age_deadline(clock_start: u64, max_age_ms: u64) -> u64 {
    clock_start.saturating_add(max_age_ms.saturating_mul(1_000))
}

fn run_cold_overdue(case: Case, class: Class, iteration: u64, run: u64) -> Row {
    let started = Instant::now();
    let clock_start = COLD_CLOCK_START_US;
    let mut row = Row::new(case, clock_start, class, iteration, run);
    let snapshot_mode = case == Case::ColdOverdueHoldSnapshot;
    let timeout_ms = if snapshot_mode { 1_000 } else { 200 };
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    device.set_candidate_items(vec![candidate_item(1, "Go", 100, 100, 40, 20, 1)]);
    device.hold_candidates(true);
    let (mut host, clock) = cold_start_host(device.clone(), timeout_ms);
    let handle = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cold_start_trigger()), clock_start)
        .expect("the cold periodic model trigger registers");
    row.due_at = host.kernel().next_due_us(handle);
    let mut steps = 0u64;
    let mut now = clock_start;
    let issued = pump_at(&mut host, now, &mut steps, |_| !device.held_request_tickets().is_empty());
    row.next_wake_us_initial = host.next_wake_us();
    let mut expected = issued;
    let before_release = events(&host);
    expected &= !before_release.iter().any(|event| event.kind == EventKind::TriggerFired);
    expected &= !before_release.iter().any(|event| event.kind == EventKind::RoundStarted);
    expected &= host.tools().candidates().is_none();
    let (release_now, fired_released, held_across) = if snapshot_mode {
        let release_now = clock_start + 25_000;
        now = release_now;
        clock.set(now);
        step_at(&mut host, now, &mut steps);
        let held_across = !events(&host).iter().any(|event| event.kind == EventKind::TriggerFired);
        expected &= held_across;
        for ticket in device.held_request_tickets() {
            expected &= device.answer_request(ticket);
        }
        let fired_released = pump_at(&mut host, now, &mut steps, |h| {
            h.bus().snapshot(0).iter().any(|event| event.kind == EventKind::EffectApplied || event.kind == EventKind::RoundFinished || event.kind == EventKind::RoundAborted)
                && h.llm_rounds().is_empty()
                && h.rounds().is_empty()
        });
        (release_now, fired_released, held_across)
    } else {
        let mut fired_at = None;
        for _ in 0..2_000 {
            let now_wake = host.next_wake_us();
            match now_wake {
                Some(at) if at > now => {
                    now = at;
                    clock.set(now);
                    step_at(&mut host, now, &mut steps);
                }
                _ => {
                    step_at(&mut host, now, &mut steps);
                }
            }
            if let Some(event) = events(&host).into_iter().find(|event| event.kind == EventKind::TriggerFired && event.trigger == Some(handle)) {
                fired_at = Some(event.at_us);
                break;
            }
        }
        let fired_released = fired_at.is_some();
        let _ = pump_at(&mut host, now, &mut steps, |h| {
            (h.bus().snapshot(0).iter().any(|event| event.kind == EventKind::RoundFinished || event.kind == EventKind::RoundAborted || event.kind == EventKind::EffectRejected))
                && h.llm_rounds().is_empty()
                && h.rounds().is_empty()
        });
        (now, fired_released, true)
    };
    let _ = held_across;
    let all_events = events(&host);
    fill_events(&mut row, &all_events, Some(handle));
    let candidate_stats = host.candidate_stats().clone();
    row.observations = candidate_stats.published;
    row.capture_start_us = None;
    row.capture_end_us = None;
    row.frame_age_us = None;
    row.virtual_metric = "hold_us".to_owned();
    row.virtual_us = row.trigger_fired_us.map(|at| at.saturating_sub(clock_start));
    let fired_events: Vec<_> = all_events
        .iter()
        .filter(|event| event.kind == EventKind::TriggerFired && event.trigger == Some(handle))
        .collect();
    let publish = first_event(&all_events, &EventKind::Other("candidate.published".to_owned()));
    let fired = fired_events.first().copied();
    let applied = count_event(&all_events, &EventKind::EffectApplied);
    let periodic_rounds = all_events
        .iter()
        .filter(|event| event.kind == EventKind::RoundStarted && event.trigger == Some(handle))
        .count();
    if snapshot_mode {
        expected &= candidate_stats.published == 1;
        expected &= candidate_stats.rejected == 0;
        expected &= publish.zip(fired).is_some_and(|(publish, fired)| publish.seq < fired.seq);
        expected &= fired.is_some_and(|event| event.at_us == release_now);
        expected &= fired_events.len() == 1;
        expected &= applied == 1;
        expected &= row.rounds_aborted == 0;
        expected &= row.effect_rejected == 0;
        expected &= device.acts().len() == 1;
        expected &= device.acts().first().is_some_and(|act| act.op == adapter::ActOp::Click);
        expected &= device.acts().first().and_then(|act| act.at).is_some_and(|at| (at.x, at.y) == (120.0, 110.0));
        row.outcome = if expected { "snapshot_published_then_fired_click_applied" } else { "unexpected" }.to_owned();
        row.completed = expected;
        row.reason = None;
    } else {
        expected &= candidate_stats.published == 0;
        expected &= fired.is_some_and(|event| event.at_us >= clock_start + timeout_ms * 1_000);
        expected &= fired_events.len() <= 1;
        expected &= periodic_rounds <= 1;
        expected &= row.due_at == Some(100_000);
        row.outcome = if expected { "bounded_hold_released_without_snapshot" } else { "unexpected" }.to_owned();
        row.completed = expected;
        row.reason = Some("no candidate snapshot published before tools.candidates.timeout_ms".to_owned());
    }
    row.aborted = row.rounds_aborted > 0;
    row.steps = steps;
    row.failed = !expected;
    if !snapshot_mode {
        row.reason = event_reason(&all_events, &EventKind::EffectRejected)
            .or_else(|| Some("no candidate snapshot published before tools.candidates.timeout_ms".to_owned()));
    }
    let _ = fired_released;
    host.shutdown();
    drop(host);
    row.wall_us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
    row
}



// The remedial capture can succeed even when the due round failed for a
// different reason. Check the round independently of the frame receipts.
pub(crate) fn due_observation_abort(events: &[ObsEvent], handle: Handle, due: u64) -> bool {
    let mut rounds = events.iter().filter(|e| {
        matches!(e.kind, EventKind::RoundStarted | EventKind::RoundFinished | EventKind::RoundAborted)
    });
    let Some(start) = rounds.next() else { return false };
    let Some(abort) = rounds.next() else { return false };
    let Some(reason) = abort.data["reason"].as_str() else { return false };
    let kind = reason.split_once(" {").map_or(reason, |(kind, _)| kind);
    rounds.next().is_none()
        && start.kind == EventKind::RoundStarted
        && abort.kind == EventKind::RoundAborted
        && start.trigger == Some(handle)
        && abort.trigger == Some(handle)
        && start.round.is_some()
        && abort.round == start.round
        && start.at_us == due
        && abort.at_us == due
        && kind == "input assembly failed: NoObservation"
}

fn run_preroll_capture(case: Case, class: Class, iteration: u64, run: u64) -> Row {
    let started = Instant::now();
    let mut row = Row::new(case, NOW, class, iteration, run);
    let mut steps = 0u64;
    let due_expected = NOW + 1_000 * MS;
    let plan = CapturePlan::fixed(fixed_64x48())
        .late(due_expected - 60 * MS, due_expected + 5 * MS)
        .holding();
    let (mut host, device, scripted, clock, handle, due) = world_with_preroll(
        plan,
        model_trigger(11_000, 1_000, 400, 5.0),
        &mut steps,
    );
    row.due_at = Some(due);
    row.next_wake_us_initial = host.next_wake_us();
    let mut now = NOW;
    while now < due_expected + 20 * MS {
        now = (now + 10 * MS).min(due_expected + 20 * MS);
        clock.set(now);
        step_at(&mut host, now, &mut steps);
    }
    let late_held_before = scripted.late_held.load(Ordering::SeqCst);
    let stopped = if case == Case::LateCaptureNoRecaptureStopped {
        let stopped = host.kernel_mut().stop_firing(handle);
        stopped && host.kernel().next_due_us(handle).is_none()
    } else {
        true
    };
    scripted.release();
    let mut block = None;
    for _ in 0..400 {
        now += 10 * MS;
        clock.set(now);
        step_at(&mut host, now, &mut steps);
        if let Some(found) = host.preroll().prepared().iter().find(|block| block.deadline_us == due).cloned() {
            block = Some(found);
            break;
        }
    }
    let all_events = events(&host);
    fill_events(&mut row, &all_events, Some(handle));
    let timeline: Vec<_> = host.preroll().timeline().frames().cloned().collect();
    let captures = capture_count(&device);
    let late_events: Vec<_> = all_events
        .iter()
        .filter(|event| event.kind == EventKind::FrameMissing && event.data["reason"] == json!("capture started after the deadline"))
        .collect();
    let late_instant = late_events.first().and_then(|event| event.data["instant_us"].as_u64());
    row.capture_start_us = late_events.first().and_then(|event| event.data["started_us"].as_u64());
    row.capture_end_us = late_events.first().and_then(|event| event.data["captured_us"].as_u64());
    row.observations = timeline.len() as u64;
    row.virtual_metric = "capture_start_late_us".to_owned();
    row.virtual_us = row.capture_start_us.zip(Some(due)).map(|(late, due)| late.saturating_sub(due));
    let mut expected = due == due_expected && due == row.due_at.unwrap_or(u64::MAX) && late_held_before && stopped;
    expected &= row.capture_start_us == Some(due + 5 * MS);
    expected &= late_instant == Some(due);
    expected &= due_observation_abort(&all_events, handle, due);
    if case == Case::CaptureStartedAfterDeadline {
        expected &= captures == 4;
        expected &= row.observations == 4;
        if let Some(block) = &block {
            expected &= block.frames.len() == 2 && block.missing.len() == 1;
            expected &= block.missing.first().is_some_and(|(_, reason)| reason == "LateCapture");
            expected &= !block.missing.iter().any(|(_, reason)| reason == "Gap");
            expected &= block.frames.iter().all(|id| timeline.iter().find(|frame| frame.id == *id).is_some_and(|frame| frame.captured_us <= due));
            expected &= timeline.iter().filter(|frame| frame.captured_us > due).count() == 2;
            row.frame_age_us = block.frame_times_us.last().map(|at| due.saturating_sub(*at));
        } else {
            expected = false;
        }
        expected &= late_events.len() == 2;
        expected &= late_events.first().and_then(|event| event.data["remedy"].as_str()) == Some("captured again for the deadline");
        expected &= late_events.get(1).and_then(|event| event.data["remedy"].as_str()) == Some("kept for the next round");
        row.outcome = if expected { "late_capture_recaptured_next_round_kept" } else { "unexpected" }.to_owned();
        row.reason = late_events.first().and_then(|event| event.data["reason"].as_str()).map(str::to_owned);
        row.completed = expected;
    } else {
        expected &= captures == 3;
        let not_recaptured = all_events.iter().any(|event| {
            event.kind == EventKind::FrameMissing
                && event.data["reason"] == json!("the late instant was not captured again")
                && event.data["remedy"] == json!("kept for the next round")
        });
        expected &= not_recaptured;
        if let Some(block) = &block {
            expected &= block.missing.len() == 1;
            expected &= block.missing.first().is_some_and(|(_, reason)| reason == "LateCapture");
            row.frame_age_us = block.frame_times_us.last().map(|at| due.saturating_sub(*at));
        } else {
            expected = false;
        }
        row.outcome = if expected { "late_capture_not_recaptured_trigger_stopped" } else { "unexpected" }.to_owned();
        row.reason = Some("the late instant was not captured again".to_owned());
        row.completed = expected;
    }
    row.aborted = row.rounds_aborted > 0;
    row.steps = steps;
    row.failed = !expected;
    host.shutdown();
    drop(host);
    row.wall_us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
    row
}

fn run_late_reply_same_tick(class: Class, iteration: u64, run: u64) -> Row {
    let started = Instant::now();
    let case = Case::CaptureReplyLateSameTick;
    let mut row = Row::new(case, NOW, class, iteration, run);
    let mut steps = 0u64;
    let due_expected = NOW + 1_000 * MS;
    let late_captured = due_expected + 1;
    let plan = CapturePlan::faithful()
        .late(due_expected - 60 * MS, late_captured)
        .holding();
    let (mut host, device, scripted, clock, handle, due) =
        world_with_preroll(plan, pool_trigger(), &mut steps);
    row.due_at = Some(due);
    row.next_wake_us_initial = host.next_wake_us();
    let mut now = NOW;
    while now + 50 * MS < due_expected {
        now += 10 * MS;
        clock.set(now);
        step_at(&mut host, now, &mut steps);
    }
    let before_release = events(&host);
    let mut expected = due == due_expected;
    expected &= capture_count(&device) == 3;
    if !scripted.late_held.load(Ordering::SeqCst) {
        for _ in 0..16 {
            host.poll_device(now);
            if scripted.late_held.load(Ordering::SeqCst) { break; }
        }
    }
    expected &= scripted.late_held.load(Ordering::SeqCst);
    expected &= !before_release.iter().any(|event| event.kind == EventKind::TriggerFired);
    let overdue = due_expected + 235_042;
    now = overdue;
    clock.set(now);
    scripted.release();
    for _ in 0..64 {
        host.poll_device(overdue);
        if latter_frame_at(&host, overdue) { break; }
        std::thread::yield_now();
    }
    let frame_at_overdue = latter_frame_at(&host, overdue);
    pump_at(&mut host, overdue, &mut steps, |h| {
        h.bus().snapshot(0).iter().any(|event| event.kind == EventKind::RoundAborted)
            && h.llm_rounds().is_empty()
            && h.rounds().is_empty()
    });
    let all_events = events(&host);
    fill_events(&mut row, &all_events, Some(handle));
    let late_events: Vec<_> = all_events
        .iter()
        .filter(|event| event.kind == EventKind::FrameMissing && event.data["reason"] == json!("capture started after the deadline"))
        .collect();
    row.capture_start_us = late_events.first().and_then(|event| event.data["started_us"].as_u64());
    row.capture_end_us = late_events.first().and_then(|event| event.data["captured_us"].as_u64());
    row.observations = all_events.iter().filter(|event| event.kind == EventKind::FrameCaptured).count() as u64;
    row.virtual_metric = "abort_after_due_us".to_owned();
    row.virtual_us = row.abort_us.map(|at| at.saturating_sub(due_expected));
    let aborted: Vec<_> = all_events.iter().filter(|event| event.kind == EventKind::RoundAborted).collect();
    let abort_reason = aborted.first().and_then(|event| event.data["reason"].as_str()).map(str::to_owned);
    expected &= frame_at_overdue;
    expected &= aborted.len() == 1;
    expected &= abort_reason.as_deref().is_some_and(|reason| reason.contains("input assembly failed: NoObservation"));
    expected &= !all_events.iter().any(|event| event.kind == EventKind::RoundAssembled);
    expected &= !all_events.iter().any(|event| event.kind == EventKind::FrameSelected);
    expected &= late_events.iter().any(|event| event.at_us == overdue);
    expected &= host.image_url_calls() == 0;
    expected &= host.preroll().submitted() == 0;
    row.reason = abort_reason;
    row.outcome = if expected { "round_aborted_no_observation" } else { "unexpected" }.to_owned();
    row.completed = false;
    row.aborted = row.rounds_aborted > 0;
    row.steps = steps;
    row.failed = !expected;
    host.shutdown();
    drop(host);
    row.wall_us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
    row
}

fn latter_frame_at(host: &Host, at: u64) -> bool {
    host.bus().snapshot(0).iter().any(|event| event.kind == EventKind::FrameCaptured && event.at_us == at)
}

fn run_publication_age(case: Case, class: Class, iteration: u64, run: u64) -> Row {
    let started = Instant::now();
    let mut row = Row::new(case, FRAME_NOW, class, iteration, run);
    let mut steps = 0u64;
    let (max_age_ms, entry_now, publication_now, expected_age, accepted) = match case {
        Case::PublishAgeBelow => (500u64, FRAME_NOW + 100_000, FRAME_NOW + 499_999, 499_999u64, true),
        Case::PublishAgeEqual => (500, FRAME_NOW + 100_000, FRAME_NOW + 500_000, 500_000, true),
        Case::PublishAgeAbove => (300, FRAME_NOW + 100_000, FRAME_NOW + 300_001, 300_001, false),
        _ => unreachable!("publication case"),
    };
    let inner = Arc::new(RecordingDevice::new(scene_800()));
    inner.script_capture(view_capture_reply());
    let wrapped = Arc::new(HeldDevice::new(inner));
    let mut config = HostConfig::default();
    config.clock.start_us = FRAME_NOW;
    config.concurrency.slots = 8;
    config.tools.candidates.enabled = false;
    config.tools.vision = VisionConfig {
        enabled: true,
        refresh_ms: 100,
        timeout_ms: 2_000,
        max_age_ms,
        roi: Some(CandidateRoi { x: 0, y: 0, width: 200, height: 150 }),
        tracks: Vec::new(),
    };
    let clock = Arc::new(ManualClock::new(FRAME_NOW));
    let mut deps = HostDeps::new(wrapped.clone());
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);
    let requested = pump_at(&mut host, FRAME_NOW, &mut steps, |_| wrapped.held_len() > 0);
    let mut expected = requested;
    row.due_at = Some(frame_age_deadline(FRAME_NOW, max_age_ms));
    row.capture_start_us = Some(FRAME_NOW);
    row.capture_end_us = Some(FRAME_NOW);
    clock.set(publication_now);
    wrapped.release_all();
    for _ in 0..64 {
        host.poll_device(entry_now);
        if host.vision_stats().answers > 0 { break; }
        std::thread::yield_now();
    }
    let stats = host.vision_stats().clone();
    let all_events = events(&host);
    fill_events(&mut row, &all_events, None);
    row.observations = stats.published;
    row.virtual_metric = "frame_age_us".to_owned();
    row.virtual_us = Some(expected_age);
    row.frame_age_us = Some(expected_age);
    let published_event = all_events.iter().find(|event| event.kind == EventKind::Other("vision.frame".to_owned()));
    let rejected_event = all_events.iter().find(|event| event.kind == EventKind::Other("vision.rejected".to_owned()));
    expected &= stats.answers == 1;
    expected &= stats.last_request_us == Some(FRAME_NOW);
    if accepted {
        expected &= stats.published == 1 && stats.rejected == 0;
        expected &= stats.last_frame_age_us == Some(expected_age);
        expected &= published_event.is_some_and(|event| event.data["age_us"] == json!(expected_age) && event.data["captured_us"] == json!(FRAME_NOW));
        expected &= rejected_event.is_none();
        row.observation_us = published_event.map(|event| event.at_us);
        row.outcome = if expected { "published" } else { "unexpected" }.to_owned();
        row.reason = None;
        row.completed = expected;
    } else {
        expected &= stats.published == 0 && stats.rejected == 1;
        expected &= stats.last_reject_code == Some("frame_expired");
        expected &= stats.last_frame_age_us.is_none();
        expected &= stats.last_reject.as_deref().is_some_and(|why| why.contains("300001 us old"));
        expected &= published_event.is_none();
        expected &= rejected_event.is_some_and(|event| event.data["code"] == json!("frame_expired"));
        row.observation_us = rejected_event.map(|event| event.at_us);
        row.reject_us = rejected_event.map(|event| event.at_us);
        row.outcome = if expected { "rejected_frame_expired" } else { "unexpected" }.to_owned();
        row.reason = Some("frame_expired".to_owned());
        row.completed = false;
    }
    row.rejected = row.vision_rejected;
    row.aborted = row.rounds_aborted > 0;
    row.steps = steps;
    row.failed = !expected;
    host.shutdown();
    drop(host);
    row.wall_us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
    row
}

fn dispatch_trigger(channel: &str, limit_ms: u64) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: channel.to_owned() });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![
        BlockSpec { kind: BlockKind::Text, text: "look at the screen".to_owned(), ..Default::default() },
        BlockSpec { kind: BlockKind::Image, source: Some("feed:0".to_owned()), max_age_ms: Some(limit_ms), ..Default::default() },
    ];
    config.input.tools.tail = vec!["click".to_owned()];
    config.output.actions = vec!["click".to_owned()];
    config.capture.feeds = vec![FeedSpec {
        id: 0,
        window: FeedWindow { latest: Some(LatestWindow::default()), ..Default::default() },
        ..Default::default()
    }];
    config.validity.max_age_ms = Some(500);
    config.limits.max_fires = Some(1);
    config.limits.expires_at_us = Some(1_000_000_000);
    config.context.follow = false;
    config
}

#[derive(Default)]
struct GateState {
    open: Mutex<bool>,
    ready: Condvar,
}

impl GateState {
    fn open(&self) {
        *self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.ready.notify_all();
    }
    fn wait_open(&self) {
        let mut open = self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*open {
            open = self.ready.wait(open).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

/// Wraps the real `ScriptedTransport` and holds its events until the runner
/// opens the gate at the chosen virtual instant. This removes the wall-clock
/// thread race so the final-dispatch freshness check is exercised at
/// `action_at`, not whenever the scripted thread happened to deliver.
#[derive(Clone)]
struct GatedTransport {
    inner: ScriptedTransport,
    gate: Arc<GateState>,
}

impl GatedTransport {
    fn new(inner: ScriptedTransport) -> Self {
        Self { inner, gate: Arc::new(GateState::default()) }
    }
    fn open(&self) {
        self.gate.open();
    }
    fn requests_len(&self) -> usize {
        self.inner.requests().len()
    }
}

impl ModelTransport for GatedTransport {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        let (inner_sink, rx, _, _) = EventSink::new(|| {});
        self.inner.stream_into(req, cancel, inner_sink);
        let gate = self.gate.clone();
        std::thread::spawn(move || {
            for event in rx {
                gate.wait_open();
                if !sink.send(event) {
                    break;
                }
            }
        });
    }
    fn sends_tools(&self, provider: &str, model: &str) -> Option<bool> {
        self.inner.sends_tools(provider, model)
    }
}

fn run_dispatch_age(case: Case, class: Class, iteration: u64, run: u64) -> Row {
    let started = Instant::now();
    let mut row = Row::new(case, FRAME_NOW, class, iteration, run);
    let mut steps = 0u64;
    let limit_ms = 400u64;
    let age_us = match case {
        Case::DispatchAgeBelow => 399_999u64,
        Case::DispatchAgeEqual => 400_000,
        Case::DispatchAgeAbove => 400_001,
        _ => unreachable!("dispatch case"),
    };
    let fresh = case == Case::DispatchAgeBelow;
    let t0 = FRAME_NOW + 200_000;
    let channel = "frame-age";
    let channel_down = channel.to_owned();
    let mut config = open_policy(HostConfig::default());
    config.clock.start_us = FRAME_NOW;
    config.concurrency.slots = 8;
    let device = Arc::new(RecordingDevice::new(scene_800()));
    let transport = GatedTransport::new(ScriptedTransport::new(vec![vec![
        call_step("c1", "click", r#"{"x":1,"y":2}"#),
        completed_step(),
    ]]));
    let clock = Arc::new(ManualClock::new(FRAME_NOW));
    let mut deps = HostDeps::new(device.clone());
    deps.model = Some(Arc::new(transport.clone()));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);
    let observed = pump_at(&mut host, FRAME_NOW, &mut steps, |h| h.scene().observed);
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(dispatch_trigger(channel, limit_ms)), FRAME_NOW)
        .expect("the frame-age trigger registers");
    let generation = host.scene().generation;
    host.staged_for_mut(handle)
        .expect("live trigger")
        .install(PreparedBlock {
            feed: capture_feed_key(0),
            sample: PreparedSample::Images(vec![PreparedImage {
                url: "data:image/jpeg;base64,VElGQS1F".to_owned(),
                width: 8,
                height: 8,
                pinned: false,
                captured_us: t0,
                annotations: Vec::new(),
            }]),
            prepared_us: t0,
            generation,
        });
    row.due_at = Some(t0);
    let mut expected = observed;
    clock.set(t0);
    let started_turns = host.deliver(Event::ExternalChannel { channel: channel_down }, t0);
    expected &= started_turns == 1;
    let action_at = t0 + age_us;
    clock.set(action_at);
    transport.open();
    pump_at(&mut host, action_at, &mut steps, |h| {
        let snapshot = h.bus().snapshot(0);
        snapshot.iter().any(|event| event.trigger == Some(handle) && event.kind == EventKind::Other("round.timeline".to_owned()))
            && h.llm_rounds().is_empty()
    });
    let all_events = events(&host);
    fill_events(&mut row, &all_events, Some(handle));
    let line = all_events.iter().find(|event| event.kind == EventKind::Other("round.timeline".to_owned()) && event.trigger == Some(handle));
    let evidence_us = line.and_then(|event| event.data["evidence_us"].as_u64());
    let evidence_deadline_us = line.and_then(|event| event.data["evidence_deadline_us"].as_u64());
    let opportunity = line.and_then(|event| event.data["opportunity_us"].as_u64());
    let dispatched: Vec<_> = all_events.iter().filter(|event| event.trigger == Some(handle) && event.kind == EventKind::EffectDispatched).collect();
    let applied: Vec<_> = all_events.iter().filter(|event| event.trigger == Some(handle) && event.kind == EventKind::EffectApplied).collect();
    let rejected: Vec<_> = all_events.iter().filter(|event| event.trigger == Some(handle) && event.kind == EventKind::EffectRejected).collect();
    let gate_event = dispatched.first().or_else(|| rejected.first()).copied();
    let actual_age = gate_event.and_then(|event| evidence_us.map(|evidence| event.at_us.saturating_sub(evidence)));
    row.frame_age_us = actual_age;
    row.observations = u64::from(evidence_us.is_some());
    row.virtual_metric = "frame_age_us".to_owned();
    row.virtual_us = actual_age;
    let acts = device.acts();
    expected &= opportunity == Some(t0);
    expected &= evidence_us == Some(t0);
    expected &= evidence_deadline_us == Some(t0 + limit_ms * 1_000);
    expected &= gate_event.is_some_and(|event| event.at_us == action_at);
    expected &= actual_age == Some(age_us);
    expected &= transport.requests_len() == 1;
    if fresh {
        expected &= dispatched.len() == 1 && applied.len() == 1 && rejected.is_empty();
        expected &= acts.iter().any(|act| act.op == adapter::ActOp::Click);
        expected &= line.is_some_and(|event| event.data["stale_actions"] == json!(0));
        expected &= line.is_some_and(|event| event.data["opportunity_ttfa_us"] == json!(age_us));
        row.outcome = if expected { "dispatched_applied" } else { "unexpected" }.to_owned();
        row.reason = None;
        row.completed = expected;
    } else {
        expected &= dispatched.is_empty() && applied.is_empty() && rejected.len() == 1;
        let reason = rejected.first().and_then(|event| event.data["reason"].as_str());
        expected &= reason == Some("stale before dispatch: the effect missed its freshness window");
        expected &= acts.is_empty();
        expected &= line.is_some_and(|event| event.data["stale_actions"] == json!(1));
        expected &= line.is_some_and(|event| event.data.get("opportunity_ttfa_us").is_none());
        expected &= host.kernel().stale_effects() >= 1;
        row.outcome = if expected { "rejected_stale_before_dispatch" } else { "unexpected" }.to_owned();
        row.reason = reason.map(str::to_owned);
        row.completed = false;
    }
    row.observation_us = None;
    row.aborted = row.rounds_aborted > 0;
    row.steps = steps;
    row.failed = !expected;
    host.shutdown();
    drop(host);
    row.wall_us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
    row
}

pub fn run_case(case: Case, class: Class, iteration: u64, run: u64) -> Row {
    match case {
        Case::ColdOverdueHoldSnapshot | Case::ColdOverdueTimeoutNoSnapshot => {
            run_cold_overdue(case, class, iteration, run)
        }
        Case::CaptureStartedAfterDeadline | Case::LateCaptureNoRecaptureStopped => {
            run_preroll_capture(case, class, iteration, run)
        }
        Case::CaptureReplyLateSameTick => run_late_reply_same_tick(class, iteration, run),
        Case::DispatchAgeBelow | Case::DispatchAgeEqual | Case::DispatchAgeAbove => {
            run_dispatch_age(case, class, iteration, run)
        }
        Case::PublishAgeBelow | Case::PublishAgeEqual | Case::PublishAgeAbove => {
            run_publication_age(case, class, iteration, run)
        }
    }
}


#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliError {
    pub code: i32,
    pub message: String,
}

fn runtime_error(message: String) -> CliError {
    CliError { code: 1, message }
}

/// Run the CLI: validate arguments and preflight outputs (exit 2 on failure),
/// stream rows to the JSONL temp file while aggregating the summary, write the
/// summary temp file, and atomically rename both outputs. Row-expectation or
/// runtime output failures return exit code 1; existing targets and temp-file
/// cleanup are preserved by `PreparedOutput`.
pub fn run_cli(args: &[String]) -> Result<(), CliError> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{}", usage());
        return Ok(());
    }
    let options = parse_args(args).map_err(|message| CliError { code: 2, message })?;
    let (mut jsonl, mut summary) = prepare_outputs(&options).map_err(|message| CliError { code: 2, message })?;
    let total_wall = Instant::now();
    let mut aggregator = Aggregator::new();
    let mut jsonl_writer: Option<BufWriter<File>> = match jsonl.as_ref() {
        Some(output) => Some(BufWriter::new(output.open_temp().map_err(runtime_error)?)),
        None => None,
    };
    let total_iterations = options.warmup + options.samples;
    for case in Case::ALL {
        for iteration in 0..total_iterations {
            let (class, run) = if iteration < options.warmup {
                (Class::Cold, iteration)
            } else {
                (Class::Warm, iteration - options.warmup)
            };
            let row = run_case(case, class, iteration as u64, run as u64);
            aggregator.add(&row);
            if let Some(writer) = jsonl_writer.as_mut() {
                serde_json::to_writer(&mut *writer, &row)
                    .map_err(|error| runtime_error(format!("cannot serialize JSONL row: {error}")))?;
                writer
                    .write_all(b"\n")
                    .map_err(|error| runtime_error(format!("cannot write JSONL output: {error}")))?;
            }
        }
    }
    if let Some(mut writer) = jsonl_writer {
        writer
            .flush()
            .map_err(|error| runtime_error(format!("cannot flush JSONL output: {error}")))?;
        let file = writer
            .into_inner()
            .map_err(|error| runtime_error(format!("cannot flush JSONL output: {}", error.error())))?;
        file.sync_all()
            .map_err(|error| runtime_error(format!("cannot sync JSONL output: {error}")))?;
    }
    let summary_json = aggregator.finish(
        options.samples,
        options.warmup,
        total_wall.elapsed().as_micros().min(u64::MAX as u128) as u64,
    );
    let summary_text = serde_json::to_string_pretty(&summary_json)
        .map_err(|error| runtime_error(format!("cannot serialize summary: {error}")))?;
    let summary_bytes = format!("{summary_text}\n");
    if let Some(output) = summary.as_ref() {
        output.write_temp(summary_bytes.as_bytes()).map_err(runtime_error)?;
    }
    if let Some(output) = jsonl.take() {
        output.commit().map_err(runtime_error)?;
    }
    if let Some(output) = summary.take() {
        output.commit().map_err(runtime_error)?;
    }
    if options.summary.is_none() {
        print!("{summary_bytes}");
    }
    if summary_json.failed {
        return Err(CliError {
            code: 1,
            message: format!("matrix expectations failed: {:?}", summary_json.failure_reasons),
        });
    }
    Ok(())
}

#[allow(dead_code)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(error) = run_cli(&args) {
        eprintln!("cold_start_matrix: {}", error.message);
        if error.code == 2 {
            eprintln!("{}", usage());
        }
        std::process::exit(error.code);
    }
}
