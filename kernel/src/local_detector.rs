//! Independent local object-detector bridge (stage 2): a thin Rust transport
//! around tools/local_detector/detector_worker.py (and its deterministic fake).
//!
//! This module is deliberately separate from the Host, Trigger configuration,
//! ProgramCtx and the local OCR operator. It spawns one Python child that speaks
//! newline-delimited JSON over stdin/stdout and exposes a single-in-flight
//! typed request/response API:
//!
//!   DetectorConfig -> DetectorWorker::spawn -> DetectorWorker::detect
//!
//! What the bridge enforces on every path:
//! * The child environment is rebuilt from a small runtime/CUDA/torch allowlist
//!   after Command::env_clear; Python import hooks, API keys, tokens and proxies
//!   from the host are never inherited. PYTHONIOENCODING/PYTHONUTF8 are fixed.
//! * Startup reads a bounded ready line under a deadline and validates the
//!   protocol, engine, CUDA device, numeric torch/cuda versions, pinned model
//!   SHA-256/size/filename/license, class count, thresholds, VRAM budget and
//!   warmup. A typed startup_error keeps the engine code, message, details and
//!   exit code. Any failure kills and reaps the child.
//! * detect validates the request before encoding anything, returns Expired
//!   before dispatch when now_ms >= expires_at_ms (half-open), then writes the
//!   request through a dedicated writer thread and reads the response through a
//!   bounded fill_buf reader while polling cancel and one shared deadline.
//!   A stalled write, a hanging response, cancellation, an over-limit line, a
//!   protocol violation or a worker-reported refusal poisons this instance and
//!   kills/reaps the child. There is no automatic retry or respawn.
//! * A successful response must echo request_id/generation/expires_at_ms and
//!   width/height, carry finite confidence values in [0, 1] that are
//!   non-increasing (ties allowed), at most max_objects entries, canonical
//!   COCO labels/label ids (never background or N/A, never a case variant or a
//!   mismatched pair) and finite xyxy boxes that satisfy
//!   0 <= x1 < x2 <= width and 0 <= y1 < y2 <= height. Unknown top-level or
//!   per-object fields are rejected; extra diagnostic fields inside memory /
//!   vram / warmup are ignored.
//! * Objects that arrive validly but at or after expires_at_ms are discarded:
//!   the outcome is Expired with no objects. The worker stays usable after an
//!   Expired outcome (pre-dispatch or worker-reported); only errors poison it.
//! * Drop sends shutdown, waits a bounded grace period, then kills and reaps.
//!
//! The Python worker is not a sandbox. It runs with the user's rights, can read
//! files this user can read and trusts its interpreter/site-packages and the
//! explicit --weights path. This bridge only narrows accidental environment
//! inheritance and bounds the wire; it is not an OS isolation layer.

use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Protocol version spoken by tools/local_detector/detector_worker.py.
pub const DETECTOR_PROTOCOL: u32 = 1;
/// The only engine identity this bridge accepts in a ready line.
pub const DETECTOR_ENGINE: &str = "ssdlite320_mobilenet_v3_large_coco_v1";
/// Pinned torchvision SSDLite320 MobileNetV3-Large COCO_V1 checkpoint identity.
pub const MODEL_FILENAME: &str = "ssdlite320_mobilenet_v3_large_coco-a79551df.pth";
pub const MODEL_SHA256: &str = "a79551df90c79834bcd3bb3845ef9d966b5449a3a9b2833ae8404778ca5d65d2";
pub const MODEL_BYTES: u64 = 14_069_355;
pub const MODEL_LICENSE: &str = "BSD-3-Clause";
pub const CLASSES_COUNT: usize = 80;
pub const MAX_DIM: u32 = 4096;
pub const MAX_OBJECTS_LIMIT: usize = 256;
pub const MAX_FRAME_BYTES_LIMIT: usize = (MAX_DIM as usize) * (MAX_DIM as usize) * 4;
pub const DEFAULT_VRAM_BUDGET_MIB: u64 = 512;
pub const DEFAULT_MIN_CONFIDENCE: f64 = 0.30;
pub const DEFAULT_MAX_OBJECTS: usize = 32;
pub const DEFAULT_MAX_FRAME_BYTES: usize = 24 * 1024 * 1024;
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 60_000;
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 30_000;

const MAX_U63: u64 = (1u64 << 63) - 1;
const MAX_REQUEST_ID_LEN: usize = 64;
const MAX_LABEL_CHARS: usize = 64;
const MAX_ERROR_CODE_CHARS: usize = 96;
const MAX_ERROR_MESSAGE_CHARS: usize = 512;
const MESSAGE_DISPLAY_LIMIT: usize = 1024;
const STDERR_TAIL_LINES: usize = 20;
const STDERR_LINE_CHARS: usize = 240;
const SHUTDOWN_GRACE_MS: u64 = 500;
const BUDGET_EPS_MIB: f64 = 0.05;
/// Capacity of the stdout reader -> detect event queue. One queued event plus
/// at most one line the reader is blocked trying to enqueue bounds bridge
/// memory to O(max_response_bytes) even against an endless valid-line flood.
const READ_QUEUE_CAPACITY: usize = 1;
/// Base64 encoder chunk count between cancellation polls (4096 chunks = 12 KiB
/// of input), so a cancel request is observed during a large-frame encode.
const ENCODING_CANCEL_STRIDE_CHUNKS: usize = 4096;

/// Pinned torchvision COCO label table: 91 slots = 1 background + 80 object
/// classes + 10 N/A padding slots. label_id is torchvision's original slot id.
pub const COCO_CATEGORIES: [&str; 91] = [
    "__background__",
    "person",
    "bicycle",
    "car",
    "motorcycle",
    "airplane",
    "bus",
    "train",
    "truck",
    "boat",
    "traffic light",
    "fire hydrant",
    "N/A",
    "stop sign",
    "parking meter",
    "bench",
    "bird",
    "cat",
    "dog",
    "horse",
    "sheep",
    "cow",
    "elephant",
    "bear",
    "zebra",
    "giraffe",
    "N/A",
    "backpack",
    "umbrella",
    "N/A",
    "N/A",
    "handbag",
    "tie",
    "suitcase",
    "frisbee",
    "skis",
    "snowboard",
    "sports ball",
    "kite",
    "baseball bat",
    "baseball glove",
    "skateboard",
    "surfboard",
    "tennis racket",
    "bottle",
    "N/A",
    "wine glass",
    "cup",
    "fork",
    "knife",
    "spoon",
    "bowl",
    "banana",
    "apple",
    "sandwich",
    "orange",
    "broccoli",
    "carrot",
    "hot dog",
    "pizza",
    "donut",
    "cake",
    "chair",
    "couch",
    "potted plant",
    "bed",
    "N/A",
    "dining table",
    "N/A",
    "N/A",
    "toilet",
    "N/A",
    "tv",
    "laptop",
    "mouse",
    "remote",
    "keyboard",
    "cell phone",
    "microwave",
    "oven",
    "toaster",
    "sink",
    "refrigerator",
    "N/A",
    "book",
    "clock",
    "vase",
    "scissors",
    "teddy bear",
    "hair drier",
    "toothbrush",
];

/// Background (0) and the ten N/A placeholder slots; never valid objects.
pub const PLACEHOLDER_LABEL_IDS: [u32; 11] = [0, 12, 26, 29, 30, 45, 66, 68, 69, 71, 83];

/// Parent environment names the worker child is allowed to inherit. Everything
/// else (API keys, tokens, proxies, credentials, PYTHONPATH, PYTHONSTARTUP,
/// PYTHONHOME, PYTHONUSERBASE, ...) is dropped by Command::env_clear. Names are
/// matched ASCII case-insensitively; CUDA_PATH_V* variants are also retained.
const ALLOWED_ENV: &[&str] = &[
    // Windows / Unix runtime basics (interpreter and CUDA DLL discovery).
    "SYSTEMROOT",
    "SystemRoot",
    "WINDIR",
    "PATH",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "HOME",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "COMSPEC",
    "OS",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "XDG_CACHE_HOME",
    // GPU / CUDA / torch selection and cache knobs. None of these authenticate
    // to a provider or load code.
    "CUDA_VISIBLE_DEVICES",
    "CUDA_HOME",
    "CUDA_PATH",
    "CUDA_MODULE_LOADING",
    "CUDA_CACHE_PATH",
    "CUDA_CACHE_DISABLE",
    "CUDA_DEVICE_ORDER",
    "CUDA_LAUNCH_BLOCKING",
    "CUDNN_HOME",
    "CUDNN_PATH",
    "NVIDIA_VISIBLE_DEVICES",
    "NVIDIA_DRIVER_CAPABILITIES",
    "TORCH_HOME",
    "TORCH_EXTENSIONS_DIR",
    "TORCH_CUDA_ARCH_LIST",
    "PYTORCH_CUDA_ALLOC_CONF",
    "PYTORCH_NO_CUDA_MEMORY_CACHING",
    "HF_HUB_OFFLINE",
    "TRANSFORMERS_OFFLINE",
];

/// Build the exact child environment from parent pairs: allowlisted runtime /
/// CUDA / torch names plus fixed UTF-8 Python settings appended last.
fn child_environment_pairs<I>(parent: I) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut out = Vec::new();
    for (key, value) in parent {
        let allowed = key.to_str().is_some_and(|name| {
            ALLOWED_ENV
                .iter()
                .any(|allowed| name.eq_ignore_ascii_case(allowed))
                || name
                    .get(..11)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("CUDA_PATH_V"))
        });
        if allowed {
            out.push((key, value));
        }
    }
    out.push((OsString::from("PYTHONIOENCODING"), OsString::from("utf-8")));
    out.push((OsString::from("PYTHONUTF8"), OsString::from("1")));
    out
}

