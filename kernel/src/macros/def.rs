//! Macro definitions: the immutable, versioned description of one macro.
//!
//! A macro packages triggers, programs, model steps and branches into one named
//! function with typed parameters, a typed return value, a declared effect
//! scope, a budget and a lifetime. Everything here is plain data: nothing in
//! this module decides permissions, executes anything or reads a clock. See
//! `docs/MACROS.md` for the syntax and the rules `validate.rs` enforces.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Rights;
use crate::contract::config::Ring;
use crate::inference::Effort;

/// Largest number of steps one macro may declare.
pub const MAX_STEPS: usize = 64;
/// Largest number of parameters one macro may declare.
pub const MAX_PARAMS: usize = 16;
/// Longest macro id, in bytes.
pub const MAX_ID_LEN: usize = 64;
/// Longest step id or parameter name, in bytes.
pub const MAX_LABEL_LEN: usize = 48;
/// Longest macro name or owner label, in bytes.
pub const MAX_NAME_LEN: usize = 64;
/// Longest description, in bytes.
pub const MAX_DESCRIPTION_LEN: usize = 1024;
/// Largest value any per-invocation counter may take.
pub const MAX_COUNTER: u32 = 64;
/// Largest wall-clock budget one invocation may declare, in milliseconds.
pub const MAX_WALL_MS: u64 = 600_000;
/// Largest number of invocations a lifetime may allow.
pub const MAX_INVOCATIONS: u64 = 1_000_000_000;

/// The type of a parameter, a step output or the return value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueType {
    Bool,
    Int,
    Float,
    Text,
    /// A screen position: `{"x": <number>, "y": <number>}` or `[<x>, <y>]`.
    Point,
    /// An opaque reference to a tracked object, as issued by the host.
    ObjectRef,
    List,
    Map,
    Any,
}

impl ValueType {
    /// Whether a concrete JSON value satisfies this type.
    pub fn accepts(self, value: &Value) -> bool {
        match (self, value) {
            (Self::Any, _)
            | (Self::Bool, Value::Bool(_))
            | (Self::Text, Value::String(_))
            | (Self::List, Value::Array(_))
            | (Self::Map, Value::Object(_)) => true,
            // An integer never satisfies `float`; a float never satisfies `int`.
            (Self::Int, Value::Number(n)) => n.is_i64() || n.is_u64(),
            (Self::Float, Value::Number(n)) => n.as_f64().is_some_and(f64::is_finite),
            (Self::ObjectRef, Value::String(s)) => !s.is_empty(),
            (Self::Point, value) => is_point(value),
            _ => false,
        }
    }

    /// Whether a value of the statically inferred type `found` may be delivered
    /// where `self` is declared. `any` accepts everything; `float` widens to
    /// `int`; every other type is exact.
    pub fn accepts_type(self, found: Self) -> bool {
        match self {
            Self::Any => true,
            Self::Float => matches!(found, Self::Int | Self::Float),
            other => other == found,
        }
    }
}

/// Whether a value is a screen position: `{"x": n, "y": n}` or `[x, y]`.
pub fn is_point(value: &Value) -> bool {
    let finite = |n: &serde_json::Number| n.as_f64().is_some_and(f64::is_finite);
    match value {
        Value::Array(items) => items.len() == 2 && items.iter().all(|v| matches!(v, Value::Number(n) if finite(n))),
        Value::Object(map) => {
            map.len() == 2
                && map.get("x").is_some_and(|v| matches!(v, Value::Number(n) if finite(n)))
                && map.get("y").is_some_and(|v| matches!(v, Value::Number(n) if finite(n)))
        }
        _ => false,
    }
}

/// Whether a value of this type may be an effect target: a position, a
/// tracked object or a collection the host can pick from.
pub fn is_target_type(ty: ValueType) -> bool {
    matches!(
        ty,
        ValueType::Point | ValueType::ObjectRef | ValueType::List | ValueType::Map
    )
}

