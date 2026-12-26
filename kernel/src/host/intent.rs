//! Model intents: the single vocabulary that every protocol parser produces
//! and that the round executor turns into effects, management commands,
//! signals, replies, context edits or round termination.
//!
//! A parser never decides permissions, freshness or final validation. It only
//! turns well-formed model output into intents, numbers them and rejects
//! malformed input. See `docs/ARCHITECTURE.md` section 6 and `docs/PROTOCOLS.md`.
//!
//! Owned by task T05a. See `docs/ARCHITECTURE.md` section 6.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum number of model-issued commands in one round. The end marker that
/// the transport completion produces is not a command and is not counted.
pub const MAX_INTENTS: usize = 128;
/// Maximum raw size of one command, in bytes.
pub const MAX_INTENT_BYTES: usize = 64 * 1024;

/// One numbered intent. `seq` starts at 1 and increases by one for every
/// intent of the round, in the order the parsers seal them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Intent {
    pub seq: u64,
    pub kind: IntentKind,
}

impl Intent {
    pub fn seq(&self) -> u64 {
        self.seq
    }
    pub fn effect(&self) -> Option<&Effect> {
        match &self.kind {
            IntentKind::Effect(e) => Some(e),
            _ => None,
        }
    }
}

/// What the model asked for. Nothing here is authorized yet.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum IntentKind {
    /// A device effect.
    Effect(Effect),
    /// Active-view control (G-17): raw, unvalidated `view` tool arguments.
    /// The host validates them against the Trigger's `view` policy and bounds;
    /// the parser does not decide permissions or ranges.
    View(serde_json::Value),
    /// Read-only provenance query (P06/G-16): raw Functions trace arguments.
    /// The host validates the bounded JSON ops, permissions and limits before
    /// reading anything; the parser never grants or mutates state.
    Trace(serde_json::Value),
    /// A Trigger management command. The raw `tg` text is parsed and executed
    /// by later tasks; the parser never interprets it.
    Manage { tg: String },
    /// Run a macro published for this round. `id` is its published name: a
    /// decimal number in Compact, a code in the JSON command mode.
    Macro { id: String, args: Vec<Value> },
    /// Publish (or, with no steps, withdraw) a macro on a target.
    Define {
        target: String,
        code: String,
        steps: Vec<Value>,
    },
    /// Publish a full versioned macro definition, optionally binding a
    /// character for a lower-Ring Trigger and granting it use.
    Publish { spec: Value },
    /// Emit a signal to a named target.
    Signal { to: String, payload: Value },
    /// Call a named entry and wait for one reply.
    Call { to: String, args: Value },
    /// Answer the call this round was invoked by.
    Reply { value: Value },
    /// Edit the context branch. Operations share one zero-based cursor.
    Edit(Vec<EditOp>),
    /// A read-only query over the archive.
    Sql { query: String, args: Vec<Value> },
    /// Run a host-registered program, optionally one of its named entries.
    Program {
        program: String,
        function: Option<String>,
        args: Vec<Value>,
    },
    /// Visible text that is never executed.
    Text(String),
    /// A barrier: everything sealed before it must reach a terminal state
    /// before anything sealed after it may start.
    Wait,
    /// The round ends here.
    End,
    /// Renew the source Trigger.
    Renew,
}

/// A device effect. The executor maps it onto an adapter request or a kernel
/// builtin; it re-checks rights, resources, freshness and final validation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Effect {
    pub op: Op,
    pub target: Target,
    pub text: Option<String>,
    /// Number of distinct candidates to act on. Only `Op::Any` carries it.
    pub count: Option<u32>,
    /// The window a focus change or a virtual click applies to.
    pub window: Option<u64>,
    /// Restore the previous pointer position or focus after the round.
    pub restore: bool,
    /// Sealed intents of this round that must succeed first.
    pub after: Vec<u64>,
    /// Resource classes this effect occupies: the classes `op` always needs,
    /// plus every class the command declared explicitly.
    pub resources: Vec<Resource>,
    /// Resource classes declared explicitly that `op` does not already need.
    /// These are the classes that become coarse kernel class leases: the
    /// required classes above stay represented by the action's own claim, so
    /// a plain effect never occupies a whole class. Kept separate because the
    /// merged `resources` list cannot tell the two apart.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_resources: Vec<Resource>,
}

impl Effect {
    /// An effect without dependencies that occupies exactly the classes `op` needs.
    pub fn new(op: Op, target: Target, text: Option<String>, count: Option<u32>) -> Self {
        Self {
            op,
            target,
            text,
            count,
            window: None,
            restore: false,
            after: Vec::new(),
            resources: op.resources().to_vec(),
            extra_resources: Vec::new(),
        }
    }
}

/// Device operation. The first fourteen names are adapter `act.op` values
/// (`docs/ARCHITECTURE.md` section 7 as revised by the Lead: `act.op` also
/// carries `hold_key`, `hold_button`, `focus` and `virtual_click`, and the
/// request also carries the optional `window` and `restore` fields).
/// `speak`, `display`, `announce` and `capture` are kernel builtins; `any`
/// and `track` select the target before the effect starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Click,
    DblClick,
    Fill,
    Press,
    KeyDown,
    KeyUp,
    Move,
    Drag,
    Scroll,
    Hover,
    HoldKey,
    HoldButton,
    Focus,
    VirtualClick,
    Speak,
    Display,
    Announce,
    Capture,
    Any,
    Track,
}