/// cuda:<digits> with an explicit numeric index. Bare "cuda", a prefix such
/// as cudafake:0, an empty index or a non-numeric index is not an acceptable
/// detector device: the bridge always passes --device-index and requires the
/// worker to echo exactly that cuda:<index>.
fn parse_cuda_device(device: &str) -> Option<u32> {
    let suffix = device.strip_prefix("cuda:")?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    suffix.parse::<u32>().ok()
}

/// Wall-clock epoch milliseconds. expires_at_ms is half-open on this clock:
/// now >= expires means expired, both here and in the worker.
pub fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn bounded_text(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars().take(limit) {
        out.push(ch);
    }
    out
}

fn is_valid_code(code: &str) -> bool {
    !code.is_empty()
        && code.chars().count() <= MAX_ERROR_CODE_CHARS
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
}

/// How to launch and bound one detector worker. Defaults follow the Python
/// worker: 512 MiB VRAM budget, min-confidence 0.30, at most 32 objects,
/// 24 MiB RGBA frame cap, 1 MiB response cap, 60 s startup and 30 s request.
/// worker_script and weights are explicit constructor arguments; the bridge
/// never guesses, downloads or touches the weights path (the worker verifies
/// its size and SHA-256 before importing torch; the fake ignores it).
#[derive(Debug, Clone)]
pub struct DetectorConfig {
    pub python: OsString,
    pub worker_script: PathBuf,
    pub weights: PathBuf,
    pub device_index: u32,
    pub vram_budget_mib: u64,
    pub min_confidence: f64,
    pub max_objects: usize,
    pub max_frame_bytes: usize,
    pub max_response_bytes: usize,
    pub startup_ms: u64,
    pub request_ms: u64,
    /// Extra command line arguments appended after the standard worker flags.
    /// Used by deterministic test doubles; the real worker rejects unknown flags.
    pub extra_args: Vec<String>,
}

impl DetectorConfig {
    pub fn new(worker_script: impl Into<PathBuf>, weights: impl Into<PathBuf>) -> Self {
        let python =
            std::env::var_os("HR_LOCAL_DETECTOR_PYTHON").unwrap_or_else(|| "python".into());
        Self {
            python,
            worker_script: worker_script.into(),
            weights: weights.into(),
            device_index: 0,
            vram_budget_mib: DEFAULT_VRAM_BUDGET_MIB,
            min_confidence: DEFAULT_MIN_CONFIDENCE,
            max_objects: DEFAULT_MAX_OBJECTS,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            startup_ms: DEFAULT_STARTUP_TIMEOUT_MS,
            request_ms: DEFAULT_REQUEST_TIMEOUT_MS,
            extra_args: Vec::new(),
        }
    }
    pub fn with_device_index(mut self, index: u32) -> Self {
        self.device_index = index;
        self
    }
    pub fn with_vram_budget_mib(mut self, mib: u64) -> Self {
        self.vram_budget_mib = mib;
        self
    }
    pub fn with_min_confidence(mut self, value: f64) -> Self {
        self.min_confidence = value;
        self
    }
    pub fn with_max_objects(mut self, objects: usize) -> Self {
        self.max_objects = objects;
        self
    }
    pub fn with_max_frame_bytes(mut self, bytes: usize) -> Self {
        self.max_frame_bytes = bytes;
        self
    }
    pub fn with_max_response_bytes(mut self, bytes: usize) -> Self {
        self.max_response_bytes = bytes;
        self
    }
    pub fn with_timeouts_ms(mut self, startup_ms: u64, request_ms: u64) -> Self {
        self.startup_ms = startup_ms;
        self.request_ms = request_ms;
        self
    }
    pub fn with_extra_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.extra_args = args.into_iter().map(Into::into).collect();
        self
    }
    pub fn python_program(mut self, python: impl Into<OsString>) -> Self {
        self.python = python.into();
        self
    }

    fn validate(&self) -> Result<(), DetectorError> {
        let bad = |why: &str| DetectorError::InvalidRequest(why.to_owned());
        if self.vram_budget_mib == 0 {
            return Err(bad("vram_budget_mib must be positive"));
        }
        if !self.min_confidence.is_finite() || !(0.0..=1.0).contains(&self.min_confidence) {
            return Err(bad("min_confidence must be finite and within [0, 1]"));
        }
        if self.max_objects == 0 || self.max_objects > MAX_OBJECTS_LIMIT {
            return Err(DetectorError::InvalidRequest(format!(
                "max_objects must be in 1..={MAX_OBJECTS_LIMIT}"
            )));
        }
        if self.max_frame_bytes == 0 || self.max_frame_bytes > MAX_FRAME_BYTES_LIMIT {
            return Err(DetectorError::InvalidRequest(format!(
                "max_frame_bytes must be in 1..={MAX_FRAME_BYTES_LIMIT}"
            )));
        }
        if self.max_response_bytes == 0 {
            return Err(bad("max_response_bytes must be positive"));
        }
        if self.startup_ms == 0 {
            return Err(bad("startup_ms must be positive"));
        }
        if self.request_ms == 0 {
            return Err(bad("request_ms must be positive"));
        }
        if self.weights.as_os_str().is_empty() {
            return Err(bad("weights path must be explicit and non-empty"));
        }
        Ok(())
    }
}

/// One tightly packed RGBA8 frame in physical pixels. Pixels stay in local
/// memory and the local stdin pipe; no path or file name is attached.
#[derive(Debug, Clone, Copy)]
pub struct DetectorFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

/// One detection request: frame, caller generation and the wall-clock epoch ms
/// at which the result stops being usable (half-open: now >= expires is stale).
#[derive(Debug, Clone, Copy)]
pub struct DetectorRequest<'a> {
    pub request_id: &'a str,
    pub generation: u64,
    pub expires_at_ms: u64,
    pub frame: DetectorFrame<'a>,
}

/// One validated detection. bbox is xyxy = [x1, y1, x2, y2] in original frame
/// pixels, top-left origin; label_id is the canonical COCO slot for label.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DetectedObject {
    pub label: String,
    pub label_id: u32,
    pub confidence: f64,
    pub bbox: [f64; 4],
}

/// Worker-reported numeric diagnostics. Never part of signal_payload().
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DetectorMemory {
    pub budget_mib: u64,
    pub peak_allocated_mib: f64,
    pub allocated_mib: f64,
    pub reserved_mib: f64,
    pub free_mib: f64,
}

/// What one worker response amounts to. Detected carries validated objects;
/// Expired never carries objects and observed_at_ms is the wall-clock value
/// observed by the worker or by this bridge when the result became stale.
#[derive(Debug, Clone, PartialEq)]
pub enum DetectorOutcome {
    Detected {
        request_id: String,
        generation: u64,
        expires_at_ms: u64,
        width: u32,
        height: u32,
        objects: Vec<DetectedObject>,
        completed_at_ms: u64,
        latency_ms: f64,
        memory: DetectorMemory,
    },
    Expired {
        request_id: String,
        generation: u64,
        expires_at_ms: u64,
        reason: String,
        observed_at_ms: Option<u64>,
    },
}

impl DetectorOutcome {
    /// Validated objects for Detected, None for Expired.
    pub fn objects(&self) -> Option<&[DetectedObject]> {
        match self {
            DetectorOutcome::Detected { objects, .. } => Some(objects),
            DetectorOutcome::Expired { .. } => None,
        }
    }

    /// The only shape a future in-process Host operator should hand to a signal
    /// sink: kind/operator/generation/expires_at_ms/width/height and objects as
    /// label, confidence, bbox. No pixels, base64, weights, paths, request_id,
    /// label_id, latency/memory timing or worker internals. Expired yields None.
    pub fn signal_payload(&self) -> Option<Value> {
        match self {
            DetectorOutcome::Detected {
                generation,
                expires_at_ms,
                width,
                height,
                objects,
                ..
            } => Some(json!({
                "kind": "detector.result",
                "operator": "local_detector.ssdlite320",
                "generation": generation,
                "expires_at_ms": expires_at_ms,
                "width": width,
                "height": height,
                "objects": objects
                    .iter()
                    .map(|object| json!({
                        "label": object.label,
                        "confidence": object.confidence,
                        "bbox": object.bbox,
                    }))
                    .collect::<Vec<_>>(),
            })),
            DetectorOutcome::Expired { .. } => None,
        }
    }
}

/// Fatal, validation or transport failure. None of these means "try CPU",
/// "pretend no objects were found" or "retry silently"; the worker instance is
/// poisoned by the time a detect error is returned.
#[derive(Debug, Clone, PartialEq)]
pub enum DetectorError {
    /// Local request or configuration validation failed before dispatch.
    InvalidRequest(String),
    /// Cancellation was observed (before dispatch, during write or read).
    Cancelled,
    /// A bounded startup / write / response wait expired.
    Timeout {
        phase: &'static str,
        timeout_ms: u64,
    },
    /// The worker exited, closed stdout or was already poisoned.
    WorkerExited {
        code: Option<i32>,
        stderr_tail: String,
    },
    /// Startup, echo, schema, numeric or object validation failed.
    InvalidWorkerResponse(String),
    /// The worker emitted a typed startup_error; engine code/message/details
    /// and (when observed) the exit code are preserved.
    StartupRefused {
        code: String,
        message: String,
        details: Value,
        exit_code: Option<i32>,
    },
    /// The worker answered with status refused; engine code and message are
    /// preserved. The bridge kills and poisons the child on every refusal.
    Refused { code: String, message: String },
    /// The child process could not be started or its pipes were unavailable.
    SpawnFailed(String),
}