/// The kernel permission bits every action needs, whatever a macro declares.
///
/// A step's `rights` must contain these bits, so a macro can never run an
/// effect its caller has no bit for. The table mirrors `entries::Builtin` for
/// the eleven built-in actions and adds the device-adapter spellings of
/// `docs/ARCHITECTURE.md` section 7. `kernel/tests/macros.rs` checks it against
/// `entries::Builtin`, so a change there fails a test instead of silently
/// widening every macro. An action that is not listed cannot be used at all.
pub fn intrinsic_rights(op: &str) -> Option<RightsSpec> {
    let bits: &[Capability] = match op {
        "click" | "dblclick" | "dbl_click" | "fill" | "press" | "key_down" | "key_up"
        | "button_up" | "hold_key" | "hold_button" | "move" | "drag" | "scroll" | "hover"
        | "focus" | "type" | "fill_at" | "scroll_at" => &[Capability::Hid],
        "virtual_click" => &[Capability::Virtual],
        "speak" => &[Capability::Tts],
        "display" => &[Capability::Hud],
        "announce" => &[Capability::Tts, Capability::Hud],
        "capture" => &[Capability::View],
        "any" | "track" => &[Capability::Hid, Capability::View],
        _ => return None,
    };
    Some(RightsSpec::new(bits.iter().copied()))
}

/// One kernel permission bit, spelled the way a macro definition spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Fire,
    Hid,
    Tts,
    Hud,
    Virtual,
    Commit,
    Revoke,
    Renew,
    Condition,
    Message,
    Frequency,
    Capture,
    View,
    Inference,
    Signal,
    Run,
    DelegateFrame,
}

impl Capability {
    pub const ALL: &'static [Self] = &[
        Self::Fire,
        Self::Hid,
        Self::Tts,
        Self::Hud,
        Self::Virtual,
        Self::Commit,
        Self::Revoke,
        Self::Renew,
        Self::Condition,
        Self::Message,
        Self::Frequency,
        Self::Capture,
        Self::View,
        Self::Inference,
        Self::Signal,
        Self::Run,
        Self::DelegateFrame,
    ];

    /// The kernel bit this capability stands for.
    pub fn rights(self) -> Rights {
        match self {
            Self::Fire => Rights::FIRE,
            Self::Hid => Rights::HID,
            Self::Tts => Rights::TTS,
            Self::Hud => Rights::HUD,
            Self::Virtual => Rights::VIRTUAL,
            Self::Commit => Rights::COMMIT,
            Self::Revoke => Rights::REVOKE,
            Self::Renew => Rights::RENEW,
            Self::Condition => Rights::CONDITION,
            Self::Message => Rights::MESSAGE,
            Self::Frequency => Rights::FREQUENCY,
            Self::Capture => Rights::CAPTURE,
            Self::View => Rights::VIEW,
            Self::Inference => Rights::INFERENCE,
            Self::Signal => Rights::SIGNAL,
            Self::Run => Rights::RUN,
            Self::DelegateFrame => Rights::DELEGATE_FRAME,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fire => "fire",
            Self::Hid => "hid",
            Self::Tts => "tts",
            Self::Hud => "hud",
            Self::Virtual => "virtual",
            Self::Commit => "commit",
            Self::Revoke => "revoke",
            Self::Renew => "renew",
            Self::Condition => "condition",
            Self::Message => "message",
            Self::Frequency => "frequency",
            Self::Capture => "capture",
            Self::View => "view",
            Self::Inference => "inference",
            Self::Signal => "signal",
            Self::Run => "run",
            Self::DelegateFrame => "delegate_frame",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|bit| bit.as_str() == text)
    }
}

impl std::fmt::Display for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A set of capability bits. Duplicates are dropped when the set is built.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RightsSpec(Vec<Capability>);

impl RightsSpec {
    pub fn new(bits: impl IntoIterator<Item = Capability>) -> Self {
        let mut out: Vec<Capability> = Vec::new();
        for bit in bits {
            if !out.contains(&bit) {
                out.push(bit);
            }
        }
        Self(out)
    }

    pub fn bits(&self) -> &[Capability] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains(&self, bit: Capability) -> bool {
        self.0.contains(&bit)
    }

    /// Whether every bit of `other` is declared here.
    pub fn covers(&self, other: &Self) -> bool {
        other.0.iter().all(|bit| self.contains(*bit))
    }

    /// The kernel bits this set stands for.
    pub fn rights(&self) -> Rights {
        self.0.iter().fold(Rights::default(), |acc, bit| acc | bit.rights())
    }

