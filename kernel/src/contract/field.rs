//! Canonical field paths, prefix coverage, permission aliases and the field registry.
//!
//! The registry is the single source of the field table in `docs/CONTRACT.md`,
//! of the delta type checks and of the change-class enforcement. Every leaf of
//! the configuration tree in `docs/ARCHITECTURE.md` section 3 has exactly one
//! entry here; `kernel/tests/contract_registry.rs` checks both directions.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;

use super::config::{
    BlockKind, Detail, Edge, Effort, GuardKind, Missed, Policy, Protocol, RenewMode, Ring,
    RpmClass, SampleAt, Scale, Scope, SourceKind, TargetKind, ToolSearch,
};

/// One step of a field path: a tree node name or an array position.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Segment {
    Name(String),
    Index(Index),
}

/// An array position: a concrete one or the registry's `[*]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Index {
    At(u64),
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    Empty,
    BadName(String),
    BadIndex(String),
    TooLong,
    TooDeep,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty field path"),
            Self::BadName(s) => write!(f, "bad field name in `{s}`"),
            Self::BadIndex(s) => write!(f, "bad array index in `{s}`"),
            Self::TooLong => f.write_str("field path is too long"),
            Self::TooDeep => f.write_str("field path is too deep"),
        }
    }
}

impl std::error::Error for PathError {}

fn segments_match(a: &Segment, b: &Segment) -> bool {
    match (a, b) {
        (Segment::Name(a), Segment::Name(b)) => a == b,
        (Segment::Index(x), Segment::Index(y)) => match (x, y) {
            (Index::At(a), Index::At(b)) => a == b,
            _ => true,
        },
        _ => false,
    }
}

/// A dotted path such as `source.period_ms`, `input.blocks[0].text` or
/// `capture.feeds[*].formats`. Names are `[a-z][a-z0-9_]*`; an index is
/// `[<digits>]` or `[*]` and always follows a name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldPath(Vec<Segment>);

impl FieldPath {
    pub const MAX_LEN: usize = 256;
    pub const MAX_DEPTH: usize = 32;

    pub fn root() -> Self {
        Self(Vec::new())
    }

    pub fn from_segments(segments: Vec<Segment>) -> Self {
        Self(segments)
    }

    /// Parse and canonicalize: outer whitespace is dropped, spaces inside
    /// brackets are dropped and `[007]` becomes `[7]`.
    pub fn parse(text: &str) -> Result<Self, PathError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(PathError::Empty);
        }
        if text.len() > Self::MAX_LEN {
            return Err(PathError::TooLong);
        }
        let bytes = text.as_bytes();
        let mut segments = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_lowercase() || bytes[i].is_ascii_digit() || bytes[i] == b'_')
            {
                i += 1;
            }
            if start == i || bytes[start].is_ascii_digit() {
                return Err(PathError::BadName(text[start..].to_string()));
            }
            segments.push(Segment::Name(text[start..i].to_string()));

            let mut j = i;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'[' {
                let close = text[j..]
                    .find(']')
                    .ok_or_else(|| PathError::BadIndex(text[j..].to_string()))?
                    + j;
                let inner = text[j + 1..close].trim();
                let index = if inner == "*" {
                    Index::Any
                } else if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(PathError::BadIndex(text[j..=close].to_string()));
                } else {
                    Index::At(
                        inner
                            .parse::<u64>()
                            .map_err(|_| PathError::BadIndex(text[j..=close].to_string()))?,
                    )
                };
                segments.push(Segment::Index(index));
                i = close + 1;
            }
            if i < bytes.len() {
                if bytes[i] != b'.' {
                    return Err(PathError::BadName(text[i..].to_string()));
                }
                i += 1;
                if i == bytes.len() {
                    return Err(PathError::BadName(text.to_string()));
                }
            }
        }
        if segments.len() > Self::MAX_DEPTH {
            return Err(PathError::TooDeep);
        }
        Ok(Self(segments))
    }

    pub fn segments(&self) -> &[Segment] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn join_name(&self, name: &str) -> Self {
        let mut segments = self.0.clone();
        segments.push(Segment::Name(name.to_string()));
        Self(segments)
    }

    pub fn join_index(&self, index: u64) -> Self {
        let mut segments = self.0.clone();
        segments.push(Segment::Index(Index::At(index)));
        Self(segments)
    }

    pub fn join_any(&self) -> Self {
        let mut segments = self.0.clone();
        segments.push(Segment::Index(Index::Any));
        Self(segments)
    }

    pub fn parent(&self) -> Option<Self> {
        let mut segments = self.0.clone();
        segments.pop().map(|_| Self(segments))
    }

    /// Registry spelling equality (`[*]` matches any concrete index), without allocating.
    pub(crate) fn matches_wildcard(&self, canonical: &str) -> bool {
        let mut rest = canonical;
        for (i, segment) in self.0.iter().enumerate() {
            match segment {
                Segment::Name(name) => {
                    if i > 0 {
                        let Some(after_dot) = rest.strip_prefix('.') else {
                            return false;
                        };
                        rest = after_dot;
                    }
                    let Some(after_name) = rest.strip_prefix(name.as_str()) else {
                        return false;
                    };
                    rest = after_name;
                }
                Segment::Index(_) => {
                    let Some(after_idx) = rest.strip_prefix("[*]") else {
                        return false;
                    };
                    rest = after_idx;
                }
            }
        }
        rest.is_empty()
    }

    /// The registry spelling: every concrete index becomes `[*]`.
    pub fn wildcard(&self) -> Self {
        Self(
            self.0
                .iter()
                .map(|s| match s {
                    Segment::Index(_) => Segment::Index(Index::Any),
                    other => other.clone(),
                })
                .collect(),
        )
    }

    /// A permission prefix covers a path when it is a segment-wise prefix of
    /// it, `[*]` in the prefix covers every index and a concrete index in the
    /// prefix must be equal. A leaf covers itself.
    pub fn covers(&self, path: &FieldPath) -> bool {
        self.0.len() <= path.0.len()
            && self.0.iter().zip(&path.0).all(|(prefix, actual)| match (prefix, actual) {
                (Segment::Name(a), Segment::Name(b)) => a == b,
                (Segment::Index(Index::Any), Segment::Index(_)) => true,
                (Segment::Index(Index::At(a)), Segment::Index(Index::At(b))) => a == b,
                _ => false,
            })
    }

    /// Same length and compatible segments; `[*]` matches on either side.
    pub fn matches(&self, other: &FieldPath) -> bool {
        self.0.len() == other.0.len()
            && self.0.iter().zip(&other.0).all(|(a, b)| segments_match(a, b))
    }

    /// Segment-wise prefix test where `[*]` matches on either side. Unlike
    /// [`FieldPath::covers`] this is not a permission check: it only tells
    /// whether two spellings can denote the same place in the tree.
    pub fn compatible_prefix(&self, other: &FieldPath) -> bool {
        self.0.len() <= other.0.len()
            && self.0.iter().zip(&other.0).all(|(a, b)| segments_match(a, b))
    }

    /// Follow a concrete path in a JSON tree.
    pub fn get<'a>(&self, root: &'a Value) -> Option<&'a Value> {
        let mut current = root;
        for segment in &self.0 {
            current = match segment {
                Segment::Name(name) => current.get(name)?,
                Segment::Index(Index::At(i)) => current.get(usize::try_from(*i).ok()?)?,
                Segment::Index(Index::Any) => return None,
            };
        }
        Some(current)
    }

    /// Follow a concrete path in a JSON tree, creating nothing.
    pub fn get_mut<'a>(&self, root: &'a mut Value) -> Option<&'a mut Value> {
        let mut current = root;
        for segment in &self.0 {
            current = match segment {
                Segment::Name(name) => current.get_mut(name)?,
                Segment::Index(Index::At(i)) => current.get_mut(usize::try_from(*i).ok()?)?,
                Segment::Index(Index::Any) => return None,
            };
        }
        Some(current)
    }
}