impl DetectorError {
    /// Stable typed code: engine code for StartupRefused / Refused, otherwise
    /// the bridge category (invalid_request, cancelled, worker_timeout,
    /// worker_exited, invalid_worker_response, spawn_failed).
    pub fn code(&self) -> &str {
        match self {
            DetectorError::InvalidRequest(_) => "invalid_request",
            DetectorError::Cancelled => "cancelled",
            DetectorError::Timeout { .. } => "worker_timeout",
            DetectorError::WorkerExited { .. } => "worker_exited",
            DetectorError::InvalidWorkerResponse(_) => "invalid_worker_response",
            DetectorError::StartupRefused { code, .. } => code,
            DetectorError::Refused { code, .. } => code,
            DetectorError::SpawnFailed(_) => "spawn_failed",
        }
    }

    /// Human-readable diagnostic, capped at 1024 characters regardless of
    /// how much text the worker supplied. Structured fields (WorkerExited's
    /// stderr_tail, StartupRefused's details, engine code) remain available.
    pub fn message(&self) -> String {
        let text = match self {
            DetectorError::InvalidRequest(why)
            | DetectorError::InvalidWorkerResponse(why)
            | DetectorError::SpawnFailed(why) => why.clone(),
            DetectorError::Cancelled => "the local detector request was cancelled".to_owned(),
            DetectorError::Timeout { phase, timeout_ms } => {
                format!("local detector worker timed out during {phase} after {timeout_ms} ms")
            }
            DetectorError::WorkerExited { code, stderr_tail } => {
                format!("local detector worker exited (code {code:?}); stderr tail: {stderr_tail}")
            }
            DetectorError::StartupRefused { code, message, .. } => {
                format!("local detector worker refused to start ({code}): {message}")
            }
            DetectorError::Refused { code, message } => {
                format!("local detector worker refused the request ({code}): {message}")
            }
        };
        bounded_text(&text, MESSAGE_DISPLAY_LIMIT)
    }

    /// Typed startup_error "details" object, when this is a startup refusal.
    pub fn details(&self) -> Option<&Value> {
        match self {
            DetectorError::StartupRefused { details, .. } => Some(details),
            _ => None,
        }
    }

    /// True for explicit CUDA/VRAM policy refusals: cases a caller may route to
    /// a separately configured fallback, never an implicit CPU retry.
    pub fn is_resource_refusal(&self) -> bool {
        let resource_code = |code: &str| {
            matches!(
                code,
                "cuda_unavailable"
                    | "torch_unavailable"
                    | "cpu_fallback_refused"
                    | "vram_insufficient"
                    | "vram_budget_exceeded"
                    | "cuda_oom"
            )
        };
        match self {
            DetectorError::StartupRefused { code, .. } | DetectorError::Refused { code, .. } => {
                resource_code(code)
            }
            _ => false,
        }
    }
}

enum ReadEvent {
    Line(Vec<u8>),
    /// The bounded reader stopped before buffering more than
    /// max_response_bytes; the caller rejects, kills and poisons the worker.
    TooLong {
        bytes: usize,
    },
}

struct WriteJob {
    bytes: Vec<u8>,
    done: Sender<std::io::Result<()>>,
}