    /// The first bit of `other` this set does not declare.
    pub fn missing(&self, other: &Self) -> Option<Capability> {
        other.0.iter().copied().find(|bit| !self.contains(*bit))
    }
}

impl From<Capability> for RightsSpec {
    fn from(bit: Capability) -> Self {
        Self(vec![bit])
    }
}

impl<const N: usize> From<[Capability; N]> for RightsSpec {
    fn from(bits: [Capability; N]) -> Self {
        Self::new(bits)
    }
}

/// One declared parameter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParamSpec {
    pub name: String,
    pub ty: ValueType,
    /// The caller must supply this parameter. A required parameter carries no
    /// default: a default would make the requirement meaningless.
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default)]
    pub description: String,
}

/// The typed result a step publishes for later steps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputSpec {
    pub name: String,
    pub ty: ValueType,
}

/// A JSON value with placeholders. A placeholder is an object with exactly one
/// key: `{"$param": "<name>"}`, `{"$step": "<step id>"}`,
/// `{"$step.ok": "<step id>"}` or, inside an effect target only,
/// `{"$set": <query>}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ValueTemplate(Value);

impl ValueTemplate {
    pub fn new(value: Value) -> Self {
        Self(value)
    }

    pub fn as_value(&self) -> &Value {
        &self.0
    }

    pub fn into_value(self) -> Value {
        self.0
    }

    /// Every placeholder this template contains, in document order.
    pub fn references(&self, path: &str) -> Result<Vec<TemplateRef>, TemplateError> {
        let mut out = Vec::new();
        walk(&self.0, path, &mut out)?;
        Ok(out)
    }

    /// The first key of `forbidden` that appears in this template, if any.
    pub fn forbidden_key(&self, forbidden: &[&str]) -> Option<String> {
        fn walk(value: &Value, forbidden: &[&str]) -> Option<String> {
            match value {
                Value::Object(map) => map.iter().find_map(|(key, value)| {
                    if forbidden.contains(&key.as_str()) {
                        Some(key.clone())
                    } else {
                        walk(value, forbidden)
                    }
                }),
                Value::Array(items) => items.iter().find_map(|item| walk(item, forbidden)),
                _ => None,
            }
        }
        walk(&self.0, forbidden)
    }
}

impl From<Value> for ValueTemplate {
    fn from(value: Value) -> Self {
        Self(value)
    }
}

/// Which placeholder a reference is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefKind {
    /// `{"$param": name}`: a caller argument.
    Param,
    /// `{"$step": id}`: the output of a step that must have succeeded.
    Step,
    /// `{"$step.ok": id}`: whether a step succeeded, whatever its outcome.
    StepOk,
    /// `{"$set": query}`: a dynamic set the host resolves at execution time.
    Set,
}

/// One placeholder found in a template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateRef {
    pub kind: RefKind,
    /// The parameter or step id; empty for `Set`.
    pub name: String,
    /// Where the placeholder sits, for diagnostics.
    pub path: String,
}

/// A template that is not a well-formed placeholder expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateError {
    /// An object mixes a placeholder key with other keys, or uses an unknown
    /// `$` key.
    BadPlaceholder { path: String, detail: String },
}

impl std::fmt::Display for TemplateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadPlaceholder { path, detail } => write!(f, "bad placeholder at {path}: {detail}"),
        }
    }
}

impl std::error::Error for TemplateError {}

/// The four placeholder keys.
pub const PLACEHOLDER_KEYS: &[&str] = &["$param", "$step", "$step.ok", "$set"];

/// Keys that name a fixed observation. An effect target may never carry one:
/// the same number points at a different object in the next round.
pub const FIXED_ID_KEYS: &[&str] = &[
    "id",
    "object_id",
    "observation",
    "observation_id",
    "obs",
    "obs_id",
    "object",
    "index",
    "node_id",
    "element_id",
    "candidate_id",
    "target_id",
    "ref",
    "ref_id",
    "$id",
    "$object_id",
    "$observation",
    "$obs",
];