impl fmt::Display for FieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, segment) in self.0.iter().enumerate() {
            match segment {
                Segment::Name(name) => {
                    if i > 0 {
                        f.write_str(".")?;
                    }
                    f.write_str(name)?;
                }
                Segment::Index(Index::At(n)) => write!(f, "[{n}]")?,
                Segment::Index(Index::Any) => f.write_str("[*]")?,
            }
        }
        Ok(())
    }
}

impl FromStr for FieldPath {
    type Err = PathError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl Serialize for FieldPath {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for FieldPath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// Free function form of [`FieldPath::covers`].
pub fn covers(prefix: &FieldPath, path: &FieldPath) -> bool {
    prefix.covers(path)
}

/// A short permission name for a path prefix (`docs/ARCHITECTURE.md` section 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Alias {
    pub name: &'static str,
    pub prefix: &'static str,
}

/// The eight short names. Each one stands for `write:<prefix>`.
pub const ALIASES: &[Alias] = &[
    Alias { name: "text", prefix: "input.blocks[*].text" },
    Alias { name: "ms", prefix: "source.period_ms" },
    Alias { name: "effort", prefix: "inference.effort" },
    Alias { name: "capture", prefix: "capture" },
    Alias { name: "tools", prefix: "input.tools" },
    Alias { name: "tg", prefix: "target" },
    Alias { name: "ctx", prefix: "context" },
    Alias { name: "fresh", prefix: "validity" },
];

fn parsed_aliases() -> &'static [(FieldPath, &'static Alias)] {
    static PARSED: OnceLock<Vec<(FieldPath, &'static Alias)>> = OnceLock::new();
    PARSED.get_or_init(|| {
        ALIASES
            .iter()
            .map(|alias| {
                (
                    FieldPath::parse(alias.prefix).expect("alias prefix is canonical"),
                    alias,
                )
            })
            .collect()
    })
}

/// Resolve a short name to its path prefix.
pub fn resolve_alias(name: &str) -> Option<FieldPath> {
    parsed_aliases()
        .iter()
        .find(|(_, alias)| alias.name == name)
        .map(|(prefix, _)| prefix.clone())
}

/// Aliases whose prefix covers the leaf path.
pub fn aliases_covering(path: &FieldPath) -> impl Iterator<Item = &'static Alias> {
    parsed_aliases()
        .iter()
        .filter(move |(prefix, _)| prefix.covers(path))
        .map(|(_, alias)| *alias)
}

/// JSON shape of a leaf value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldType {
    /// Free text, at most 64 KiB.
    Str,
    /// An identifier, at most 128 bytes.
    Name,
    Enum(&'static [&'static str]),
    Uint,
    Int,
    Bool,
    Float,
    /// Array of names.
    NameList,
    /// Array of exactly two integers.
    IntPair,
    /// Free-form JSON object.
    Object,
    /// Array of context edit operations.
    Edits,
}

impl FieldType {
    /// Short type name used in the field table.
    pub fn label(&self) -> String {
        match self {
            Self::Str => "string".into(),
            Self::Name => "name".into(),
            Self::Enum(values) => format!("enum({})", values.join("|")),
            Self::Uint => "uint".into(),
            Self::Int => "int".into(),
            Self::Bool => "bool".into(),
            Self::Float => "float".into(),
            Self::NameList => "name[]".into(),
            Self::IntPair => "int[2]".into(),
            Self::Object => "object".into(),
            Self::Edits => "edit[]".into(),
        }
    }

    /// Whether a delta value has the right JSON shape.
    pub fn accepts(&self, value: &Value) -> bool {
        match self {
            Self::Str | Self::Name => value.is_string(),
            Self::Enum(values) => value.as_str().is_some_and(|s| values.contains(&s)),
            Self::Uint => value.as_u64().is_some(),
            Self::Int => value.as_i64().is_some(),
            Self::Bool => value.is_boolean(),
            Self::Float => value.as_f64().is_some_and(f64::is_finite),
            Self::NameList => value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string)),
            Self::IntPair => value
                .as_array()
                .is_some_and(|items| items.len() == 2 && items.iter().all(Value::is_i64)),
            Self::Object => value.is_object(),
            Self::Edits => value.as_array().is_some_and(|items| {
                items.iter().all(|item| {
                    <super::config::EditOp as serde::Deserialize>::deserialize(item).is_ok()
                })
            }),
        }
    }
}

/// How an edit to the field takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeClass {
    /// Fixed at creation.
    Immutable,
    /// A change starts a new generation; old references stop resolving.
    NewGeneration,
    /// Takes effect after the in-flight rounds of the instance have drained.
    Drain,
    /// Takes effect for the next round.
    Hot,
    /// Never editable, only observable.
    Runtime,
}

impl ChangeClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Immutable => "immutable",
            Self::NewGeneration => "new_generation",
            Self::Drain => "drain",
            Self::Hot => "hot",
            Self::Runtime => "runtime",
        }
    }

    /// Whether a `set` delta may carry the field at all.
    pub fn editable_in_delta(self) -> bool {
        matches!(self, Self::Drain | Self::Hot)
    }
}

impl fmt::Display for ChangeClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether a change needs admission to run again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetImpact {
    None,
    ReAdmit,
}

impl BudgetImpact {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ReAdmit => "re_admit",
        }
    }
}

impl fmt::Display for BudgetImpact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Permission verbs that make sense on a leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Verbs {
    pub read: bool,
    pub write: bool,
}

impl Verbs {
    pub const READ: Self = Self { read: true, write: false };
    pub const READ_WRITE: Self = Self { read: true, write: true };
}