/// Post-check shared by every successful wait/read/write/parse boundary: cancel
/// wins, then a wall of `now >= deadline` is a hard timeout. It is called both
/// before sleeping and after a wakeup that reported success, because
/// recv_timeout() can return a queued message after its deadline when the
/// thread wakes late. No late result may be accepted as success.
fn check_wait_boundary(
    deadline: Instant,
    timeout_ms: u64,
    phase: &'static str,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<(), DetectorError> {
    if cancel.is_some_and(|probe| probe()) {
        return Err(DetectorError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(DetectorError::Timeout { phase, timeout_ms });
    }
    Ok(())
}

/// Resolve one event just received from the bounded stdout queue after
/// re-checking cancel and the shared deadline. A line (including a fully valid
/// response) or an over-limit report that arrives at/after the deadline is a
/// Timeout, never success; callers abort, kill and poison on every Err.
fn resolve_read_event(
    event: ReadEvent,
    deadline: Instant,
    timeout_ms: u64,
    phase: &'static str,
    cancel: Option<&dyn Fn() -> bool>,
    max_response_bytes: usize,
) -> Result<Vec<u8>, DetectorError> {
    check_wait_boundary(deadline, timeout_ms, phase, cancel)?;
    match event {
        ReadEvent::Line(line) => Ok(line),
        ReadEvent::TooLong { bytes } => Err(DetectorError::InvalidWorkerResponse(format!(
            "worker response line of at least {bytes} bytes exceeds max_response_bytes {max_response_bytes}"
        ))),
    }
}

/// A running Python detector worker. One request is in flight at a time.
/// Poisoned instances return WorkerExited forever and are never respawned.
pub struct DetectorWorker {
    child: Child,
    writer: Option<Sender<WriteJob>>,
    writer_thread: Option<JoinHandle<()>>,
    /// Optional so abort()/Drop can drop the receiver before joining the
    /// reader thread, unblocking a reader parked on the bounded channel send.
    rx: Option<Receiver<ReadEvent>>,
    reader: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    stderr_thread: Option<JoinHandle<()>>,
    ready: Value,
    config: DetectorConfig,
    alive: bool,
}

impl DetectorWorker {
    /// Start the worker and wait for its validated ready line. cancel is polled
    /// while waiting. Every failure path kills and reaps the child.
    pub fn spawn(
        config: DetectorConfig,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<Self, DetectorError> {
        // The startup budget covers the whole spawn -> validated ready wait,
        // including process creation and Python/torch import time.
        let startup_deadline = Instant::now() + Duration::from_millis(config.startup_ms);
        config.validate()?;
        if cancel.is_some_and(|probe| probe()) {
            return Err(DetectorError::Cancelled);
        }
        let mut command = Command::new(&config.python);
        command
            .arg(&config.worker_script)
            .arg("--weights")
            .arg(&config.weights)
            .arg("--vram-budget-mib")
            .arg(config.vram_budget_mib.to_string())
            .arg("--min-confidence")
            .arg(config.min_confidence.to_string())
            .arg("--max-objects")
            .arg(config.max_objects.to_string())
            .arg("--max-frame-bytes")
            .arg(config.max_frame_bytes.to_string())
            .arg("--device-index")
            .arg(config.device_index.to_string());
        // Never hand the Host environment to the Python child. env_clear drops
        // every API key/token/proxy and Python import hook; only runtime
        // essentials and GPU/CUDA/torch selection knobs are copied back, then
        // the two fixed UTF-8 settings are set.
        command.env_clear();
        for (key, value) in child_environment_pairs(std::env::vars_os()) {
            command.env(key, value);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        for arg in &config.extra_args {
            command.arg(arg);
        }
        let mut child = command.spawn().map_err(|error| {
            DetectorError::SpawnFailed(format!("cannot start local detector worker: {error}"))
        })?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(DetectorError::SpawnFailed(
                "worker stdin was not piped".to_owned(),
            ));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(DetectorError::SpawnFailed(
                "worker stdout was not piped".to_owned(),
            ));
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(DetectorError::SpawnFailed(
                "worker stderr was not piped".to_owned(),
            ));
        };
        // A dedicated writer thread lets detect() keep polling cancellation
        // and its deadline even when a stalled worker never reads stdin and
        // the pipe fills. Killing the child unblocks the pending write.
        let (write_tx, write_rx) = mpsc::channel::<WriteJob>();
        let writer_thread = std::thread::spawn(move || {
            let mut stdin = stdin;
            for job in write_rx {
                let result = stdin.write_all(&job.bytes).and_then(|()| stdin.flush());
                let failed = result.is_err();
                let _ = job.done.send(result);
                if failed {
                    break;
                }
            }
        });
        let max_response_bytes = config.max_response_bytes.max(1);
        // Bounded stdout queue: at most READ_QUEUE_CAPACITY parsed lines wait
        // for detect(); once full, the reader blocks inside SyncSender::send
        // with at most one additional bounded line, which back-pressures the
        // child's stdout pipe instead of buffering an unbounded flood.
        // abort()/Drop drop this Receiver before joining the reader so a reader
        // parked in send() is released even when the queue is full.
        let (tx, rx) = mpsc::sync_channel::<ReadEvent>(READ_QUEUE_CAPACITY);
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                // Bounded line read: fill_buf gives borrowed bytes only and the
                // accumulated line never grows past max_response_bytes. An
                // unterminated over-limit line is reported immediately instead
                // of being buffered or waiting for the response timeout.
                let mut line: Vec<u8> = Vec::new();
                loop {
                    let available = match reader.fill_buf() {
                        Ok(bytes) => bytes,
                        Err(_) => return,
                    };
                    if available.is_empty() {
                        if !line.is_empty() {
                            if line.last() == Some(&b'\r') {
                                line.pop();
                            }
                            if !line.is_empty() {
                                let _ = tx.send(ReadEvent::Line(line));
                            }
                        }
                        return;
                    }
                    let newline = available.iter().position(|&byte| byte == b'\n');
                    let chunk = newline.unwrap_or(available.len());
                    if line.len().saturating_add(chunk) > max_response_bytes {
                        let _ = tx.send(ReadEvent::TooLong {
                            bytes: line.len().saturating_add(chunk),
                        });
                        return;
                    }
                    line.extend_from_slice(&available[..chunk]);
                    reader.consume(chunk + usize::from(newline.is_some()));
                    if newline.is_some() {
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                        if !line.is_empty() && tx.send(ReadEvent::Line(line)).is_err() {
                            return;
                        }
                        break;
                    }
                }
            }
        });
        // Diagnostics only: drain stderr continuously so a noisy child never
        // blocks on a full pipe, but retain only the last few short lines.
        let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
        let tail_sink = stderr_tail.clone();
        let stderr_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut buffer = [0u8; 4096];
            let mut line = String::new();
            loop {
                let count = match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => count,
                };
                let text = String::from_utf8_lossy(&buffer[..count]);
                for ch in text.chars() {
                    if ch == '\n' || ch == '\r' {
                        if !line.trim().is_empty() {
                            record_stderr_line(&tail_sink, &line);
                        }
                        line.clear();
                    } else if line.chars().count() < STDERR_LINE_CHARS {
                        line.push(ch);
                    }
                }
            }
            if !line.trim().is_empty() {
                record_stderr_line(&tail_sink, &line);
            }
        });
        let mut worker = Self {
            child,
            writer: Some(write_tx),
            writer_thread: Some(writer_thread),
            rx: Some(rx),
            reader: Some(reader),
            stderr_tail,
            stderr_thread: Some(stderr_thread),
            ready: Value::Null,
            config,
            alive: true,
        };
        match worker.handshake(startup_deadline, cancel) {
            Ok(()) => Ok(worker),
            Err(error) => {
                worker.abort();
                Err(error)
            }
        }
    }

    /// Parsed, validated ready line from the worker.
    pub fn ready(&self) -> &Value {
        &self.ready
    }

    pub fn config(&self) -> &DetectorConfig {
        &self.config
    }

    fn handshake(
        &mut self,
        deadline: Instant,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<(), DetectorError> {
        let timeout_ms = self.config.startup_ms;
        let line = self.recv_line(deadline, timeout_ms, "startup", cancel)?;
        let text = std::str::from_utf8(&line).map_err(|_| {
            DetectorError::InvalidWorkerResponse("startup line is not UTF-8".to_owned())
        })?;
        let value: Value = serde_json::from_str(text).map_err(|error| {
            DetectorError::InvalidWorkerResponse(format!(
                "startup line is not strict JSON: {error}"
            ))
        })?;
        if !value.is_object() {
            return Err(DetectorError::InvalidWorkerResponse(
                "startup line is not a JSON object".to_owned(),
            ));
        }
        match value["type"].as_str() {
            Some("ready") => {
                validate_ready(&value, &self.config)?;
                self.ready = value;
                // The ready line passed the receive-time post-check, but ready
                // validation itself must not push a success past the startup
                // deadline either (startup and detect share the same boundary).
                check_wait_boundary(deadline, timeout_ms, "startup", cancel)?;
                Ok(())
            }
            Some("startup_error") => {
                validate_startup_error(&value)?;
                let code = value["code"]
                    .as_str()
                    .unwrap_or("worker_refused")
                    .to_owned();
                let message = bounded_text(
                    value["message"]
                        .as_str()
                        .unwrap_or("worker refused to start"),
                    MAX_ERROR_MESSAGE_CHARS,
                );
                let details = value["details"].clone();
                // The worker emits startup_error immediately before exiting.
                // Give it a short moment to expose its exit status; abort()
                // still kills/reaps if it does not exit.
                let exit_code = self.wait_for_exit_code(Duration::from_millis(500));
                Err(DetectorError::StartupRefused {
                    code,
                    message,
                    details,
                    exit_code,
                })
            }
            other => Err(DetectorError::InvalidWorkerResponse(format!(
                "unexpected startup message type {other:?}"
            ))),
        }
    }

    fn wait_for_exit_code(&mut self, wait: Duration) -> Option<i32> {
        let deadline = Instant::now() + wait;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return status.code(),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        }
    }

    fn recv_line(
        &mut self,
        deadline: Instant,
        timeout_ms: u64,
        phase: &'static str,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<Vec<u8>, DetectorError> {
        let max_response_bytes = self.config.max_response_bytes;
        loop {
            check_wait_boundary(deadline, timeout_ms, phase, cancel)?;
            let now = Instant::now();
            let slice = (deadline - now).min(Duration::from_millis(20));
            let received = {
                let Some(rx) = self.rx.as_ref() else {
                    return Err(DetectorError::WorkerExited {
                        code: None,
                        stderr_tail: "worker response channel is closed".to_owned(),
                    });
                };
                rx.recv_timeout(slice)
            };
            match received {
                Ok(event) => {
                    // recv_timeout() can return a queued event after the wait
                    // deadline when this thread wakes late. Re-check cancel and
                    // now >= deadline before a Line (or TooLong report) can
                    // become a success value; startup and detect share this path.
                    return resolve_read_event(
                        event,
                        deadline,
                        timeout_ms,
                        phase,
                        cancel,
                        max_response_bytes,
                    );
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    // The reader thread only ends at EOF (or after abort/Drop
                    // dropped the receiver). Give a just-exited child a short
                    // moment to expose its exit status and let the stderr
                    // reader drain a final diagnostic.
                    let code = self.wait_for_exit_code(Duration::from_millis(100));
                    for _ in 0..20 {
                        if !self
                            .stderr_tail
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .is_empty()
                        {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    return Err(DetectorError::WorkerExited {
                        code,
                        stderr_tail: self.stderr_tail_string(),
                    });
                }
            }
        }
    }

    fn stderr_tail_string(&self) -> String {
        self.stderr_tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .join(" | ")
    }

    /// Kill and reap the child immediately. Idempotent; marks the worker dead
    /// so every later detect returns WorkerExited without touching a child.
    fn abort(&mut self) {
        self.alive = false;
        // Dropping the sender ends the writer thread once its current pipe
        // write fails; killing the child closes the read end of that pipe.
        // Dropping the receiver also releases a reader parked in the bounded
        // channel send() while the queue was full (flood/backpressure path).
        self.writer.take();
        self.rx.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn validate_request(&self, request: &DetectorRequest<'_>) -> Result<(), DetectorError> {
        let id = request.request_id;
        if id.is_empty()
            || id.len() > MAX_REQUEST_ID_LEN
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
        {
            return Err(DetectorError::InvalidRequest(
                "request_id must be 1..=64 ASCII letters, digits or -_.:".to_owned(),
            ));
        }
        if request.generation > MAX_U63 {
            return Err(DetectorError::InvalidRequest(
                "generation must be an integer in 0..2^63-1".to_owned(),
            ));
        }
        if request.expires_at_ms == 0 || request.expires_at_ms > MAX_U63 {
            return Err(DetectorError::InvalidRequest(
                "expires_at_ms must be an integer in 1..2^63-1".to_owned(),
            ));
        }
        let frame = request.frame;
        if frame.width == 0 || frame.height == 0 || frame.width > MAX_DIM || frame.height > MAX_DIM
        {
            return Err(DetectorError::InvalidRequest(format!(
                "frame dimensions {}x{} are outside 1..={MAX_DIM}",
                frame.width, frame.height
            )));
        }
        let expected = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| DetectorError::InvalidRequest("frame dimensions overflow".to_owned()))?;
        if frame.rgba.len() != expected {
            return Err(DetectorError::InvalidRequest(format!(
                "rgba8 length {} does not match {}x{}x4={expected}",
                frame.rgba.len(),
                frame.width,
                frame.height
            )));
        }
        if expected > self.config.max_frame_bytes {
            return Err(DetectorError::InvalidRequest(format!(
                "frame of {expected} bytes exceeds max_frame_bytes {}",
                self.config.max_frame_bytes
            )));
        }
        Ok(())
    }

    /// Send one frame and wait for its validated result. Requests are strictly
    /// sequential (one in flight per worker). cancel is polled before dispatch,
    /// during the stdin write and while waiting for the response.
    ///
    /// Pre-dispatch expiry is an Ok(Expired) returned before base64 encoding or
    /// dispatch; the worker stays usable. Worker-reported expired and valid
    /// results delivered at/after expiry are also Ok(Expired) with no objects;
    /// the worker stays usable. Every Err (including Refused) kills and
    /// poisons the child. There is no automatic retry or respawn here.
    pub fn detect(
        &mut self,
        request: &DetectorRequest<'_>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<DetectorOutcome, DetectorError> {
        if !self.alive {
            return Err(DetectorError::WorkerExited {
                code: None,
                stderr_tail: "worker is not running".to_owned(),
            });
        }
        self.validate_request(request)?;
        if cancel.is_some_and(|probe| probe()) {
            self.abort();
            return Err(DetectorError::Cancelled);
        }
        let now = wall_clock_ms();
        if now >= request.expires_at_ms {
            // Half-open expiry: refuse before base64 encoding, pipe I/O or GPU work.
            return Ok(DetectorOutcome::Expired {
                request_id: request.request_id.to_owned(),
                generation: request.generation,
                expires_at_ms: request.expires_at_ms,
                reason: "expired_before_dispatch".to_owned(),
                observed_at_ms: Some(now),
            });
        }
        let frame = request.frame;
        let encoded = match base64_encode_cancellable(frame.rgba, cancel) {
            Ok(encoded) => encoded,
            Err(error) => {
                self.abort();
                return Err(error);
            }
        };
        let payload = json!({
            "type": "detect",
            "request_id": request.request_id,
            "generation": request.generation,
            "expires_at_ms": request.expires_at_ms,
            "image": {
                "format": "rgba8",
                "width": frame.width,
                "height": frame.height,
                "data": encoded,
            }
        });
        let mut line = serde_json::to_string(&payload).map_err(|error| {
            DetectorError::InvalidRequest(format!("cannot encode request: {error}"))
        })?;
        line.push('\n');
        // A cancellation that flipped while the frame was being base64/JSON
        // encoded must not dispatch: check once more before handing the line
        // to the writer thread.
        if cancel.is_some_and(|probe| probe()) {
            self.abort();
            return Err(DetectorError::Cancelled);
        }
        // One request deadline covers both writing the (possibly 32 MiB) line
        // through the writer thread and waiting for the worker response.
        let deadline = Instant::now() + Duration::from_millis(self.config.request_ms);
        let attempt = (|| -> Result<DetectorOutcome, DetectorError> {
            self.write_request(line.into_bytes(), deadline, cancel)?;
            self.wait_for_response(request, deadline, cancel)
        })();
        match attempt {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                // Cancellation, timeout and every error/protocol failure poison
                // this instance: a late answer must never be consumed and a GPU
                // context must not leak.
                self.abort();
                Err(error)
            }
        }
    }

    /// Hand the encoded request line to the writer thread and wait, polling
    /// cancel and the shared request deadline, until it is fully written.
    fn write_request(
        &mut self,
        bytes: Vec<u8>,
        deadline: Instant,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<(), DetectorError> {
        let Some(writer) = self.writer.as_ref() else {
            return Err(DetectorError::WorkerExited {
                code: None,
                stderr_tail: "worker stdin is closed".to_owned(),
            });
        };
        let (done_tx, done_rx) = mpsc::channel::<std::io::Result<()>>();
        if writer
            .send(WriteJob {
                bytes,
                done: done_tx,
            })
            .is_err()
        {
            return Err(DetectorError::WorkerExited {
                code: None,
                stderr_tail: "worker writer thread is not running".to_owned(),
            });
        }
        loop {
            if cancel.is_some_and(|probe| probe()) {
                return Err(DetectorError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(DetectorError::Timeout {
                    phase: "request_write",
                    timeout_ms: self.config.request_ms,
                });
            }
            let slice = (deadline - now).min(Duration::from_millis(20));
            match done_rx.recv_timeout(slice) {
                Ok(Ok(())) => {
                    // Successful-looking wakeups get the same post-check: a
                    // write completion received at/after the shared deadline
                    // (or after cancel flipped) is not permission to proceed
                    // into the response wait.
                    check_wait_boundary(deadline, self.config.request_ms, "request_write", cancel)?;
                    return Ok(());
                }
                Ok(Err(error)) => {
                    return Err(DetectorError::WorkerExited {
                        code: None,
                        stderr_tail: format!(
                            "write failed: {error}; {}",
                            self.stderr_tail_string()
                        ),
                    });
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(DetectorError::WorkerExited {
                        code: None,
                        stderr_tail: format!(
                            "worker writer thread ended; {}",
                            self.stderr_tail_string()
                        ),
                    });
                }
            }
        }
    }

    fn wait_for_response(
        &mut self,
        request: &DetectorRequest<'_>,
        deadline: Instant,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<DetectorOutcome, DetectorError> {
        let timeout_ms = self.config.request_ms;
        let line = self.recv_line(deadline, timeout_ms, "detect", cancel)?;
        let text = std::str::from_utf8(&line).map_err(|_| {
            DetectorError::InvalidWorkerResponse("detect result line is not UTF-8".to_owned())
        })?;
        let value: Value = serde_json::from_str(text).map_err(|error| {
            DetectorError::InvalidWorkerResponse(format!(
                "detect result line is not strict JSON: {error}"
            ))
        })?;
        if !value.is_object() {
            return Err(DetectorError::InvalidWorkerResponse(
                "detect result line is not a JSON object".to_owned(),
            ));
        }
        // A parsable line that finished parsing at/after the shared deadline
        // is late even before status interpretation: report the timeout, not
        // a late success or late refusal.
        check_wait_boundary(deadline, timeout_ms, "detect", cancel)?;
        let outcome = match value["type"].as_str() {
            Some("result") => parse_result(&value, request, &self.config)?,
            Some("startup_error") => {
                return Err(DetectorError::InvalidWorkerResponse(
                    "unexpected startup_error after the worker announced ready".to_owned(),
                ));
            }
            Some("error") => {
                let raw_code = value["code"].as_str().unwrap_or("");
                let code = if is_valid_code(raw_code) {
                    raw_code
                } else {
                    "invalid_worker_error"
                };
                let message = bounded_text(value["message"].as_str().unwrap_or(""), 200);
                return Err(DetectorError::InvalidWorkerResponse(format!(
                    "worker rejected the bridge-generated request with top-level error {code}: {message}"
                )));
            }
            other => {
                return Err(DetectorError::InvalidWorkerResponse(format!(
                    "unexpected worker message type {other:?}"
                )));
            }
        };
        // Parsing and validation happen after recv_line returned. Re-check the
        // shared deadline (and cancel) after a parsable result so a wakeup at
        // the deadline boundary can never become Ok(Detected|Expired).
        check_wait_boundary(deadline, timeout_ms, "detect", cancel)?;
        Ok(outcome)
    }
}

impl Drop for DetectorWorker {
    fn drop(&mut self) {
        if self.alive {
            self.alive = false;
            let mut sent = false;
            if let Some(writer) = self.writer.take() {
                let (done_tx, done_rx) = mpsc::channel::<std::io::Result<()>>();
                if writer
                    .send(WriteJob {
                        bytes: b"{\"type\":\"shutdown\"}\n".to_vec(),
                        done: done_tx,
                    })
                    .is_ok()
                {
                    sent = matches!(
                        done_rx.recv_timeout(Duration::from_millis(SHUTDOWN_GRACE_MS)),
                        Ok(Ok(()))
                    );
                }
                drop(writer);
            }
            if sent {
                let deadline = Instant::now() + Duration::from_millis(SHUTDOWN_GRACE_MS);
                loop {
                    match self.child.try_wait() {
                        Ok(Some(_)) => break,
                        _ if Instant::now() >= deadline => break,
                        _ => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            }
            // Whether graceful exit worked or not, make sure no child remains.
            if matches!(self.child.try_wait(), Ok(None) | Err(_)) {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
        } else {
            self.writer.take();
        }
        // Dropping the receiver releases a reader blocked in SyncSender::send()
        // on a full queue (flood backpressure), so joining it cannot deadlock.
        self.rx.take();
        if let Some(writer) = self.writer_thread.take() {
            // The child is already reaped or asked to exit, so a blocked pipe
            // write now fails and this join is bounded by pipe teardown.
            let _ = writer.join();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(stderr) = self.stderr_thread.take() {
            let _ = stderr.join();
        }
    }
}

fn record_stderr_line(tail: &Arc<Mutex<Vec<String>>>, line: &str) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    let bounded: String = trimmed.chars().take(STDERR_LINE_CHARS).collect();
    let mut tail = tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if tail.len() >= STDERR_TAIL_LINES {
        tail.remove(0);
    }
    tail.push(bounded);
}

const READY_REQUIRED_FIELDS: [&str; 24] = [
    "type",
    "protocol",
    "engine",
    "engine_version",
    "engine_dist_version",
    "torch",
    "cuda",
    "python",
    "device",
    "device_name",
    "model_filename",
    "model_sha256",
    "weights_bytes",
    "model_license",
    "vram",
    "load_ms",
    "warmup",
    "classes_count",
    "min_confidence",
    "max_objects",
    "max_dim",
    "max_frame_bytes",
    "network",
    "cpu_fallback",
];

fn bad_ready(why: impl Into<String>) -> DetectorError {
    DetectorError::InvalidWorkerResponse(format!("worker ready: {}", why.into()))
}

fn bounded_nonempty_str<'a>(
    value: &'a Value,
    field: &str,
    limit: usize,
) -> Result<&'a str, DetectorError> {
    let text = value
        .as_str()
        .ok_or_else(|| bad_ready(format!("field {field} is not a string")))?;
    if text.is_empty() || text.chars().count() > limit {
        return Err(bad_ready(format!(
            "field {field} must be a non-empty string of at most {limit} characters"
        )));
    }
    Ok(text)
}

fn numeric_version(value: &Value, field: &str) -> Result<(), DetectorError> {
    let text = value
        .as_str()
        .ok_or_else(|| bad_ready(format!("field {field} is not a numeric version string")))?;
    if text.is_empty()
        || text.len() > 64
        || !text.as_bytes()[0].is_ascii_digit()
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'_' | b'-'))
    {
        return Err(bad_ready(format!(
            "field {field} is not a numeric version string: {text:?}"
        )));
    }
    Ok(())
}

fn as_u64(value: &Value, field: &str) -> Result<u64, DetectorError> {
    value.as_u64().ok_or_else(|| {
        DetectorError::InvalidWorkerResponse(format!(
            "worker field {field} is not an unsigned integer"
        ))
    })
}

fn as_f64(value: &Value, field: &str) -> Result<f64, DetectorError> {
    let number = value.as_f64().ok_or_else(|| {
        DetectorError::InvalidWorkerResponse(format!("worker field {field} is not a number"))
    })?;
    if !number.is_finite() {
        return Err(DetectorError::InvalidWorkerResponse(format!(
            "worker field {field} is not finite"
        )));
    }
    Ok(number)
}

fn require_number(
    object: &serde_json::Map<String, Value>,
    key: &str,
    what: &str,
) -> Result<f64, DetectorError> {
    let value = object.get(key).ok_or_else(|| {
        DetectorError::InvalidWorkerResponse(format!("worker {what} is missing field {key:?}"))
    })?;
    let number = as_f64(value, &format!("{what}.{key}"))?;
    if number < 0.0 {
        return Err(DetectorError::InvalidWorkerResponse(format!(
            "worker field {what}.{key} is negative"
        )));
    }
    Ok(number)
}

fn validate_ready(value: &Value, config: &DetectorConfig) -> Result<(), DetectorError> {
    let Some(object) = value.as_object() else {
        return Err(bad_ready("line is not a JSON object"));
    };
    for field in READY_REQUIRED_FIELDS {
        if !object.contains_key(field) {
            return Err(bad_ready(format!("missing required field {field:?}")));
        }
    }
    if value["type"].as_str() != Some("ready") {
        return Err(bad_ready(format!(
            "unexpected message type {:?} instead of ready",
            value["type"]
        )));
    }
    let protocol = as_u64(&value["protocol"], "protocol")
        .map_err(|_| bad_ready("protocol is not an integer"))?;
    if protocol != u64::from(DETECTOR_PROTOCOL) {
        return Err(bad_ready(format!(
            "protocol {protocol} is not {DETECTOR_PROTOCOL}"
        )));
    }
    let engine = value["engine"].as_str().unwrap_or("");
    if engine != DETECTOR_ENGINE {
        return Err(bad_ready(format!(
            "engine {engine:?} is not the allowed local detector engine ({DETECTOR_ENGINE})"
        )));
    }
    bounded_nonempty_str(&value["engine_version"], "engine_version", 128)?;
    bounded_nonempty_str(&value["engine_dist_version"], "engine_dist_version", 128)?;
    numeric_version(&value["torch"], "torch")?;
    numeric_version(&value["cuda"], "cuda")?;
    bounded_nonempty_str(&value["python"], "python", 64)?;
    let device = value["device"].as_str().unwrap_or("");
    match parse_cuda_device(device) {
        None => {
            return Err(bad_ready(format!(
                "device {device:?} is not an explicit CUDA device cuda:<digits>"
            )));
        }
        Some(index) if index != config.device_index => {
            return Err(bad_ready(format!(
                "device {device:?} does not match configured device_index {}",
                config.device_index
            )));
        }
        Some(_) => {}
    }
    bounded_nonempty_str(&value["device_name"], "device_name", 256)?;
    let model_filename = value["model_filename"].as_str().unwrap_or("");
    if model_filename != MODEL_FILENAME {
        return Err(bad_ready(format!(
            "model_filename {model_filename:?} is not {MODEL_FILENAME:?}"
        )));
    }
    let sha = value["model_sha256"].as_str().unwrap_or("");
    if sha.len() != 64
        || !sha
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(bad_ready("model_sha256 is not 64 lowercase hex characters"));
    }
    if sha != MODEL_SHA256 {
        return Err(bad_ready(format!(
            "model_sha256 {sha} does not match the pinned model hash"
        )));
    }
    let weights_bytes = as_u64(&value["weights_bytes"], "weights_bytes")
        .map_err(|_| bad_ready("weights_bytes is not an integer"))?;
    if weights_bytes != MODEL_BYTES {
        return Err(bad_ready(format!(
            "weights_bytes {weights_bytes} does not match the pinned model size {MODEL_BYTES}"
        )));
    }
    let license = value["model_license"].as_str().unwrap_or("");
    if license != MODEL_LICENSE {
        return Err(bad_ready(format!(
            "model_license {license:?} is not {MODEL_LICENSE:?}"
        )));
    }
    let classes_count = as_u64(&value["classes_count"], "classes_count")
        .map_err(|_| bad_ready("classes_count is not an integer"))?;
    if classes_count != CLASSES_COUNT as u64 {
        return Err(bad_ready(format!(
            "classes_count {classes_count} is not {CLASSES_COUNT}"
        )));
    }
    let min_confidence = as_f64(&value["min_confidence"], "min_confidence")
        .map_err(|_| bad_ready("min_confidence is not a finite number"))?;
    if min_confidence != config.min_confidence {
        return Err(bad_ready(format!(
            "min_confidence {min_confidence} does not match configured {}",
            config.min_confidence
        )));
    }
    let max_objects = as_u64(&value["max_objects"], "max_objects")
        .map_err(|_| bad_ready("max_objects is not an integer"))?;
    if max_objects != config.max_objects as u64 {
        return Err(bad_ready(format!(
            "max_objects {max_objects} does not match configured {}",
            config.max_objects
        )));
    }
    let max_dim =
        as_u64(&value["max_dim"], "max_dim").map_err(|_| bad_ready("max_dim is not an integer"))?;
    if max_dim != u64::from(MAX_DIM) {
        return Err(bad_ready(format!("max_dim {max_dim} is not {MAX_DIM}")));
    }
    let max_frame_bytes = as_u64(&value["max_frame_bytes"], "max_frame_bytes")
        .map_err(|_| bad_ready("max_frame_bytes is not an integer"))?;
    if max_frame_bytes != config.max_frame_bytes as u64 {
        return Err(bad_ready(format!(
            "max_frame_bytes {max_frame_bytes} does not match configured {}",
            config.max_frame_bytes
        )));
    }
    let network = value["network"].as_str().unwrap_or("");
    if network != "local_weights_only_downloads_disabled" {
        return Err(bad_ready(format!(
            "network policy {network:?} is not local_weights_only_downloads_disabled"
        )));
    }
    if value["cpu_fallback"].as_bool() != Some(false) {
        return Err(bad_ready("cpu_fallback must be boolean false"));
    }
    let load_ms = as_f64(&value["load_ms"], "load_ms")
        .map_err(|_| bad_ready("load_ms is not a finite number"))?;
    if load_ms < 0.0 {
        return Err(bad_ready("load_ms is negative"));
    }
    let Some(vram) = value["vram"].as_object() else {
        return Err(bad_ready("vram is not a JSON object"));
    };
    let budget_mib = vram
        .get("budget_mib")
        .and_then(Value::as_u64)
        .ok_or_else(|| bad_ready("vram.budget_mib is missing or not an integer"))?;
    if budget_mib != config.vram_budget_mib {
        return Err(bad_ready(format!(
            "vram.budget_mib {budget_mib} does not match configured budget {}",
            config.vram_budget_mib
        )));
    }
    for key in [
        "allocated_mib",
        "reserved_mib",
        "peak_allocated_mib",
        "free_mib",
        "total_mib",
        "free_mib_before_load",
    ] {
        require_number(vram, key, "vram")?;
    }
    let peak = require_number(vram, "peak_allocated_mib", "vram")?;
    let reserved = require_number(vram, "reserved_mib", "vram")?;
    if peak > budget_mib as f64 + BUDGET_EPS_MIB || reserved > budget_mib as f64 + BUDGET_EPS_MIB {
        return Err(bad_ready("vram peak/reserved is above the declared budget"));
    }
    let Some(warmup) = value["warmup"].as_object() else {
        return Err(bad_ready("warmup is not a JSON object"));
    };
    let runs = warmup
        .get("runs")
        .and_then(Value::as_u64)
        .ok_or_else(|| bad_ready("warmup.runs is missing or not an integer"))?;
    if runs == 0 {
        return Err(bad_ready("warmup.runs must be positive"));
    }
    for key in ["width", "height"] {
        let side = warmup
            .get(key)
            .and_then(Value::as_u64)
            .ok_or_else(|| bad_ready(format!("warmup.{key} is missing or not an integer")))?;
        if side != 320 {
            return Err(bad_ready(format!("warmup.{key} {side} is not 320")));
        }
    }
    require_number(warmup, "ms", "warmup")?;
    Ok(())
}

fn validate_startup_error(value: &Value) -> Result<(), DetectorError> {
    let bad =
        |why: &str| DetectorError::InvalidWorkerResponse(format!("malformed startup_error: {why}"));
    let Some(object) = value.as_object() else {
        return Err(bad("line is not a JSON object"));
    };
    for field in [
        "type",
        "protocol",
        "code",
        "message",
        "details",
        "cpu_fallback",
        "retry_local",
    ] {
        if !object.contains_key(field) {
            return Err(bad("missing required field"));
        }
    }
    let protocol = value["protocol"]
        .as_u64()
        .ok_or_else(|| bad("protocol is not an integer"))?;
    if protocol != u64::from(DETECTOR_PROTOCOL) {
        return Err(bad("protocol is not 1"));
    }
    let code = value["code"]
        .as_str()
        .ok_or_else(|| bad("code is not a string"))?;
    if !is_valid_code(code) {
        return Err(bad("code is empty, too long or contains unsafe characters"));
    }
    if value["message"].as_str().is_none() {
        return Err(bad("message is not a string"));
    }
    if !value["details"].is_object() {
        return Err(bad("details is not an object"));
    }
    if value["cpu_fallback"].as_bool() != Some(false) {
        return Err(bad("cpu_fallback must be boolean false"));
    }
    if value["retry_local"].as_bool() != Some(false) {
        return Err(bad("retry_local must be boolean false"));
    }
    Ok(())
}

fn check_exact_keys(value: &Value, allowed: &[&str], what: &str) -> Result<(), DetectorError> {
    let Some(object) = value.as_object() else {
        return Err(DetectorError::InvalidWorkerResponse(format!(
            "worker {what} is not a JSON object"
        )));
    };
    if let Some(extra) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(DetectorError::InvalidWorkerResponse(format!(
            "worker {what} has unexpected field {extra:?}"
        )));
    }
    if let Some(missing) = allowed.iter().find(|key| !object.contains_key(**key)) {
        return Err(DetectorError::InvalidWorkerResponse(format!(
            "worker {what} is missing field {missing:?}"
        )));
    }
    Ok(())
}