fn walk(value: &Value, path: &str, out: &mut Vec<TemplateRef>) -> Result<(), TemplateError> {
    match value {
        Value::Object(map) => {
            let placeholders: Vec<&String> = map.keys().filter(|key| key.starts_with('$')).collect();
            if placeholders.is_empty() {
                for (key, value) in map {
                    walk(value, &format!("{path}.{key}"), out)?;
                }
                return Ok(());
            }
            if map.len() != 1 {
                return Err(TemplateError::BadPlaceholder {
                    path: path.to_string(),
                    detail: format!("a placeholder object holds exactly one key, found {}", map.len()),
                });
            }
            let Some((key, inner)) = map.iter().next() else {
                return Ok(());
            };
            let kind = match key.as_str() {
                "$param" => RefKind::Param,
                "$step" => RefKind::Step,
                "$step.ok" => RefKind::StepOk,
                "$set" => RefKind::Set,
                other => {
                    return Err(TemplateError::BadPlaceholder {
                        path: path.to_string(),
                        detail: format!("unknown placeholder key `{other}`"),
                    });
                }
            };
            if kind == RefKind::Set {
                out.push(TemplateRef { kind, name: String::new(), path: path.to_string() });
                walk(inner, &format!("{path}.$set"), out)?;
                return Ok(());
            }
            let Some(name) = inner.as_str().filter(|name| !name.is_empty()) else {
                return Err(TemplateError::BadPlaceholder {
                    path: path.to_string(),
                    detail: format!("`{key}` takes a non-empty step or parameter id"),
                });
            };
            out.push(TemplateRef { kind, name: name.to_string(), path: path.to_string() });
            Ok(())
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                walk(item, &format!("{path}[{index}]"), out)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Comparison used by a branch predicate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::Lt => "lt",
            Self::Le => "le",
            Self::Gt => "gt",
            Self::Ge => "ge",
        }
    }

    /// Whether this comparison only needs equality, so that any two JSON
    /// values may be compared.
    pub fn is_equality(self) -> bool {
        matches!(self, Self::Eq | Self::Ne)
    }
}

/// A branch condition over resolved values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Predicate {
    /// `{"cmp": {"op": "eq", "left": <template>, "right": <template>}}`
    Cmp {
        op: CmpOp,
        left: ValueTemplate,
        right: ValueTemplate,
    },
    /// `{"exists": {"value": <template>}}`: the value is present and not null.
    Exists { value: ValueTemplate },
    /// `{"and": [<predicate>, ...]}`, at least one.
    And(Vec<Predicate>),
    /// `{"or": [<predicate>, ...]}`, at least one.
    Or(Vec<Predicate>),
    /// `{"not": <predicate>}`
    Not(Box<Predicate>),
}

/// One step of a macro. `after` names the steps that must have succeeded
/// before this one may start; `rights` are the kernel bits the step needs;
/// `output` publishes a typed result for later steps.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub id: String,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputSpec>,
    #[serde(default)]
    pub rights: RightsSpec,
    pub body: StepBody,
}

/// What a step does.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepBody {
    Effect(EffectStep),
    Program(ProgramStep),
    Signal(SignalStep),
    Branch(BranchStep),
    Model(ModelStep),
    Return(ReturnStep),
}

impl StepBody {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Effect(_) => "effect",
            Self::Program(_) => "program",
            Self::Signal(_) => "signal",
            Self::Branch(_) => "branch",
            Self::Model(_) => "model",
            Self::Return(_) => "return",
        }
    }
}

/// A device effect. The target is resolved by the host at execution time, so a
/// fixed observation id is never accepted here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectStep {
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ValueTemplate>,
    #[serde(default = "empty_template")]
    pub args: ValueTemplate,
    /// Resources the effect touches, for example `pointer`, `keyboard`,
    /// `voice`. Every one must be inside the declared effect scope.
    #[serde(default)]
    pub resources: Vec<String>,
    /// A payment, a message or a deletion: the scope must allow high-risk
    /// effects and the publish must be approved.
    #[serde(default)]
    pub high_risk: bool,
}

/// A call to a named program function.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramStep {
    pub program: String,
    pub function: String,
    #[serde(default = "empty_template")]
    pub args: ValueTemplate,
}

/// A signal to a route.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalStep {
    pub route: ValueTemplate,
    #[serde(default = "empty_template")]
    pub payload: ValueTemplate,
}