/// Where a field comes from. The four kinds are fixed by the task brief.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The user's own words, `users.md` message `U###` at rollout line `L`.
    User { u: u16, line: u32 },
    /// An assistant proposal, `assistant.md` message `A###` at rollout line `L`.
    Assistant { a: u16, line: u32 },
    /// An assistant proposal recorded in `DESIGN.md` at this line.
    Design { line: u32 },
    /// An early proposal from the selected summary, paragraph `P###`.
    Early { p: u16 },
    /// Needed by the implementation, with the reason.
    Implementation { reason: &'static str },
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User { u, line } => write!(f, "用户原话 U{u:03} L{line}"),
            Self::Assistant { a, line } => write!(f, "助手提议 A{a:03} L{line}"),
            Self::Design { line } => write!(f, "助手提议 DESIGN.md:{line}"),
            Self::Early { p } => write!(f, "早期提议 P{p}"),
            Self::Implementation { reason } => write!(f, "实现需要：{reason}"),
        }
    }
}

/// The rule of one leaf of the configuration tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSpec {
    /// Canonical path; array elements are `[*]`.
    pub path: &'static str,
    pub ty: FieldType,
    /// JSON text of the value in an all-defaults tree.
    pub default: &'static str,
    /// Why that default, when it is not obvious from `source`.
    pub default_note: &'static str,
    pub change: ChangeClass,
    pub budget: BudgetImpact,
    pub verbs: Verbs,
    /// Validation rule, enforced by `validate`.
    pub rule: &'static str,
    /// What the field means.
    pub doc: &'static str,
    pub source: Source,
}

impl FieldSpec {
    /// Whether the leaf is an `Option`: a delta may write `null` to clear it.
    pub fn optional(&self) -> bool {
        self.default == "null"
    }
}

/// Object nodes that may be absent (`Option<Struct>` in the tree). A delta
/// may write `null` at such a node to clear it.
pub const OPTIONAL_NODES: &[&str] = &[
    "source.condition",
    "source.signal",
    "source.external",
    "source.frame_change",
    "target.program",
    "target.macro",
    "capture.feeds[*].roi",
    "capture.feeds[*].window.latest",
];

fn parsed_optional_nodes() -> &'static [FieldPath] {
    static PARSED: OnceLock<Vec<FieldPath>> = OnceLock::new();
    PARSED.get_or_init(|| {
        OPTIONAL_NODES
            .iter()
            .map(|node| FieldPath::parse(node).expect("optional node path is canonical"))
            .collect()
    })
}

fn optional_segments_match(prefix: &[Segment]) -> bool {
    parsed_optional_nodes().iter().any(|node| {
        node.0.len() == prefix.len()
            && node
                .0
                .iter()
                .zip(prefix)
                .all(|(a, b)| segments_match(a, b))
    })
}

/// Whether a node path is one of [`OPTIONAL_NODES`].
pub fn is_optional_node(path: &FieldPath) -> bool {
    parsed_optional_nodes()
        .iter()
        .any(|node| node.matches(path))
}

const fn user(u: u16, line: u32) -> Source {
    Source::User { u, line }
}
const fn asst(a: u16, line: u32) -> Source {
    Source::Assistant { a, line }
}
const fn design(line: u32) -> Source {
    Source::Design { line }
}
const fn early(p: u16) -> Source {
    Source::Early { p }
}
const fn need(reason: &'static str) -> Source {
    Source::Implementation { reason }
}

const STR: FieldType = FieldType::Str;
const UINT: FieldType = FieldType::Uint;
const INT: FieldType = FieldType::Int;
const BOOL: FieldType = FieldType::Bool;
const FLOAT: FieldType = FieldType::Float;
const NAME: FieldType = FieldType::Name;
const NAMELIST: FieldType = FieldType::NameList;
const INTPAIR: FieldType = FieldType::IntPair;
const OBJECT: FieldType = FieldType::Object;
const EDITS: FieldType = FieldType::Edits;

const IMMUTABLE: ChangeClass = ChangeClass::Immutable;
const NEW_GENERATION: ChangeClass = ChangeClass::NewGeneration;
const DRAIN: ChangeClass = ChangeClass::Drain;
const HOT: ChangeClass = ChangeClass::Hot;
const RUNTIME: ChangeClass = ChangeClass::Runtime;

const FREE: BudgetImpact = BudgetImpact::None;
const RE_ADMIT: BudgetImpact = BudgetImpact::ReAdmit;

const R: Verbs = Verbs::READ;
const RW: Verbs = Verbs::READ_WRITE;

#[expect(clippy::too_many_arguments, reason = "one table row, all columns explicit")]
const fn field(
    path: &'static str,
    ty: FieldType,
    default: &'static str,
    default_note: &'static str,
    change: ChangeClass,
    budget: BudgetImpact,
    verbs: Verbs,
    rule: &'static str,
    doc: &'static str,
    source: Source,
) -> FieldSpec {
    FieldSpec { path, ty, default, default_note, change, budget, verbs, rule, doc, source }
}

