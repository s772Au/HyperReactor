//! The Trigger configuration tree.
//!
//! Field names match the canonical paths of `docs/ARCHITECTURE.md` section 3
//! one to one. The tree is plain data: no clocks, no I/O, no kernel state.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;

use super::field::{FieldPath, Segment};

/// Program id of the in-process Kernel Program (same value as `entries::KERNEL_ID`).
pub const KERNEL_PROGRAM_ID: u64 = crate::entries::KERNEL_ID;

/// Encoding names accepted by `capture.feeds[*].formats` (`docs/ARCHITECTURE.md` section 10).
pub const ENCODINGS: &[&str] = &[
    "raw", "flow", "rgb", "rank", "slit", "boxes", "glyph", "trail", "grid",
];

/// Lifecycle verbs a round may emit (`docs/ARCHITECTURE.md` section 3).
pub const LIFECYCLE_VERBS: &[&str] = &[
    "fire", "renew", "pause", "resume", "stop", "delete", "copy", "new",
];

/// Builtin guard parameters: name and the only accepted value.
pub const BUILTIN_GUARDS: &[(&str, &str)] = &[("foreground_window", "unchanged"), ("target_visible", "true")];

macro_rules! contract_enum {
    (
        $(#[$meta:meta])*
        $name:ident { $($variant:ident => $text:literal),+ $(,)? } default $default:ident
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            /// Every accepted JSON spelling. The registry borrows this slice.
            pub const VALUES: &'static [&'static str] = &[$($text),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            pub fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::$default
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

contract_enum! {
    /// Management ceiling, independent of effort and latency.
    Ring {
        System => "system",
        Supervisor => "supervisor",
        Reactor => "reactor",
    } default Reactor
}

contract_enum! {
    /// Who may manage the instance.
    Scope {
        Shared => "shared",
        Private => "private",
    } default Shared
}

contract_enum! {
    /// When a round starts.
    SourceKind {
        Once => "once",
        Periodic => "periodic",
        Condition => "condition",
        Signal => "signal",
        External => "external",
        FrameChange => "frame_change",
    } default Once
}

contract_enum! {
    /// Which transition of the condition starts a round.
    Edge {
        Rising => "rising",
        Falling => "falling",
        Both => "both",
    } default Rising
}

contract_enum! {
    /// What to do with periodic slots that were missed.
    Missed {
        Skip => "skip",
        Coalesce => "coalesce",
        CatchUp => "catch_up",
    } default Skip
}

contract_enum! {
    /// Which model quota pool the Trigger draws from.
    RpmClass {
        Shared => "shared",
        Reserved => "reserved",
        Voice => "voice",
    } default Shared
}

contract_enum! {
    /// What a round executes.
    TargetKind {
        Llm => "llm",
        Program => "program",
        Macro => "macro",
    } default Llm
}

contract_enum! {
    /// Per-Trigger event queue policy of a program target.
    Policy {
        Inherit => "inherit",
        Latest => "latest",
        Ordered => "ordered",
        Parallel => "parallel",
        Exclusive => "exclusive",
    } default Inherit
}

contract_enum! {
    /// Reasoning effort requested from the model.
    Effort {
        None => "none",
        Low => "low",
        Medium => "medium",
        High => "high",
        Xhigh => "xhigh",
        Max => "max",
    } default None
}

// Keep the wire-facing contract enums as the single conversion source for
// host/runtime policy values. Callers should use `into()` instead of carrying
// parallel match tables for the same stable variants.
impl From<crate::Ring> for Ring {
    fn from(ring: crate::Ring) -> Self {
        match ring {
            crate::Ring::System => Self::System,
            crate::Ring::Supervisor => Self::Supervisor,
            crate::Ring::Reactor => Self::Reactor,
        }
    }
}

impl From<Ring> for crate::Ring {
    fn from(ring: Ring) -> Self {
        match ring {
            Ring::System => Self::System,
            Ring::Supervisor => Self::Supervisor,
            Ring::Reactor => Self::Reactor,
        }
    }
}

impl From<crate::inference::Effort> for Effort {
    fn from(effort: crate::inference::Effort) -> Self {
        match effort {
            crate::inference::Effort::None => Self::None,
            crate::inference::Effort::Low => Self::Low,
            crate::inference::Effort::Medium => Self::Medium,
            crate::inference::Effort::High => Self::High,
            crate::inference::Effort::Xhigh => Self::Xhigh,
            crate::inference::Effort::Max => Self::Max,
        }
    }
}

impl From<Effort> for crate::inference::Effort {
    fn from(effort: Effort) -> Self {
        match effort {
            Effort::None => Self::None,
            Effort::Low => Self::Low,
            Effort::Medium => Self::Medium,
            Effort::High => Self::High,
            Effort::Xhigh => Self::Xhigh,
            Effort::Max => Self::Max,
        }
    }
}

contract_enum! {
    /// Output protocol of a model round.
    Protocol {
        Functions => "functions",
        Compact => "compact",
        Symbols => "symbols",
    } default Functions
}

impl From<crate::inference::Protocol> for Protocol {
    fn from(protocol: crate::inference::Protocol) -> Self {
        match protocol {
            crate::inference::Protocol::Functions => Self::Functions,
            crate::inference::Protocol::Compact => Self::Compact,
            crate::inference::Protocol::Symbols => Self::Symbols,
        }
    }
}

impl From<Protocol> for crate::inference::Protocol {
    fn from(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Functions => Self::Functions,
            Protocol::Compact => Self::Compact,
            Protocol::Symbols => Self::Symbols,
        }
    }
}

contract_enum! {
    /// Whether the provider's tool search may be used.
    ToolSearch {
        Off => "off",
        On => "on",
    } default Off
}

contract_enum! {
    /// Kind of an injected input block.
    BlockKind {
        Text => "text",
        Image => "image",
        Video => "video",
        Audio => "audio",
        Timing => "timing",
        Tools => "tools",
        Program => "program",
        Receipts => "receipts",
        Sql => "sql",
    } default Text
}

contract_enum! {
    /// When an input is sampled.
    SampleAt {
        Event => "event",
        Latest => "latest",
        History => "history",
        Reference => "reference",
    } default Latest
}

contract_enum! {
    /// Pixel space of a capture feed.
    Scale {
        Css => "css",
        Device => "device",
    } default Device
}

contract_enum! {
    /// Provider-side image detail level.
    Detail {
        Low => "low",
        High => "high",
    } default High
}

contract_enum! {
    /// Kind of a final check bound to a Trigger.
    GuardKind {
        Builtin => "builtin",
        Program => "program",
    } default Builtin
}

contract_enum! {
    /// What keeps a Trigger running after a normal round.
    RenewMode {
        Explicit => "explicit",
        Auto => "auto",
        Once => "once",
    } default Explicit
}

/// The whole editable configuration of one Trigger instance.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TriggerConfig {
    pub identity: Identity,
    pub source: SourceConfig,
    pub schedule: Schedule,
    pub limits: Limits,
    pub target: TargetConfig,
    pub inference: Inference,
    pub context: Context,
    pub input: Input,
    pub capture: Capture,
    pub output: Output,
    pub validity: Validity,
    pub lifecycle: Lifecycle,
}

impl TriggerConfig {
    /// The tree as JSON. Every leaf is present, `None` is `null`.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("trigger config is plain data")
    }

    /// Rebuild the tree from JSON. Unknown fields are rejected.
    pub fn from_value(value: &Value) -> Result<Self, serde_json::Error> {
        Self::deserialize(value)
    }

    /// Value of one leaf addressed by a concrete path.
    pub fn leaf(&self, path: &FieldPath) -> Option<Value> {
        match path.segments().first() {
            Some(Segment::Name(name)) => path.get(&self.project(|part| part == name)).cloned(),
            _ => path.get(&self.to_value()).cloned(),
        }
    }

    /// `schedule.max_inflight` or the default of `docs/ARCHITECTURE.md` section 5:
    /// 4 for a periodic model Trigger, 1 for everything else.
    pub fn effective_max_inflight(&self) -> u32 {
        self.schedule.max_inflight.unwrap_or_else(|| {
            if self.source.kind == SourceKind::Periodic && self.target.kind == TargetKind::Llm {
                4
            } else {
                1
            }
        })
    }

    /// True when at least one of fires and expiry bounds the instance.
    pub fn is_bounded(&self) -> bool {
        self.limits.max_fires.is_some() || self.limits.expires_at_us.is_some()
    }

    /// The element a delta appends to a list of objects, as JSON. Optional
    /// objects inside it stay absent.
    pub fn default_list_element(path: &FieldPath) -> Option<Value> {
        let element = match path.segments() {
            [Segment::Name(root), Segment::Name(leaf)] => match (root.as_str(), leaf.as_str()) {
                ("input", "blocks") => serde_json::to_value(BlockSpec::default()),
                ("capture", "feeds") => serde_json::to_value(FeedSpec::default()),
                ("validity", "guards") => serde_json::to_value(GuardSpec::default()),
                _ => return None,
            },
            _ => return None,
        };
        element.ok()
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Identity {
    /// Runtime assigned: `T1` for the first generation, `T1.2` after slot reuse.
    pub id: String,
    pub ring: Ring,
    pub owner: String,
    pub scope: Scope,
    pub group: Option<String>,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourceConfig {
    pub kind: SourceKind,
    /// Absolute host monotonic milliseconds, `once` only.
    pub at_ms: Option<u64>,
    /// Absolute host monotonic milliseconds of the first slot, `periodic` only.
    pub first_ms: Option<u64>,
    pub period_ms: Option<u64>,
    pub jitter_ms: Option<u64>,
    pub condition: Option<ConditionSpec>,
    pub signal: Option<SignalSpec>,
    pub external: Option<ExternalSpec>,
    pub frame_change: Option<FrameChangeSpec>,
    /// `Some(true)` on a signal source: the endpoint takes handle-addressed
    /// calls only. A named broadcast skips it while it is still matching, so
    /// nothing is charged. Absent and `null` mean `false`.
    pub call_only: Option<bool>,
}

impl SourceConfig {
    /// Whether this is a signal endpoint that takes handle-addressed calls only.
    pub fn is_call_only(&self) -> bool {
        self.kind == SourceKind::Signal && self.call_only == Some(true)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConditionSpec {
    pub r#ref: String,
    pub edge: Edge,
    pub cooldown_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SignalSpec {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExternalSpec {
    pub channel: String,
}

/// Change-driven local capture source (P07/G-18). `feed` references one of
/// this Trigger's `capture.feeds[*].id`; the optional timings default to the
/// shipped local watcher policy. Pixel thresholds are implementation policy
/// in `change.rs`, not these contract fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FrameChangeSpec {
    pub feed: u32,
    pub settle_ms: u64,
    pub max_wait_ms: u64,
    pub cooldown_ms: u64,
    pub noise_filter: crate::change::NoiseFilter,
}

impl Default for FrameChangeSpec {
    fn default() -> Self {
        Self {
            feed: 0,
            settle_ms: 150,
            max_wait_ms: 600,
            cooldown_ms: 100,
            noise_filter: crate::change::NoiseFilter::Standard,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Schedule {
    /// Higher fires first among due Triggers.
    pub priority: u8,
    pub missed: Missed,
    pub max_inflight: Option<u32>,
    pub max_catch_up: Option<u32>,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            priority: 1,
            missed: Missed::default(),
            max_inflight: None,
            max_catch_up: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub max_fires: Option<u32>,
    /// Absolute host monotonic microseconds.
    pub expires_at_us: Option<u64>,
    pub budget: Budget,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    pub rpm_class: RpmClass,
    pub burst: Option<u32>,
    /// Lifetime of the temporary raise; unset whenever `burst` is unset.
    pub burst_ttl_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TargetConfig {
    pub kind: TargetKind,
    pub program: Option<ProgramRef>,
    pub policy: Policy,
    pub exclusive_instance: bool,
    pub r#macro: Option<MacroRef>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProgramRef {
    /// Compiled revision id chosen by the trusted host; `KERNEL_PROGRAM_ID` for Kernel Programs.
    pub id: u64,
    pub version: Option<u64>,
    pub function: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MacroRef {
    pub id: u64,
    pub version: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Inference {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub effort: Effort,
    pub protocol: Protocol,
    pub max_output: Option<u32>,
    pub target_ttfa_ms: Option<u32>,
    pub tool_search: ToolSearch,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Context {
    /// `base`, `self`, `T<n>[.<g>]`, `C<digits>` or `node:<id>`.
    pub anchor: String,
    pub follow: bool,
    /// Rewind to the anchor after this many commits.
    pub rewind_after: Option<u64>,
    pub rewind_gate: RewindGate,
    pub edit: Vec<EditOp>,
}

impl Default for Context {
    fn default() -> Self {
        Self {
            anchor: "base".to_string(),
            follow: true,
            rewind_after: None,
            rewind_gate: RewindGate::default(),
            edit: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RewindGate {
    pub tokens: Option<u64>,
    pub bytes: Option<u64>,
    pub turns: Option<u64>,
}

/// One context edit. Same JSON shape as the archive operation:
/// `{"Keep":1}`, `{"Delete":2}`, `{"Edit":[4,"text"]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditOp {
    Keep(u64),
    Delete(u64),
    Edit(u64, String),
}

impl EditOp {
    /// Number of original units the operation consumes.
    pub fn count(&self) -> u64 {
        match self {
            Self::Keep(n) | Self::Delete(n) | Self::Edit(n, _) => *n,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Input {
    pub blocks: Vec<BlockSpec>,
    pub tools: Tools,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BlockSpec {
    pub kind: BlockKind,
    /// Content of a `text` block.
    pub text: String,
    /// Feed or program that supplies the block.
    pub source: Option<String>,
    pub params: Map<String, Value>,
    pub preroll_ms: u64,
    pub sample_at: SampleAt,
    pub max_age_ms: Option<u64>,
    pub enabled: bool,
}

impl Default for BlockSpec {
    fn default() -> Self {
        Self {
            kind: BlockKind::default(),
            text: String::new(),
            source: None,
            params: Map::new(),
            preroll_ms: 0,
            sample_at: SampleAt::default(),
            max_age_ms: None,
            enabled: true,
        }
    }
}

impl BlockSpec {
    /// Opt-in floor on fresh media carried by the final request. Non-media
    /// blocks keep their own parameter namespace.
    pub(crate) fn min_media_items(&self) -> Result<Option<u32>, &'static str> {
        if !matches!(self.kind, BlockKind::Image | BlockKind::Video | BlockKind::Audio) {
            return Ok(None);
        }
        self.params.get("min_media_items").map(|value| {
            value.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n > 0)
                .ok_or("expected a positive 32-bit count of frames or audio clips")
        }).transpose()
    }

    /// Blocks whose data comes from a feed or a program.
    pub fn needs_source(&self) -> bool {
        !matches!(self.kind, BlockKind::Text | BlockKind::Timing | BlockKind::Tools)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Tools {
    /// Carry the shared core tools at the head of the request.
    pub core: bool,
    /// Tail tool names injected for this Trigger.
    pub tail: Vec<String>,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            core: true,
            tail: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Capture {
    pub feeds: Vec<FeedSpec>,
    pub budget: CaptureBudget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeedSpec {
    pub id: u32,
    pub roi: Option<Roi>,
    pub scale: Scale,
    pub window: FeedWindow,
    pub formats: Vec<String>,
    pub quality: u8,
    pub detail: Detail,
    pub max_frames: u32,
    pub max_bytes: u64,
}

impl Default for FeedSpec {
    /// The media draft rendered at most 64 decoded frames and 192 MiB per job.
    fn default() -> Self {
        Self {
            id: 0,
            roi: None,
            scale: Scale::default(),
            window: FeedWindow::default(),
            formats: vec!["raw".to_string()],
            quality: 90,
            detail: Detail::default(),
            max_frames: 64,
            max_bytes: 192 * 1024 * 1024,
        }
    }
}

/// Physical pixels, left/top inclusive, right/bottom exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Roi {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// Exactly one window mode is set. Times are host monotonic milliseconds;
/// a negative value counts backwards from the fire time.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeedWindow {
    pub latest: Option<LatestWindow>,
    pub at_ms: Option<i64>,
    pub range_ms: Option<[i64; 2]>,
    pub fps: Option<f64>,
    pub preroll_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LatestWindow {
    pub count: u32,
    pub max_age_ms: u64,
}

impl Default for LatestWindow {
    /// The browser host's preroll queue took at most two frames from the last second.
    fn default() -> Self {
        Self {
            count: 2,
            max_age_ms: 1000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureBudget {
    pub max_images: Option<u32>,
    pub max_bytes: Option<u64>,
    pub max_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Output {
    pub actions: Vec<String>,
    pub macros: Vec<String>,
    pub lifecycle: Vec<String>,
    pub free_text: bool,
    pub max_actions: u32,
}

impl Output {
    /// Empty means no output restriction. Live rights are checked separately.
    pub(crate) fn permits_lifecycle(&self, verb: &str) -> bool {
        self.lifecycle.is_empty() || self.lifecycle.iter().any(|allowed| allowed == verb)
    }
}

impl Default for Output {
    fn default() -> Self {
        Self {
            actions: Vec::new(),
            macros: Vec::new(),
            lifecycle: Vec::new(),
            free_text: true,
            max_actions: 128,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Validity {
    pub max_age_ms: Option<u64>,
    pub skip_after_newer_success: bool,
    pub guards: Vec<GuardSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuardSpec {
    pub kind: GuardKind,
    /// Action entry the check binds to; `*` binds every entry.
    pub entry: String,
    pub params: Map<String, Value>,
}

impl Default for GuardSpec {
    fn default() -> Self {
        Self {
            kind: GuardKind::default(),
            entry: "*".to_string(),
            params: Map::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Lifecycle {
    pub enabled: bool,
    pub renew_mode: RenewMode,
    /// The instance is the confirmation round scheduled after a silent source.
    pub grace: bool,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            enabled: true,
            renew_mode: RenewMode::default(),
            grace: false,
        }
    }
}