const OK_RESULT_KEYS: [&str; 11] = [
    "type",
    "status",
    "request_id",
    "generation",
    "expires_at_ms",
    "completed_at_ms",
    "width",
    "height",
    "objects",
    "latency_ms",
    "memory",
];
const EXPIRED_RESULT_KEYS: [&str; 7] = [
    "type",
    "status",
    "request_id",
    "generation",
    "expires_at_ms",
    "reason",
    "observed_at_ms",
];
const REFUSED_RESULT_KEYS: [&str; 9] = [
    "type",
    "status",
    "request_id",
    "generation",
    "expires_at_ms",
    "code",
    "message",
    "cpu_fallback",
    "retry_local",
];
const OBJECT_KEYS: [&str; 4] = ["label", "label_id", "confidence", "bbox"];
const MEMORY_KEYS: [&str; 5] = [
    "budget_mib",
    "peak_allocated_mib",
    "allocated_mib",
    "reserved_mib",
    "free_mib",
];

fn bad_result(why: impl Into<String>) -> DetectorError {
    DetectorError::InvalidWorkerResponse(format!("worker result: {}", why.into()))
}

fn parse_result(
    value: &Value,
    request: &DetectorRequest<'_>,
    config: &DetectorConfig,
) -> Result<DetectorOutcome, DetectorError> {
    if value.get("type").and_then(Value::as_str) != Some("result") {
        return Err(bad_result("type is not result"));
    }
    let echoed_id = value["request_id"]
        .as_str()
        .ok_or_else(|| bad_result("request_id is missing or not a string"))?;
    let echoed_generation = as_u64(&value["generation"], "generation")?;
    let echoed_expiry = as_u64(&value["expires_at_ms"], "expires_at_ms")?;
    if echoed_id != request.request_id
        || echoed_generation != request.generation
        || echoed_expiry != request.expires_at_ms
    {
        return Err(bad_result(
            "request_id/generation/expires_at_ms do not match the request",
        ));
    }
    match value["status"].as_str() {
        Some("ok") => parse_ok(value, request, config),
        Some("expired") => parse_expired(value, request),
        Some("refused") => parse_refused(value),
        Some(other) => Err(bad_result(format!("unknown status {other:?}"))),
        None => Err(bad_result("status is missing or not a string")),
    }
}