/// The registry, in tree order.
pub static FIELDS: &[FieldSpec] = &[
    // identity
    field("identity.id", NAME, "\"\"", "创建时由运行时分配", RUNTIME, FREE, R,
        "空串，或 `T<正整数>` / `T<正整数>.<正整数>`；至多 128 字节",
        "实例标识；首代 T1，槽位复用后 T1.2，旧编号不指向新实例", asst(119, 4102)),
    field("identity.ring", FieldType::Enum(Ring::VALUES), "\"reactor\"", "tg 新建的实例默认 Ring 2（A119 L4102）", NEW_GENERATION, FREE, RW,
        "取值 system | supervisor | reactor；只能在创建、复制或受权的 reincarnate 时给出",
        "管理上限，与思考强度、时延目标相互独立", user(36, 2549)),
    field("identity.owner", NAME, "\"\"", "空串表示宿主", NEW_GENERATION, FREE, RW,
        "不含空白与控制字符，至多 128 字节；只能在创建、复制或受权的 reincarnate 时给出", "创建者", early(776)),
    field("identity.scope", FieldType::Enum(Scope::VALUES), "\"shared\"", "", NEW_GENERATION, FREE, RW,
        "取值 shared | private；只能在创建、复制或受权的 reincarnate 时给出",
        "shared 按授权管理；private 仅创建者或 Ring 0 可管理，仍需相应权限", early(778)),
    field("identity.group", NAME, "null", "不属于任何组", HOT, FREE, RW,
        "null，或非空、不含空白且至多 128 字节的字符串", "组标识，用于成组启停", early(779)),
    field("identity.labels", NAMELIST, "[]", "", HOT, FREE, RW,
        "至多 32 个；每个标签非空、不含空白、至多 128 字节；不重复", "自由标签，供面板筛选与检索",
        need("ARCHITECTURE.md §3 列出 labels，用于面板筛选与检索；原始材料未规定（scout-thread-trigger §3）")),

    // source
    field("source.kind", FieldType::Enum(SourceKind::VALUES), "\"once\"", "实现需要：默认取一次性定时，创建时须给出 at_ms 或改为其他类型", DRAIN, RE_ADMIT, RW,
        "取值 once | periodic | condition | signal | external | frame_change",
        "何时启动一轮；与执行目标独立选择；改动在在途轮次排空后生效", asst(39, 1002)),
    field("source.at_ms", UINT, "null", "", HOT, FREE, RW,
        "kind=once 时必填（绝对单调毫秒）；其他类型必须为 null",
        "一次性定时的绝对时刻", design(122)),
    field("source.first_ms", UINT, "null", "null 表示创建后一个周期（DESIGN.md:429）", HOT, RE_ADMIT, RW,
        "kind=periodic 时可为 null；其他类型必须为 null",
        "周期来源的首轮时刻（绝对单调毫秒）", design(429)),
    field("source.period_ms", UINT, "null", "", HOT, RE_ADMIT, RW,
        "kind=periodic 时必填且 ≥ 1；其他类型必须为 null", "周期长度", asst(119, 4102)),
    field("source.jitter_ms", UINT, "null", "", HOT, RE_ADMIT, RW,
        "kind=periodic 时可为 null，给出时必须小于 period_ms；其他类型必须为 null",
        "每次发射时刻的随机抖动上限",
        need("ARCHITECTURE.md §3 列出 jitter_ms；原始材料未规定，约束为小于周期以免相邻时隙重叠")),
    field("source.condition.ref", NAME, "\"\"", "", HOT, FREE, RW,
        "kind=condition 时对象必填且非空、不含空白、至多 128 字节；其他类型该对象必须为 null",
        "条件来源：其他 Trigger 的信号或消息、本地程序的信号、SQL 结果变化", user(18, 692)),
    field("source.condition.edge", FieldType::Enum(Edge::VALUES), "\"rising\"", "", HOT, FREE, RW,
        "取值 rising | falling | both", "条件取值变化中的哪一边触发", design(124)),
    field("source.condition.cooldown_ms", UINT, "0", "", HOT, FREE, RW,
        "≥ 0", "两次条件触发之间的最短间隔", design(124)),
    field("source.signal.name", NAME, "\"\"", "", HOT, FREE, RW,
        "kind=signal 时对象必填且非空、不含空白、至多 128 字节；其他类型该对象必须为 null",
        "订阅的具名信号", asst(119, 4102)),
    field("source.external.channel", NAME, "\"\"", "", HOT, FREE, RW,
        "kind=external 时对象必填且非空、不含空白、至多 128 字节；其他类型该对象必须为 null",
        "外部事件通道名", asst(39, 1002)),
    field("source.frame_change.feed", UINT, "0", "", HOT, FREE, RW,
        "kind=frame_change 时 source.frame_change 对象必填；feed 必须引用本 Trigger capture.feeds 中存在的 id 且不能为 0；其他类型该对象必须为 null",
        "本地变化 watcher 监视的本 Trigger 采集 Feed", need("P07/G-18：不固定发送频率，由本地视觉变化决定是否叫醒模型")),
    field("source.frame_change.settle_ms", UINT, "150", "", HOT, FREE, RW,
        "kind=frame_change 时 0..=5000；0 表示无稳态延迟（仅显式实时/测试）；其他类型该对象必须为 null",
        "变化后连续稳定多久才发出一次 settled 唤醒", need("P07/G-18：稳态窗；默认与阈值为实现策略，不作为用户契约固定值")),
    field("source.frame_change.max_wait_ms", UINT, "600", "", HOT, FREE, RW,
        "kind=frame_change 时 1..=10000；持续变化超过该时长强制发出一次 forced 唤醒；其他类型该对象必须为 null",
        "连续动画的最大等待上限", need("P07/G-18：持续动画在 max_wait 时 forced 一次，避免无限等稳态")),
    field("source.frame_change.cooldown_ms", UINT, "100", "", HOT, FREE, RW,
        "kind=frame_change 时 0..=60000；两次唤醒之间的最小间隔，冷却中的变化合并延后不丢失；其他类型该对象必须为 null",
        "相邻唤醒的最小冷却时间", need("P07/G-18：冷却内的变化有界合并且不丢")),
    field("source.frame_change.noise_filter", FieldType::Enum(crate::change::NoiseFilter::VALUES), "\"standard\"", "", HOT, FREE, RW,
        "取值 off | standard | strict；kind=frame_change 时默认 standard；其他类型该对象必须为 null",
        "本地变化噪声过滤档位；具体阈值/算法版本是宿主实现策略，不是用户契约定值", need("P07/G-18：噪声过滤与鼠标/动画误报抑制；三档是设计推荐枚举")),
    field("source.call_only", BOOL, "null", "", HOT, FREE, RW,
        "仅 kind=signal 时可为 true；为 true 时 source.signal.name 必须是 `*`；其他类型必须为 null 或 false",
        "仅供调用：具名广播在匹配阶段跳过该端点，不记 fire、不占配额，只接受按句柄的调用",
        need("审计 F3：普通广播不得启动仅供调用的函数；扣配额之前排除非调用消息")),

    // schedule
    field("schedule.priority", UINT, "1", "", HOT, FREE, RW,
        "0–255", "同级按到期时间；数值大者先发射", early(780)),
    field("schedule.missed", FieldType::Enum(Missed::VALUES), "\"skip\"", "", HOT, RE_ADMIT, RW,
        "取值 skip | coalesce | catch_up", "周期错过时隙时的处理", design(124)),
    field("schedule.max_inflight", UINT, "null", "null 表示默认：周期模型 Trigger 为 4，其余为 1（ARCHITECTURE.md §5）", HOT, FREE, RW,
        "给出时 ≥ 1", "同一 Trigger 的在途轮次上限",
        need("ARCHITECTURE.md §5 给出默认值（周期模型 4，其余 1）；原始材料未规定")),
    field(
        "schedule.max_catch_up",
        UINT,
        "null",
        "",
        HOT,
        RE_ADMIT,
        RW,
        "missed=catch_up 时必填且 1..=65536；其他取值必须为 null",
        "catch_up 最多补的轮数",
        need("ARCHITECTURE.md §5 的 catch_up 上限；原始材料未规定"),
    ),

    // limits
    field("limits.max_fires", UINT, "null", "可省略；须与 expires_at_us 至少给一个", HOT, RE_ADMIT, RW,
        "给出时 ≥ 1；kind=once 时只能为 null 或 1；与 expires_at_us 至少给一个",
        "最大轮数，耗尽即结束；续订不增加", asst(119, 4102)),
    field("limits.expires_at_us", UINT, "null", "可省略；须与 max_fires 至少给一个", HOT, FREE, RW,
        "给出时 ≥ 1（绝对单调微秒）；与 max_fires 至少给一个",
        "绝对到期时刻；暂停期间继续计时", design(54)),
    field("limits.budget.rpm_class", FieldType::Enum(RpmClass::VALUES), "\"shared\"", "", DRAIN, RE_ADMIT, RW,
        "模型 + 周期必须 reserved；模型 + 其他来源必须 shared；程序与宏目标必须 shared；voice 要求模型 + external",
        "模型额度池：周期预留、共享剩余、语音独立预留", user(50, 3441)),
    field("limits.budget.burst", UINT, "null", "", DRAIN, RE_ADMIT, RW,
        "给出时 ≥ 1；仅模型目标；rpm_class=voice 时必须为 null",
        "临时提额（额外 RPM）", user(50, 3441)),
    field("limits.budget.burst_ttl_ms", UINT, "null", "", DRAIN, RE_ADMIT, RW,
        "给出时 ≥ 1；burst 为 null 时必须为 null；burst 的约束同样适用",
        "临时提额的期限（毫秒），到期收回",
        need("U050 L3441 临时提额绑定 Trigger、额度、TTL，内核 grant_burst(h, extra, until_us) 带到期时刻（kernel/src/admission.rs:230）")),

    // target
    field("target.kind", FieldType::Enum(TargetKind::VALUES), "\"llm\"", "", DRAIN, RE_ADMIT, RW,
        "取值 llm | program | macro", "一轮执行什么；改动在在途轮次排空后生效", user(20, 839)),
    field("target.program.id", UINT, "0", "", DRAIN, FREE, RW,
        "kind=program 时对象必填且 ≥ 1（u64::MAX 为内核程序）；其他类型该对象必须为 null",
        "程序（编译版本）标识，由可信宿主映射", design(122)),
    field("target.program.version", UINT, "null", "null 表示宿主当前版本", DRAIN, FREE, RW,
        "给出时 ≥ 1", "固定版本；热切换由宿主执行", asst(45, 1359)),
    field("target.program.function", NAME, "\"\"", "", DRAIN, FREE, RW,
        "kind=program 时必填，只含字母、数字、下划线，至多 128 字节", "具名函数入口，如 predict", user(26, 1583)),
    field("target.policy", FieldType::Enum(Policy::VALUES), "\"inherit\"", "旧 Trigger 的 policy 为 None 即继承程序默认", DRAIN, FREE, RW,
        "kind≠program 时必须 inherit", "同一程序被多个 Trigger 指向时的事件排队策略", user(22, 1009)),
    field("target.exclusive_instance", BOOL, "false", "", DRAIN, FREE, RW,
        "为 true 时要求 kind=program 且不是内核程序",
        "需要可被操作系统强制终止的独占执行实例", asst(50, 1576)),
    field("target.macro.id", UINT, "0", "", DRAIN, FREE, RW,
        "kind=macro 时对象必填且 ≥ 1；其他类型该对象必须为 null", "宏标识", user(60, 4517)),
    field("target.macro.version", UINT, "null", "null 表示宿主当前版本", DRAIN, FREE, RW,
        "给出时 ≥ 1", "宏的固定版本，配合版本化授权", asst(130, 4658)),

    // inference
    field("inference.model", NAME, "null", "null 表示宿主默认模型", HOT, FREE, RW,
        "仅模型目标可设；给出时非空、不含空白、至多 128 字节", "模型名", asst(109, 3631)),
    field("inference.provider", NAME, "null", "null 表示宿主默认供应端", HOT, FREE, RW,
        "仅模型目标可设；给出时非空、不含空白、至多 128 字节", "供应端（官方或第三方）",
        need("ARCHITECTURE.md §3 列出；原始材料未规定 Trigger 级供应端字段（scout-thread-trigger §1.3）")),
    field("inference.effort", FieldType::Enum(Effort::VALUES), "\"none\"", "现有 Profile 默认 none（DESIGN.md:103）", HOT, FREE, RW,
        "仅模型目标；非模型目标必须保持默认", "思考强度", user(18, 692)),
    field("inference.protocol", FieldType::Enum(Protocol::VALUES), "\"functions\"", "现有 Profile 默认 functions（DESIGN.md:103）", IMMUTABLE, FREE, R,
        "仅模型目标；非模型目标必须保持默认；已绑定实例不可原位改协议（immutable）",
        "输出协议；与绑定的不可变前缀、配方、菜单和解析器同源，`set` 拒绝并保持原实例不变；换协议需 `copy`/`new` 等相容替换绑定到协议匹配的前缀",
        user(40, 2855)),
    field("inference.max_output", UINT, "null", "null 表示供应端默认", HOT, FREE, RW,
        "仅模型目标；给出时 ≥ 1", "单轮最大输出 Token",
        need("ARCHITECTURE.md §3 与 §8 的 ModelRequest.max_output；原始材料未规定")),
    field("inference.target_ttfa_ms", UINT, "null", "不设时延目标", HOT, FREE, RW,
        "仅模型目标；给出时 ≥ 1", "目标 TTFA（毫秒），软调度目标：优先按 opportunity→首次被接受动作计量；不取消合法动作、不放宽 validity/权限/准入", asst(33, 832)),
    field("inference.tool_search", FieldType::Enum(ToolSearch::VALUES), "\"off\"", "Ring 2 默认不配置，Ring 1 默认关闭（DESIGN.md:359–360）", HOT, FREE, RW,
        "仅模型目标；on 要求 protocol=functions 且 input.tools.core=true",
        "是否允许供应端的工具搜索（设计默认值，不是执行限制）", user(42, 3096)),

    // context
    field("context.anchor", NAME, "\"base\"", "实现需要：宿主创建的根 Trigger 也用 base 指向根检查点", HOT, FREE, RW,
        "`base`、`self`、`T<正整数>[.<正整数>]`、`C<数字>` 或 `node:<非空>`；至多 128 字节",
        "不可变前缀的引用：本轮起点、本轮提交后、指定 Trigger 的当前前缀或显式节点", user(58, 4109)),
    field("context.follow", BOOL, "true", "", HOT, FREE, RW,
        "布尔值", "后续轮沿最近提交的分支推进（真）或从同一初始前缀分叉（假）",
        need("沿用浏览器宿主 Route.follow（kernel/src/browser.rs:52）；原始材料未规定（scout-thread-trigger §1.6）")),
    field("context.rewind_after", UINT, "null", "", HOT, FREE, RW,
        "给出时 1–100", "按提交次数回溯到锚点",
        need("沿用浏览器宿主 Route.rewind_after 及其 1–100 范围（kernel/src/browser.rs:145、240）；原始材料未规定")),
    field("context.rewind_gate.tokens", UINT, "null", "", HOT, FREE, RW,
        "给出时 ≥ 1；三个门禁至多给一个", "按累计 Token 门禁回溯", user(52, 3626)),
    field("context.rewind_gate.bytes", UINT, "null", "", HOT, FREE, RW,
        "给出时 ≥ 1；三个门禁至多给一个", "按累计字节门禁回溯", user(52, 3626)),
    field("context.rewind_gate.turns", UINT, "null", "", HOT, FREE, RW,
        "给出时 ≥ 1；三个门禁至多给一个", "按累计轮数门禁回溯", user(52, 3626)),
    field("context.edit", EDITS, "[]", "", DRAIN, FREE, RW,
        "至多 64 项；每项为 `{\"Keep\":n}`、`{\"Delete\":n}` 或 `{\"Edit\":[n,文本]}`，n ≥ 1；文本至多 65536 字节",
        "生成下一前缀前施加的上下文编辑", user(62, 4665)),

    // input
    field("input.blocks[*].kind", FieldType::Enum(BlockKind::VALUES), "\"text\"", "", DRAIN, FREE, RW,
        "取值 text | image | video | audio | timing | tools | program | receipts | sql；blocks 至多 32 个；启用的 image/video 块显式引用同一 capture feed 时 kind 必须一致（不得同时有 image 与 video）",
        "注入块的类型", user(38, 2666)),
    field("input.blocks[*].text", STR, "\"\"", "", HOT, FREE, RW,
        "仅 kind=text 可非空；至多 65536 字节", "注入文本：指令、消息、Agent 通信、动作回执", user(54, 3638)),
    field("input.blocks[*].source", NAME, "null", "", DRAIN, FREE, RW,
        "image | video：feed:<id> 且存在于 capture.feeds；audio：program:<id>.<name>；program：program:<id>.<name> 或已存在的 feed:<id>；sql：sql:<name>；receipts：receipts；program | sql | receipts 也可取 signal（当前轮次的信号负载，仅 source.kind 为 signal 或 external 时）；text | timing | tools 必须为 null；至多 128 字节",
        "提供该块的 Feed 或程序", asst(87, 2848)),
    field("input.blocks[*].params", OBJECT, "{}", "", DRAIN, FREE, RW,
        "JSON 对象；其中的字符串至多 65536 字节", "块类型的附加参数",
        need("ARCHITECTURE.md §3 列出；各块类型的附加参数，原始材料未规定")),
    field("input.blocks[*].preroll_ms", UINT, "0", "CaptureSpec 默认 0（P771）", DRAIN, FREE, RW,
        "0–10000；有来源的块才可大于 0", "触发前提前准备该块的时间", user(38, 2666)),
    field("input.blocks[*].sample_at", FieldType::Enum(SampleAt::VALUES), "\"latest\"", "实现需要：现有 Feed 在组装请求时取最新可用数据", DRAIN, FREE, RW,
        "取值 event | latest | history | reference；无来源的块必须为 latest",
        "该输入的采样时机", asst(82, 2659)),
    field("input.blocks[*].max_age_ms", UINT, "null", "", DRAIN, FREE, RW,
        "给出时 ≥ 1；无来源的块必须为 null", "该输入的最大有效年龄", asst(82, 2659)),
    field("input.blocks[*].enabled", BOOL, "true", "", HOT, FREE, RW,
        "布尔值", "是否注入该块",
        need("ARCHITECTURE.md §3 列出；关闭某个注入块，原始材料未规定")),
    field("input.tools.core", BOOL, "true", "", DRAIN, FREE, RW,
        "布尔值", "是否携带开头公有的核心工具", user(40, 2855)),
    field("input.tools.tail", NAMELIST, "[]", "", DRAIN, FREE, RW,
        "至多 64 个；每个名称非空、不含空白、至多 128 字节；不重复", "本 Trigger 注入的尾部工具", user(38, 2666)),

    // capture
    field("capture.feeds[*].id", UINT, "0", "", DRAIN, FREE, RW,
        "同一 Trigger 内不重复；feeds 至多 8 个；不得等于 4294967294（与 CAPTURE_FEED_ID_OFFSET 组合后映射到保留的 view Feed 内部 id，始终拒绝）；view.enabled=true 时也不得等于 2147483646（精确保留 id）", "Feed 标识",
        need("沿用 prompt::Feed.id（kernel/src/prompt.rs:126）；原始材料未规定")),
    field("capture.feeds[*].roi.x", INT, "0", "roi 为 null 时不适用", DRAIN, FREE, RW,
        "x + (w − 1) ≤ 2147483647", "ROI 左上角 X（物理像素，可为负）", user(18, 692)),
    field("capture.feeds[*].roi.y", INT, "0", "roi 为 null 时不适用", DRAIN, FREE, RW,
        "y + (h − 1) ≤ 2147483647", "ROI 左上角 Y（物理像素，可为负）", user(18, 692)),
    field("capture.feeds[*].roi.w", UINT, "0", "roi 为 null 时不适用", DRAIN, FREE, RW,
        "≥ 1", "ROI 宽（物理像素）", user(18, 692)),
    field("capture.feeds[*].roi.h", UINT, "0", "roi 为 null 时不适用", DRAIN, FREE, RW,
        "≥ 1", "ROI 高（物理像素）", user(18, 692)),
    field("capture.feeds[*].scale", FieldType::Enum(Scale::VALUES), "\"device\"", "", DRAIN, FREE, RW,
        "取值 css | device", "坐标与像素空间", user(18, 692)),
    field("capture.feeds[*].window.latest.count", UINT, "2", "浏览器宿主默认 2 帧（browser/run.mjs:295）", DRAIN, FREE, RW,
        "1–8", "取最近若干帧",
        need("沿用浏览器宿主默认 2 帧（browser/run.mjs:295）与 1–8 范围（kernel/src/browser.rs:237）；原始材料未规定")),
    field("capture.feeds[*].window.latest.max_age_ms", UINT, "1000", "浏览器预卷队列取最近 1 秒内的帧", DRAIN, FREE, RW,
        "≥ 1", "最近帧的最大年龄",
        need("沿用浏览器预卷队列每轮取最近 1 秒内的帧（commands.md 行11824）；原始材料未规定")),
    field("capture.feeds[*].window.at_ms", INT, "null", "", DRAIN, FREE, RW,
        "给出时与 latest、range_ms、preroll_ms 互斥", "取某一时刻的帧；负数表示触发时刻之前", user(90, 7568)),
    field("capture.feeds[*].window.range_ms", INTPAIR, "null", "", DRAIN, FREE, RW,
        "[a, b] 且 a < b；与 latest、at_ms、preroll_ms 互斥", "取时间区间内的帧", user(90, 7568)),
    field("capture.feeds[*].window.fps", FLOAT, "null", "", DRAIN, FREE, RW,
        "0.1–120；range_ms 与 preroll_ms 模式必填，latest 与 at_ms 模式必须为 null",
        "区间或预卷窗口内的取样帧率", user(90, 7568)),
    field("capture.feeds[*].window.preroll_ms", UINT, "null", "", DRAIN, FREE, RW,
        "给出时 ≥ 1；与 latest、at_ms、range_ms 互斥", "取触发前这段时间内的帧", user(38, 2666)),
    field("capture.feeds[*].formats", NAMELIST, "[\"raw\"]", "实现需要：默认只取原图", DRAIN, FREE, RW,
        "非空、不重复、至多 9 个，每个名称至多 128 字节；取值 raw | flow | rgb | rank | slit | boxes | glyph | trail | grid",
        "视频转图像编码，可多选并发", user(90, 7568)),
    field("capture.feeds[*].quality", UINT, "90", "浏览器宿主默认 90（browser/run.mjs:155）", DRAIN, FREE, RW,
        "20–100", "编码质量",
        need("沿用浏览器宿主默认 90 与 20–100 范围（browser/run.mjs:155、browser/timeline.mjs:12）；原始材料未规定")),
    field("capture.feeds[*].detail", FieldType::Enum(Detail::VALUES), "\"high\"", "", DRAIN, FREE, RW,
        "取值 low | high", "供应端图像细节等级", early(770)),
    field("capture.feeds[*].max_frames", UINT, "64", "媒体草稿单次渲染上限 64 帧", DRAIN, FREE, RW,
        "≥ 1", "该 Feed 单轮最多交付的帧数",
        need("沿用媒体草稿单次渲染上限 64 帧（kernel/src/browser/media.rs:265）；原始材料未规定")),
    field("capture.feeds[*].max_bytes", UINT, "201326592", "媒体草稿 192 MiB 上限", DRAIN, FREE, RW,
        "≥ 1", "该 Feed 单轮最多交付的解码像素字节数",
        need("沿用媒体草稿 192 MiB 上限（kernel/src/browser/media.rs:276）；原始材料未规定")),
    field("capture.budget.max_images", UINT, "null", "默认不设上限", DRAIN, FREE, RW,
        "给出时 ≥ 1", "单轮图像总数上限",
        need("ARCHITECTURE.md §3 列出；原始材料未规定，默认不设上限，由宿主裁决")),
    field("capture.budget.max_bytes", UINT, "null", "默认不设上限", DRAIN, FREE, RW,
        "给出时 ≥ 1", "单轮图像总字节上限",
        need("ARCHITECTURE.md §3 列出；原始材料未规定，默认不设上限，由宿主裁决")),
    field("capture.budget.max_tokens", UINT, "null", "默认不设上限，由宿主按供应端规则裁决", DRAIN, FREE, RW,
        "给出时 ≥ 1", "单轮视觉 Token 上限", early(104)),

    // view (G-17 active observation control plane)
    field("view.enabled", BOOL, "false", "默认关闭：未显式启用的 Trigger 不提供 view 工具", HOT, FREE, RW,
        "布尔值；仅模型目标可用", "是否向本 Trigger 的模型轮提供 `view` 主动观察工具（只作用于自身、下一次实际模型请求）",
        need("G-17 P0：模型主动观察必须由正式配置显式启用，默认不扩大能力面（W-P875、W-P917-925、U090）")),
    field("view.modes", NAMELIST, "[]", "空表示全部内置预设", HOT, FREE, RW,
        "至多 5 个、不重复；取值 wide | roi | flow | burst_rgb | burst_grid", "允许的视角/帧结构预设",
        need("G-17：预设名称与数量由实现确定（W-P875）；preset 固定 format 与所需窗口")),
    field("view.max_fps", FLOAT, "30.0", "", HOT, FREE, RW,
        "0.1–120", "view 的 range/preroll 取样帧率上限",
        need("G-17：帧率必须有界；沿用 capture.feeds.window.fps 的 0.1–120 范围")),
    field("view.max_window_ms", UINT, "2000", "", HOT, FREE, RW,
        "1–10000", "view 的单次时间窗、最大帧龄与预卷时长上限（毫秒）",
        need("G-17：时间窗必须有界；默认 2 秒覆盖 1 Hz 模型轮所需感知窗")),
    field("view.max_ttl_ms", UINT, "5000", "ttl_ms 省略时也取该值", HOT, FREE, RW,
        "1–60000", "预约视角的存活期上限（毫秒）；到期自动退回默认配方并审计",
        need("G-20：临时视角 TTL 自动衰减；默认 5 秒内至少覆盖一个 1 Hz 周期槽")),
    field("view.max_ttl_turns", UINT, "2", "", HOT, FREE, RW,
        "1–8", "ttl_turns 可预约的最多实际模型轮数",
        need("G-20：预约次数有界；默认单次预约可用 1 轮，最多声明到本上限")),
    field("view.max_pure_rounds", UINT, "2", "", HOT, FREE, RW,
        "1–8", "连续纯 view 观察轮上限；超限拒绝新的 view，直到本轮出现动作",
        need("G-20 连续纯切镜熔断：沿用原始设计“连续纯 view 回合最多 2 次”（W-P623）")),

    // output
    field("output.actions", NAMELIST, "[]", "空表示未声明（不限制）", HOT, FREE, RW,
        "空表示未声明；至多 64 个；每个名称非空、不含空白、至多 128 字节；不重复", "本轮允许输出的动作白名单", asst(87, 2848)),
    field("output.macros", NAMELIST, "[]", "空表示未声明（不限制）", HOT, FREE, RW,
        "空表示未声明；至多 64 个；每个名称非空、不含空白、至多 128 字节；不重复", "本轮允许调用的宏白名单", user(60, 4517)),
    field("output.lifecycle", NAMELIST, "[]", "空表示未声明（不限制）", HOT, FREE, RW,
        "空表示未声明；至多 64 个；每个动词至多 128 字节；取值 fire | renew | pause | resume | stop | delete | copy | new，不重复",
        "本轮允许输出的生命周期动词", asst(87, 2848)),
    field("output.free_text", BOOL, "true", "实现需要：现有解析不拒绝自由文本", HOT, FREE, RW,
        "布尔值", "是否允许协议之外的自然语言文本", asst(87, 2848)),
    field("output.max_actions", UINT, "128", "内核每轮动作上限 128（kernel/src/tools.rs:13）", HOT, FREE, RW,
        "≥ 1", "单轮最多派发的动作数",
        need("沿用内核每轮动作上限 128（kernel/src/tools.rs:13）；原始材料未规定")),

    // validity
    field("validity.max_age_ms", UINT, "null", "未声明即全部保留（A099 L3305）", DRAIN, FREE, RW,
        "给出时 ≥ 1", "硬截止 `action_start <= anchor + max_age_ms`；`anchor=min(opportunity_us, 本轮实际使用观测的最早时间戳)`。periodic 的 opportunity 是计划 due，事件轮是到达时刻；无观测用 opportunity。准入/装配/排队时间都消耗它，不能借 target 续命", user(46, 3186)),
    field("validity.skip_after_newer_success", BOOL, "false", "", DRAIN, FREE, RW,
        "布尔值", "更新轮成功操作冲突资源后跳过旧动作", asst(99, 3305)),
    field("validity.guards[*].kind", FieldType::Enum(GuardKind::VALUES), "\"builtin\"", "", DRAIN, FREE, RW,
        "取值 builtin | program；guards 至多 16 个", "最终验证的类型", user(48, 3312)),
    field("validity.guards[*].entry", NAME, "\"*\"", "实现需要：默认绑定全部入口", DRAIN, FREE, RW,
        "`*`（全部入口）或内核动作入口名，如 click、move、speak；至多 128 字节",
        "最终验证绑定的动作入口",
        need("内核 set_guard(h, method, …) 按动作入口绑定（kernel/src/tools/guarded.rs:44），契约需要指明入口")),
    field("validity.guards[*].params", OBJECT, "{}", "", DRAIN, FREE, RW,
        "builtin：只含 `foreground_window: \"unchanged\"` 或 `target_visible: true`；program：只含 `program: \"P<十进制修订号>.<函数>\"`（规范编码必须带大写 P，不接受裸数字或 P.函数；CONTRACT 占位符 `<程序>.<函数>` 即此编码），名称至多 128 字节；其中的字符串至多 65536 字节",
        "最终验证的参数", asst(99, 3305)),

    // lifecycle
    field("lifecycle.enabled", BOOL, "true", "", HOT, FREE, RW,
        "布尔值", "是否允许新的发射；暂停保留相位与额度", early(792)),
    field("lifecycle.renew_mode", FieldType::Enum(RenewMode::VALUES), "\"explicit\"", "", HOT, FREE, RW,
        "取值 explicit | auto | once", "正常完成后的续订方式", asst(126, 4510)),
    field("lifecycle.grace", BOOL, "false", "", IMMUTABLE, FREE, R,
        "布尔值；创建后不可改", "常驻确认：来源事件启动的每轮仍是确认轮并需显式续订，但照普通轮计一次 fire；仅静默后一次 Event::Grace 确认免 fire", user(6, 190)),
];