/// A decision: `then` runs when the predicate holds, `otherwise` when it does
/// not. Both lists name steps of the same macro; a step named by both runs
/// either way, once the branch has decided.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BranchStep {
    pub predicate: Predicate,
    #[serde(default)]
    pub then: Vec<String>,
    #[serde(default)]
    pub otherwise: Vec<String>,
}

/// A model round. This task validates the step and hands it to the host; no
/// model transport is wired here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelStep {
    pub prompt: ValueTemplate,
    #[serde(default)]
    pub effort: Effort,
    /// The tool subset this round may use.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Ordered input blocks.
    #[serde(default)]
    pub inputs: Vec<ValueTemplate>,
}

/// The end of the macro: the value it delivers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReturnStep {
    pub value: ValueTemplate,
}

fn empty_template() -> ValueTemplate {
    ValueTemplate::new(Value::Object(Default::default()))
}

/// What effects a macro may produce.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectScope {
    /// Allowed action names. An effect step may only use one of these.
    #[serde(default)]
    pub actions: Vec<String>,
    /// Allowed resources. An effect step may only touch one of these.
    #[serde(default)]
    pub resources: Vec<String>,
    /// Upper bound on effects per invocation.
    #[serde(default)]
    pub max_effects: u32,
    /// Whether high-risk effects are part of the scope.
    #[serde(default)]
    pub allow_high_risk: bool,
}

impl EffectScope {
    /// The tighter of the scope bound and the budget bound.
    pub fn effect_limit(&self, budget: &MacroBudget) -> u32 {
        self.max_effects.min(budget.max_effects)
    }
}

/// What data a macro may read or send. The kernel does not enforce data access
/// itself: it hands the scope to the host with every step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataScope {
    /// Services or applications the macro may touch.
    #[serde(default)]
    pub services: Vec<String>,
    /// Allowed origins, for example `https://example.test`.
    #[serde(default)]
    pub origins: Vec<String>,
    /// Origins that are never allowed, whatever `origins` says.
    #[serde(default)]
    pub denied_origins: Vec<String>,
    /// Whether the macro may only read.
    #[serde(default = "yes")]
    pub read_only: bool,
    /// Upper bound on bytes read or sent per invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

impl Default for DataScope {
    fn default() -> Self {
        Self {
            services: Vec::new(),
            origins: Vec::new(),
            denied_origins: Vec::new(),
            read_only: true,
            max_bytes: None,
        }
    }
}

fn yes() -> bool {
    true
}

/// What one invocation may consume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroBudget {
    pub max_model_rounds: u32,
    pub max_program_calls: u32,
    pub max_effects: u32,
    /// Wall-clock limit of one invocation, in milliseconds.
    pub max_wall_ms: u64,
    pub max_steps: u32,
}

impl Default for MacroBudget {
    fn default() -> Self {
        Self {
            max_model_rounds: 0,
            max_program_calls: 0,
            max_effects: 0,
            max_wall_ms: 1_000,
            max_steps: 0,
        }
    }
}

/// How long a published version stays callable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroLifetime {
    /// Time to live from publication, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    /// Total number of invocations the version accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_invocations: Option<u64>,
}

/// One macro version. Publishing freezes the definition: a later change is a
/// new version, and a new version inherits no authorization.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroDef {
    pub id: String,
    pub version: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Label of whoever authored the definition. The registry records the
    /// publisher separately; this field is never trusted for authorization.
    pub owner: String,
    /// The Ring the macro belongs to.
    pub ring: Ring,
    #[serde(default)]
    pub params: Vec<ParamSpec>,
    pub returns: ValueType,
    pub steps: Vec<Step>,
    pub effects: EffectScope,
    #[serde(default)]
    pub data_scope: DataScope,
    pub budget: MacroBudget,
    #[serde(default)]
    pub lifetime: MacroLifetime,
    /// The widest set of kernel bits any step of this macro needs.
    pub required_rights: RightsSpec,
}

impl MacroDef {
    /// Every capability bit the steps ask for.
    pub fn step_rights(&self) -> RightsSpec {
        RightsSpec::new(self.steps.iter().flat_map(|step| step.rights.bits().iter().copied()))
    }
}

/// Whether a macro id, step id or parameter name is well formed.
pub fn is_label(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
}

/// Whether a display name or owner label is well formed.
pub fn is_name(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && !text.chars().any(char::is_control)
}