fn parse_ok(
    value: &Value,
    request: &DetectorRequest<'_>,
    config: &DetectorConfig,
) -> Result<DetectorOutcome, DetectorError> {
    check_exact_keys(value, &OK_RESULT_KEYS, "ok result")?;
    let width = u32::try_from(as_u64(&value["width"], "width")?)
        .map_err(|_| bad_result("width is out of range"))?;
    let height = u32::try_from(as_u64(&value["height"], "height")?)
        .map_err(|_| bad_result("height is out of range"))?;
    if width != request.frame.width || height != request.frame.height {
        return Err(bad_result("width/height do not match the request"));
    }
    let completed_at_ms = as_u64(&value["completed_at_ms"], "completed_at_ms")?;
    let latency_ms = as_f64(&value["latency_ms"], "latency_ms")?;
    if latency_ms < 0.0 {
        return Err(bad_result("latency_ms is negative"));
    }
    let memory = parse_memory(&value["memory"], config)?;
    let raw_objects = value["objects"]
        .as_array()
        .ok_or_else(|| bad_result("objects is not an array"))?;
    if raw_objects.len() > config.max_objects {
        return Err(bad_result(format!(
            "object count {} exceeds max_objects {}",
            raw_objects.len(),
            config.max_objects
        )));
    }
    let mut objects = Vec::with_capacity(raw_objects.len());
    let mut previous_confidence: Option<f64> = None;
    for (index, raw) in raw_objects.iter().enumerate() {
        let object = parse_object(raw, width, height, index)?;
        if let Some(previous) = previous_confidence
            && object.confidence > previous
        {
            return Err(bad_result(format!(
                "object {index} confidence {} exceeds the previous confidence {previous}; objects must be non-increasing (ties allowed)",
                object.confidence
            )));
        }
        previous_confidence = Some(object.confidence);
        objects.push(object);
    }
    if completed_at_ms >= request.expires_at_ms {
        // The protocol requires a successful response to be completed strictly
        // before expiry. This is a broken ok envelope, not a usable result.
        return Err(bad_result(
            "ok result completed_at_ms is not before expires_at_ms",
        ));
    }
    let now = wall_clock_ms();
    if now >= request.expires_at_ms {
        // Valid objects arrived too late to be usable: discard them and report
        // Expired. The worker is not poisoned for a delivery-time expiry.
        return Ok(DetectorOutcome::Expired {
            request_id: request.request_id.to_owned(),
            generation: request.generation,
            expires_at_ms: request.expires_at_ms,
            reason: "expired_on_delivery".to_owned(),
            observed_at_ms: Some(now),
        });
    }
    Ok(DetectorOutcome::Detected {
        request_id: request.request_id.to_owned(),
        generation: request.generation,
        expires_at_ms: request.expires_at_ms,
        width,
        height,
        objects,
        completed_at_ms,
        latency_ms,
        memory,
    })
}