fn parsed() -> &'static [(FieldPath, &'static FieldSpec)] {
    static PARSED: OnceLock<Vec<(FieldPath, &'static FieldSpec)>> = OnceLock::new();
    PARSED.get_or_init(|| {
        FIELDS
            .iter()
            .map(|spec| {
                (
                    FieldPath::parse(spec.path).expect("registry path is canonical"),
                    spec,
                )
            })
            .collect()
    })
}

/// What the tree has at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Leaf(&'static FieldSpec),
    /// An object node with named children.
    Struct,
    /// An array whose elements are objects addressed by position.
    StructList,
    Unknown,
}

/// Classify a path against the registry.
pub fn classify(path: &FieldPath) -> NodeKind {
    let mut kind = NodeKind::Unknown;
    for (spec_path, spec) in parsed() {
        if spec_path.matches(path) {
            return NodeKind::Leaf(spec);
        }
        if spec_path.len() > path.len() && path.compatible_prefix(spec_path) {
            let next = &spec_path.segments()[path.len()];
            let found = match next {
                Segment::Name(_) => NodeKind::Struct,
                Segment::Index(_) => NodeKind::StructList,
            };
            if kind == NodeKind::Unknown {
                kind = found;
            }
        }
    }
    kind
}

/// The rule of the leaf at a path; `[*]` in either path matches.
pub fn lookup(path: &FieldPath) -> Option<&'static FieldSpec> {
    parsed()
        .iter()
        .find(|(spec_path, _)| spec_path.matches(path))
        .map(|(_, spec)| *spec)
}