impl Op {
    pub const ALL: &'static [Self] = &[
        Self::Click,
        Self::DblClick,
        Self::Fill,
        Self::Press,
        Self::KeyDown,
        Self::KeyUp,
        Self::Move,
        Self::Drag,
        Self::Scroll,
        Self::Hover,
        Self::HoldKey,
        Self::HoldButton,
        Self::Focus,
        Self::VirtualClick,
        Self::Speak,
        Self::Display,
        Self::Announce,
        Self::Capture,
        Self::Any,
        Self::Track,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::DblClick => "dblclick",
            Self::Fill => "fill",
            Self::Press => "press",
            Self::KeyDown => "key_down",
            Self::KeyUp => "key_up",
            Self::Move => "move",
            Self::Drag => "drag",
            Self::Scroll => "scroll",
            Self::Hover => "hover",
            Self::HoldKey => "hold_key",
            Self::HoldButton => "hold_button",
            Self::Focus => "focus",
            Self::VirtualClick => "virtual_click",
            Self::Speak => "speak",
            Self::Display => "display",
            Self::Announce => "announce",
            Self::Capture => "capture",
            Self::Any => "any",
            Self::Track => "track",
        }
    }

    /// Resource classes every effect of this kind occupies. A command may
    /// declare more, never fewer.
    pub const fn resources(self) -> &'static [Resource] {
        use Resource::{Hid, Hud, View, Virtual, Voice};
        match self {
            Self::Speak => &[Voice],
            Self::Display => &[Hud],
            Self::Announce => &[Voice, Hud],
            Self::Capture => &[View],
            Self::VirtualClick => &[Virtual],
            // The candidate set and the tracked target are read from the view.
            Self::Any | Self::Track => &[Hid, View],
            // Focus is exclusive with physical HID, as in the kernel.
            _ => &[Hid],
        }
    }
}

/// What an effect acts on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// No target: the focused element, the current pointer position or the
    /// output channel itself.
    None,
    /// A point in the coordinate system the round was given.
    Point { x: i32, y: i32 },
    /// A 1-based object number in the observation the round was given.
    Object { id: u64 },
    /// An object number whose position is re-checked before the effect.
    Track { id: u64, method: TrackMethod },
    /// A named track binding configured on the host (for example
    /// `tools.vision.tracks[].name = "go"`). Passed to the track tool as the
    /// exact configured name; unlike `Track`, it carries no object id/method.
    TrackName { name: String },
    /// A numeric target reference that also names a host-published tracking
    /// algorithm (new P04 form, e.g. id=1 algorithm=kalman_v1 version=2).
    TrackAlgorithm { id: u64, algorithm: TrackAlgorithmRef },
    /// A configured binding name plus an explicitly selected published
    /// tracking algorithm (name stays the binding name; algorithm is separate).
    TrackNameAlgorithm { name: String, algorithm: TrackAlgorithmRef },
    /// A set of distinct object numbers to choose `count` candidates from.
    Set { ids: Vec<u64> },
}

/// Model-selected host-published tracking/prediction algorithm. `version`
/// is an optional pin; when absent the registry resolves the current enabled
/// version for that exact name. This is a reference only: it never contains
/// code, thresholds, a detector, or device coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct TrackAlgorithmRef {
    pub name: String,
    pub version: Option<u32>,
}
impl TrackAlgorithmRef {
    pub fn new(name: impl Into<String>, version: Option<u32>) -> Self {
        Self { name: name.into(), version }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn version(&self) -> Option<u32> {
        self.version
    }
}

/// Legacy closed method values retained for compatibility with numeric
/// `id + method` calls and existing macro/tests. New algorithms are selected
/// through the open registry-backed `TrackAlgorithmRef` / `algorithm` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackMethod {
    #[default]
    LastPosition,
    ConstantVelocity,
}

impl TrackMethod {
    pub fn name(self) -> &'static str {
        match self {
            Self::LastPosition => "last_position",
            Self::ConstantVelocity => "constant_velocity",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "last_position" => Some(Self::LastPosition),
            "constant_velocity" => Some(Self::ConstantVelocity),
            _ => None,
        }
    }
}

/// Kernel resource classes (`Rights::HID`, `TTS`, `HUD`, `VIRTUAL`, `VIEW`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resource {
    /// Physical keyboard, mouse and pointer.
    Hid,
    /// Input injected into a virtual window.
    Virtual,
    /// Speech output.
    Voice,
    /// On-screen display.
    Hud,
    /// Reading the screen.
    View,
}

impl Resource {
    pub fn name(self) -> &'static str {
        match self {
            Self::Hid => "hid",
            Self::Virtual => "virtual",
            Self::Voice => "voice",
            Self::Hud => "hud",
            Self::View => "view",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "hid" => Some(Self::Hid),
            "virtual" => Some(Self::Virtual),
            "voice" => Some(Self::Voice),
            "hud" => Some(Self::Hud),
            "view" => Some(Self::View),
            _ => None,
        }
    }
}

/// One context edit operation. Counts are numbers of original units and must
/// be positive; whether they stay inside the branch is the executor's check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum EditOp {
    Keep(u64),
    Delete(u64),
    Edit(u64, String),
}