fn parse_memory(value: &Value, config: &DetectorConfig) -> Result<DetectorMemory, DetectorError> {
    let Some(object) = value.as_object() else {
        return Err(bad_result("memory is not a JSON object"));
    };
    for key in MEMORY_KEYS {
        if !object.contains_key(key) {
            return Err(bad_result(format!("memory is missing field {key:?}")));
        }
    }
    let budget_mib = as_u64(&value["budget_mib"], "memory.budget_mib")?;
    if budget_mib != config.vram_budget_mib {
        return Err(bad_result(
            "memory.budget_mib does not match the configured budget",
        ));
    }
    let peak_allocated_mib = require_number(object, "peak_allocated_mib", "memory")?;
    let allocated_mib = require_number(object, "allocated_mib", "memory")?;
    let reserved_mib = require_number(object, "reserved_mib", "memory")?;
    let free_mib = require_number(object, "free_mib", "memory")?;
    if peak_allocated_mib > budget_mib as f64 + BUDGET_EPS_MIB
        || reserved_mib > budget_mib as f64 + BUDGET_EPS_MIB
    {
        return Err(bad_result(
            "worker reported memory above the declared VRAM budget",
        ));
    }
    Ok(DetectorMemory {
        budget_mib,
        peak_allocated_mib,
        allocated_mib,
        reserved_mib,
        free_mib,
    })
}

fn parse_object(
    raw: &Value,
    width: u32,
    height: u32,
    index: usize,
) -> Result<DetectedObject, DetectorError> {
    let bad_object = |why: String| bad_result(format!("object {index}: {why}"));
    let Some(object) = raw.as_object() else {
        return Err(bad_object("is not a JSON object".to_owned()));
    };
    if let Some(extra) = object
        .keys()
        .find(|key| !OBJECT_KEYS.contains(&key.as_str()))
    {
        return Err(bad_object(format!("has unexpected field {extra:?}")));
    }
    for key in OBJECT_KEYS {
        if !object.contains_key(key) {
            return Err(bad_object(format!("is missing field {key:?}")));
        }
    }
    let label = raw["label"]
        .as_str()
        .ok_or_else(|| bad_object("label is not a string".to_owned()))?;
    if label.is_empty() || label.chars().count() > MAX_LABEL_CHARS {
        return Err(bad_object("label is empty or too long".to_owned()));
    }
    let label_id_u64 = as_u64(&raw["label_id"], "label_id")
        .map_err(|_| bad_object("label_id is not a non-negative integer".to_owned()))?;
    let label_id = u32::try_from(label_id_u64)
        .map_err(|_| bad_object("label_id is outside the 91-slot COCO table".to_owned()))?;
    if PLACEHOLDER_LABEL_IDS.contains(&label_id) {
        return Err(bad_object(format!(
            "label_id {label_id} is a background/N/A placeholder slot"
        )));
    }
    let Some(expected_label) = COCO_CATEGORIES.get(label_id as usize) else {
        return Err(bad_object(format!(
            "label_id {label_id} is outside the 91-slot COCO table"
        )));
    };
    if *expected_label == "N/A" || *expected_label == "__background__" {
        return Err(bad_object(format!(
            "label_id {label_id} is a background/N/A placeholder slot"
        )));
    }
    if *expected_label != label {
        return Err(bad_object(format!(
            "label {label:?} does not match the pinned COCO label {expected_label:?} for label_id {label_id}"
        )));
    }
    let confidence = as_f64(&raw["confidence"], "confidence")
        .map_err(|_| bad_object("confidence is not a finite number".to_owned()))?;
    if !(0.0..=1.0).contains(&confidence) {
        return Err(bad_object(format!(
            "confidence {confidence} is outside [0, 1]"
        )));
    }
    let bbox_value = raw["bbox"]
        .as_array()
        .ok_or_else(|| bad_object("bbox is not an array".to_owned()))?;
    if bbox_value.len() != 4 {
        return Err(bad_object(format!(
            "bbox must contain exactly 4 coordinates, got {}",
            bbox_value.len()
        )));
    }
    let mut bbox = [0.0f64; 4];
    for (corner, value) in bbox_value.iter().enumerate() {
        bbox[corner] = as_f64(value, "bbox")
            .map_err(|_| bad_object("bbox coordinates must be finite numbers".to_owned()))?;
    }
    let [x1, y1, x2, y2] = bbox;
    let frame_width = width as f64;
    let frame_height = height as f64;
    if !(0.0 <= x1 && x1 < x2 && x2 <= frame_width && 0.0 <= y1 && y1 < y2 && y2 <= frame_height) {
        return Err(bad_object(format!(
            "bbox {bbox:?} must satisfy 0 <= x1 < x2 <= width and 0 <= y1 < y2 <= height in the {width}x{height} frame"
        )));
    }
    Ok(DetectedObject {
        label: label.to_owned(),
        label_id,
        confidence,
        bbox,
    })
}

fn parse_expired(
    value: &Value,
    request: &DetectorRequest<'_>,
) -> Result<DetectorOutcome, DetectorError> {
    check_exact_keys(value, &EXPIRED_RESULT_KEYS, "expired result")?;
    let reason = value["reason"]
        .as_str()
        .ok_or_else(|| bad_result("expired result reason is not a string"))?;
    if reason != "expired_before_inference" && reason != "expired_after_inference" {
        return Err(bad_result(format!(
            "expired result has unknown reason {reason:?}"
        )));
    }
    let observed_at_ms = as_u64(&value["observed_at_ms"], "observed_at_ms")?;
    if observed_at_ms < request.expires_at_ms {
        return Err(bad_result(
            "expired result observed_at_ms is before expires_at_ms",
        ));
    }
    Ok(DetectorOutcome::Expired {
        request_id: request.request_id.to_owned(),
        generation: request.generation,
        expires_at_ms: request.expires_at_ms,
        reason: reason.to_owned(),
        observed_at_ms: Some(observed_at_ms),
    })
}