/// The rule of the leaf at a path given as text.
pub fn spec(path: &str) -> Option<&'static FieldSpec> {
    FieldPath::parse(path).ok().and_then(|p| lookup(&p))
}

/// Every leaf under a path prefix, in registry order. `[*]` matches on
/// either side, so a concrete path finds its registry leaves too.
pub fn leaves_under(prefix: &FieldPath) -> impl Iterator<Item = &'static FieldSpec> {
    parsed()
        .iter()
        .filter(move |(spec_path, _)| prefix.compatible_prefix(spec_path))
        .map(|(_, spec)| *spec)
}

/// Pre-parsed leaf path and specification pairs under a path prefix.
pub(crate) fn leaf_paths_under(
    prefix: &FieldPath,
) -> impl Iterator<Item = (&'static FieldPath, &'static FieldSpec)> {
    parsed()
        .iter()
        .filter(move |(spec_path, _)| prefix.compatible_prefix(spec_path))
        .map(|(spec_path, spec)| (spec_path, *spec))
}

/// The registry default of a leaf as JSON.
pub fn default_value(spec: &FieldSpec) -> Value {
    serde_json::from_str(spec.default).expect("registry default is JSON")
}

/// The object at `path` with every leaf at its registry default. Optional
/// objects inside it stay absent. `None` when the path has no leaves or
/// contains a list of objects.
pub fn default_node(path: &FieldPath) -> Option<Value> {
    let mut node = Value::Object(serde_json::Map::new());
    let mut any = false;
    for (spec_path, spec) in parsed() {
        if spec_path.len() <= path.len() || !path.compatible_prefix(spec_path) {
            continue;
        }
        let relative = &spec_path.segments()[path.len()..];
        let mut current = &mut node;
        let mut nested_optional = false;
        for (depth, segment) in relative[..relative.len() - 1].iter().enumerate() {
            let Segment::Name(name) = segment else {
                return None;
            };
            let prefix_len = path.len() + depth + 1;
            if optional_segments_match(&spec_path.segments()[..prefix_len]) {
                nested_optional = true;
                break;
            }
            if !current.get(name).is_some_and(Value::is_object) {
                current
                    .as_object_mut()?
                    .insert(name.clone(), Value::Object(serde_json::Map::new()));
            }
            current = current.get_mut(name)?;
        }
        if nested_optional {
            continue;
        }
        if let Segment::Name(name) = relative.last()? {
            current
                .as_object_mut()?
                .insert(name.clone(), default_value(spec));
            any = true;
        }
    }
    any.then_some(node)
}