fn parse_refused(value: &Value) -> Result<DetectorOutcome, DetectorError> {
    check_exact_keys(value, &REFUSED_RESULT_KEYS, "refused result")?;
    let code = value["code"]
        .as_str()
        .ok_or_else(|| bad_result("refused result code is not a string"))?;
    if !is_valid_code(code) {
        return Err(bad_result(
            "refused result code is empty, too long or contains unsafe characters",
        ));
    }
    let message = value["message"]
        .as_str()
        .ok_or_else(|| bad_result("refused result message is not a string"))?;
    if value["cpu_fallback"].as_bool() != Some(false) {
        return Err(bad_result("refused result must report cpu_fallback=false"));
    }
    if value["retry_local"].as_bool() != Some(false) {
        return Err(bad_result("refused result must report retry_local=false"));
    }
    Err(DetectorError::Refused {
        code: code.to_owned(),
        message: bounded_text(message, MAX_ERROR_MESSAGE_CHARS),
    })
}

#[cfg(test)]
fn base64_encode(data: &[u8]) -> String {
    base64_encode_cancellable(data, None).expect("uncancellable base64 encoding cannot fail")
}

/// Standard padded base64, polling cancel every ENCODING_CANCEL_STRIDE_CHUNKS
/// input chunks (12 KiB) so a large frame does not delay cancellation until
/// after the whole request has been encoded and handed to the writer thread.
fn base64_encode_cancellable(
    data: &[u8],
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<String, DetectorError> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for (index, chunk) in data.chunks(3).enumerate() {
        if index % ENCODING_CANCEL_STRIDE_CHUNKS == 0 && cancel.is_some_and(|probe| probe()) {
            return Err(DetectorError::Cancelled);
        }
        let a = chunk[0];
        let b = if chunk.len() > 1 { chunk[1] } else { 0 };
        let c = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b & 0x0f) << 2) | (c >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(c & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        let sample: Vec<u8> = (0u16..=255).map(|value| value as u8).collect();
        assert_eq!(
            base64_encode(&sample),
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+/w=="
        );
    }

    #[test]
    fn wall_clock_is_plausible_epoch_ms() {
        assert!(wall_clock_ms() > 1_700_000_000_000);
    }

    #[test]
    fn coco_table_has_91_slots_and_80_valid_classes() {
        assert_eq!(COCO_CATEGORIES.len(), 91);
        let valid = COCO_CATEGORIES
            .iter()
            .enumerate()
            .filter(|(index, label)| {
                !PLACEHOLDER_LABEL_IDS.contains(&(*index as u32))
                    && **label != "N/A"
                    && **label != "__background__"
            })
            .count();
        assert_eq!(valid, CLASSES_COUNT);
        assert_eq!(COCO_CATEGORIES[0], "__background__");
        assert_eq!(COCO_CATEGORIES[1], "person");
        assert_eq!(COCO_CATEGORIES[77], "cell phone");
        assert_eq!(COCO_CATEGORIES[84], "book");
        assert_eq!(COCO_CATEGORIES[85], "clock");
        assert_eq!(COCO_CATEGORIES[90], "toothbrush");
        for id in PLACEHOLDER_LABEL_IDS {
            let label = COCO_CATEGORIES[id as usize];
            assert!(
                label == "N/A" || label == "__background__",
                "placeholder slot {id} is {label:?}"
            );
        }
    }

    #[test]
    fn cuda_device_requires_explicit_numeric_index() {
        assert_eq!(parse_cuda_device("cuda"), None);
        assert_eq!(parse_cuda_device("cuda:0"), Some(0));
        assert_eq!(parse_cuda_device("cuda:12"), Some(12));
        assert_eq!(parse_cuda_device("cudafake:0"), None);
        assert_eq!(parse_cuda_device("cuda:"), None);
        assert_eq!(parse_cuda_device("cuda:abc"), None);
        assert_eq!(parse_cuda_device("cuda:-1"), None);
        assert_eq!(parse_cuda_device("cpu"), None);
        assert_eq!(parse_cuda_device(""), None);
    }

    #[test]
    fn late_wakeup_line_is_a_timeout_not_success_for_startup_and_detect() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let max = 1024usize;
        for phase in ["startup", "detect"] {
            let past = Instant::now() - Duration::from_millis(1);
            let err = resolve_read_event(
                ReadEvent::Line(br#"{"type":"ready"}"#.to_vec()),
                past,
                10,
                phase,
                None,
                max,
            )
            .expect_err("a line received after the deadline must not be accepted");
            match err {
                DetectorError::Timeout {
                    phase: got_phase,
                    timeout_ms,
                } => {
                    assert_eq!(got_phase, phase);
                    assert_eq!(timeout_ms, 10);
                }
                other => panic!("expected Timeout for late {phase} line, got {other:?}"),
            }
            let err = resolve_read_event(
                ReadEvent::TooLong { bytes: 5000 },
                past,
                10,
                phase,
                None,
                max,
            )
            .expect_err("an over-limit report received after the deadline is also late");
            assert!(
                matches!(err, DetectorError::Timeout { phase: got_phase, .. } if got_phase == phase),
                "late TooLong in {phase}: {err:?}"
            );

            let calls = AtomicUsize::new(0);
            let cancel_on_first_poll = || calls.fetch_add(1, Ordering::SeqCst) == 0;
            let err = resolve_read_event(
                ReadEvent::Line(b"late but cancelled".to_vec()),
                Instant::now() + Duration::from_secs(1),
                10,
                phase,
                Some(&cancel_on_first_poll),
                max,
            )
            .expect_err("cancel after receive must win");
            assert_eq!(err, DetectorError::Cancelled);

            let line = resolve_read_event(
                ReadEvent::Line(b"fresh".to_vec()),
                Instant::now() + Duration::from_secs(1),
                10,
                phase,
                None,
                max,
            )
            .expect("a fresh in-time line is accepted");
            assert_eq!(line, b"fresh");
            let err = resolve_read_event(
                ReadEvent::TooLong { bytes: 5000 },
                Instant::now() + Duration::from_secs(1),
                10,
                phase,
                None,
                max,
            )
            .expect_err("an in-time over-limit line is an invalid response");
            assert!(
                matches!(&err, DetectorError::InvalidWorkerResponse(message) if message.contains("exceeds max_response_bytes 1024")),
                "in-time TooLong in {phase}: {err:?}"
            );
        }
    }

    #[test]
    fn base64_encoding_polls_cancel_during_large_frames() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let data = vec![0u8; 30_000]; // 10,000 chunks: polls at chunks 0, 4096, 8192
        let calls = AtomicUsize::new(0);
        let cancel_on_second_poll = || calls.fetch_add(1, Ordering::SeqCst) >= 1;
        let err = base64_encode_cancellable(&data, Some(&cancel_on_second_poll))
            .expect_err("a cancellation flipped during encoding must abort it");
        assert_eq!(err, DetectorError::Cancelled);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "encoding itself polls cancel, not only the pre/post checks"
        );
        let calls = AtomicUsize::new(0);
        let never = || {
            calls.fetch_add(1, Ordering::SeqCst);
            false
        };
        let encoded = base64_encode_cancellable(&data, Some(&never)).expect("no cancel");
        assert_eq!(encoded.len(), data.len().div_ceil(3) * 4);
        assert!(
            calls.load(Ordering::SeqCst) >= 3,
            "polls at 0, 4096 and 8192"
        );
    }

    #[test]
    fn child_environment_drops_secrets_and_python_import_hooks() {
        let parent: Vec<(OsString, OsString)> = [
            ("PATH", "C:\\runtime"),
            ("SystemRoot", "C:\\Windows"),
            ("CUDA_VISIBLE_DEVICES", "0"),
            ("CUDA_PATH_V12_6", "C:\\CUDA"),
            ("TORCH_HOME", "D:\\torch-cache"),
            ("DEEPSEEK_API_KEY", "sk-secret"),
            ("OPENAI_API_KEY", "sk-secret"),
            ("HF_TOKEN", "hf-secret"),
            ("HTTP_PROXY", "http://user:pass@proxy"),
            ("PYTHONPATH", "C:\\attacker"),
            ("PYTHONSTARTUP", "C:\\attacker.py"),
            ("PYTHONHOME", "C:\\other-python"),
            ("PYTHONUSERBASE", "C:\\other-site"),
            ("PYTHONIOENCODING", "evil-encoding"),
            ("PYTHONUTF8", "0"),
            ("CARGO_MANIFEST_DIR", "C:\\repo"),
            ("RUSTUP_HOME", "C:\\rust"),
            (
                "HR_LOCAL_DETECTOR_TEST_SECRET_CANARY",
                "should-never-reach-the-child",
            ),
        ]
        .into_iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect();
        let child = child_environment_pairs(parent);
        let get = |name: &str| {
            child
                .iter()
                .filter(|(key, _)| key == name)
                .map(|(_, value)| value.to_str().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(get("PATH"), vec!["C:\\runtime"]);
        assert_eq!(get("SystemRoot"), vec!["C:\\Windows"]);
        assert_eq!(get("CUDA_VISIBLE_DEVICES"), vec!["0"]);
        assert_eq!(get("CUDA_PATH_V12_6"), vec!["C:\\CUDA"]);
        assert_eq!(get("TORCH_HOME"), vec!["D:\\torch-cache"]);
        assert_eq!(
            get("PYTHONIOENCODING"),
            vec!["utf-8"],
            "bridge setting wins"
        );
        assert_eq!(get("PYTHONUTF8"), vec!["1"], "bridge setting wins");
        for secret in [
            "DEEPSEEK_API_KEY",
            "OPENAI_API_KEY",
            "HF_TOKEN",
            "HTTP_PROXY",
            "PYTHONPATH",
            "PYTHONSTARTUP",
            "PYTHONHOME",
            "PYTHONUSERBASE",
            "CARGO_MANIFEST_DIR",
            "RUSTUP_HOME",
            "HR_LOCAL_DETECTOR_TEST_SECRET_CANARY",
        ] {
            assert!(
                get(secret).is_empty(),
                "{secret} must not reach the worker child"
            );
        }
    }
}
