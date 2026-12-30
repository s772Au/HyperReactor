//! Host-side control plane. Only route complete, authenticated tg calls here.
//!
//! The management language is the contract's: `contract::tg` parses one line,
//! `contract::manage` applies it to permission storage, versioned
//! configurations and runtime state, and this module carries the returned
//! effects out on the kernel and hands the receipt back.
//!
//! Instances the harness manages keep their versioned configuration here. The
//! kernel slot mirrors it. The kernel's version is the one the model sees: a
//! host that edits a managed instance through `Kernel::replace_config` is
//! adopted as it stands, and the next model edit continues from the kernel's
//! version.
use crate::{
    Decision, Handle, Kernel, Outcome, Rights, Ring, State, Turn,
    contract::{
        Actor, ConfigEvent, ConfigEventKind, ConfigStore, ConfigVersion, PatchMode, StateParts,
        TriggerConfig, apply_patch,
        config::{self, BlockKind, BlockSpec, FeedSpec, FeedWindow, LatestWindow, SourceKind, TargetKind},
        manage::{self, BASE_SELF_RIGHTS, Bits, Effect, GrantChange, Host, World},
        perm::{Level, PermStore, Principal, Right, Rings, Seed, Verb, may_manage},
        tg::{self, Anchor, ErrorCode, Exposure, StopScope, TgCommand, TgError},
    },
    inference::{Effort, Protocol},
    prompt::{Block, CachePoint, Kind},
    triggers::{Event, Source},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Denied,
    Capacity,
    /// The line is longer than the grammar accepts.
    TooLong,
}
type Result<T> = std::result::Result<T, Error>;
use Error::*;

/// What a management operation left behind.
#[derive(Debug, Clone, PartialEq)]
pub enum HarnessEvent {
    /// A configuration change; it is also in the kernel's own queue.
    Config(ConfigEvent),
    /// A grant was issued (`granted`) or revoked.
    GrantChanged {
        holder: String,
        target: String,
        right: String,
        level: Level,
        granted: bool,
        by: String,
        at_us: u64,
    },
    /// The issuing Trigger renewed itself.
    Renewed { trigger: String },
}

/// A failure a test forces into one step of a creation command, to prove that
/// a refusal leaves the world as it was. It stays in the production build
/// because the tests that need it are integration tests: they link against
/// the ordinary library, where `#[cfg(test)]` items do not exist. It does
/// nothing unless a test sets it with `Harness::inject_fault`, and only the
/// steps of `new`, `copy` and `reincarnate` look at it.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessFault {
    /// The anchor cannot be resolved.
    Anchor,
    /// No prefix fits the configuration.
    Bind,
    /// No slot or generation is free.
    Slot,
    /// The Ring of the caller may not manage the Ring of the target.
    Ring,
    /// The kernel refuses the instance.
    Adopt,
    /// The commit phase of a creation command does not start. Every other
    /// command ignores it.
    Commit,
}

/// Authorization names of the old hosts. The first eight have contract
/// objects; the last two belong to the browser host alone.
const OPS: &[&str] = &[
    "get", "new", "copy", "text", "ms", "effort", "pause", "delete", "macro", "policy",
];

/// The command one row of [`tg::COMMANDS`] spells.
fn schema_op(syntax: &str) -> Option<tg::Op> {
    let first = syntax.split_whitespace().next()?;
    if first == "+" || first.ends_with('+') {
        Some(tg::Op::Renew)
    } else {
        tg::Op::parse(first)
    }
}
/// Native tool schema for a Functions prefix, generated from the commands
/// this exposure carries. An exposure never grants a permission: every
/// command is still checked against the grants and the Ring policy.
pub fn schema_for(exposure: Exposure) -> Value {
    use std::fmt::Write as _;
    let mut description = String::with_capacity(2048);
    let _ = write!(&mut description, "One command. {} Commands: ", exposure.grammar());
    let mut first = true;
    for (syntax, meaning) in tg::COMMANDS {
        if schema_op(syntax).is_none_or(|op| exposure.allows(op)) {
            if !first {
                description.push_str("; ");
            }
            first = false;
            let _ = write!(&mut description, "{syntax}: {meaning}");
        }
    }
    json!({"type":"function","name":"tg","description":description,"parameters":{"type":"object","properties":{"cmd":{"type":"string"}},"required":["cmd"],"additionalProperties":false}})
}
/// Optional native tool schema for a Functions prefix, generated from the tg grammar.
pub fn schema() -> Value {
    schema_for(Exposure::complete(config::Ring::System))
}

pub(crate) fn id(h: Handle) -> String {
    let mut out = String::new();
    write_id(&mut out, h);
    out
}

fn write_id(out: &mut String, h: Handle) {
    use std::fmt::Write;
    if h.generation == 1 {
        let _ = write!(out, "T{}", h.slot + 1);
    } else {
        let _ = write!(out, "T{}.{}", h.slot + 1, h.generation);
    }
}
fn valid(op: &str) -> bool {
    let name = op
        .strip_prefix("@@")
        .or_else(|| op.strip_prefix('@'))
        .unwrap_or(op);
    OPS.contains(&name) || rights_of(name).is_some()
}
fn ceiling(op: &str) -> Rights {
    match op {
        "text" | "macro" | "policy" => Rights::MESSAGE,
        "ms" => Rights::FREQUENCY,
        "effort" => Rights::INFERENCE,
        "delete" => Rights::REVOKE,
        _ => Rights::FIRE,
    }
}
fn split(s: &str) -> (&str, &str) {
    s.split_once(char::is_whitespace)
        .map_or((s, ""), |(a, b)| (a, b.trim_start()))
}
/// The bare name and the level of an authorization name: `text`, `@text`, `@@text`.
fn split_marks(op: &str) -> Option<(&str, Level)> {
    let (name, level) = if let Some(name) = op.strip_prefix("@@") {
        (name, Level::ManageManage)
    } else if let Some(name) = op.strip_prefix('@') {
        (name, Level::Manage)
    } else {
        (op, Level::Use)
    };
    valid(name).then_some((name, level))
}
/// The contract rights an authorization name stands for: a contract object
/// such as `read`, `new` or `write:source.period_ms`, a registry alias such
/// as `text`, or one of the legacy spellings. `pause` covered both pausing
/// and resuming. `macro` and `policy` belong to the old browser host alone.
fn rights_of(name: &str) -> Option<Vec<Right>> {
    Some(match name {
        "get" => vec![Right::whole(Verb::Read)],
        "pause" => vec![Right::whole(Verb::Pause), Right::whole(Verb::Resume)],
        "macro" | "policy" => return None,
        other => vec![Right::parse(other).ok()?],
    })
}
/// The kernel permission bits a revocation takes away.
fn bits_rights(bits: &Bits) -> Rights {
    let Bits::Verbs(verbs) = bits else {
        return Rights::ALL;
    };
    verbs.iter().fold(Rights::default(), |rights, verb| {
        rights
            | match verb {
                Verb::Fire => Rights::FIRE,
                Verb::Renew => Rights::RENEW,
                Verb::Hid => Rights::HID,
                Verb::Tts => Rights::TTS,
                Verb::Hud => Rights::HUD,
                Verb::Virtual => Rights::VIRTUAL,
                Verb::Commit => Rights::COMMIT,
                Verb::Revoke => Rights::REVOKE,
                Verb::Signal => Rights::SIGNAL,
                Verb::Run => Rights::RUN,
                Verb::View => Rights::VIEW,
                Verb::DelegateFrame => Rights::DELEGATE_FRAME,
                _ => Rights::default(),
            }
    })
}
/// Whether a revocation names capability bits only: the form `revoke <Tn>
/// <caps>` produces. `stop fire` and `stop all` are not of this kind.
fn capability_bits(bits: &Bits) -> bool {
    matches!(bits, Bits::Verbs(verbs) if !verbs.is_empty() && verbs.iter().all(|v| *v != Verb::Fire))
}
/// The names of a list of verbs, comma separated, as an event note spells them.
fn verb_names(verbs: &[Verb]) -> String {
    verbs
        .iter()
        .map(|verb| verb.as_str())
        .collect::<Vec<_>>()
        .join(",")
}
fn map_error(error: TgError) -> Error {
    match error.code() {
        ErrorCode::Budget => Capacity,
        ErrorCode::Ring | ErrorCode::Permission | ErrorCode::NotFound => Denied,
        _ => Invalid,
    }
}
fn map_replace(error: crate::triggers::ReplaceError) -> Error {
    use crate::triggers::ReplaceError;
    match error {
        ReplaceError::Admission => Capacity,
        ReplaceError::Unknown | ReplaceError::Ended => Denied,
        _ => Invalid,
    }
}
fn map_register(error: crate::triggers::RegisterError) -> Error {
    use crate::triggers::RegisterError;
    match error {
        RegisterError::Admission | RegisterError::Occupied | RegisterError::NoSuchSlot => Capacity,
        _ => Invalid,
    }
}
fn handle_of(text: &str, kernel: u64) -> Option<Handle> {
    let rest = text.strip_prefix('T')?;
    let (n, g) = rest.split_once('.').unwrap_or((rest, "1"));
    Some(Handle {
        kernel,
        slot: n.parse::<usize>().ok()?.checked_sub(1)?,
        generation: g.parse().ok()?,
    })
}
fn ring_of(ring: Ring) -> config::Ring {
    match ring {
        Ring::System => config::Ring::System,
        Ring::Supervisor => config::Ring::Supervisor,
        Ring::Reactor => config::Ring::Reactor,
    }
}
fn kernel_ring(ring: config::Ring) -> Ring {
    match ring {
        config::Ring::System => Ring::System,
        config::Ring::Supervisor => Ring::Supervisor,
        config::Ring::Reactor => Ring::Reactor,
    }
}
fn effort_of(effort: Effort) -> config::Effort {
    match effort {
        Effort::None => config::Effort::None,
        Effort::Low => config::Effort::Low,
        Effort::Medium => config::Effort::Medium,
        Effort::High => config::Effort::High,
        Effort::Xhigh => config::Effort::Xhigh,
        Effort::Max => config::Effort::Max,
    }
}
fn effort_back(effort: config::Effort) -> Effort {
    match effort {
        config::Effort::None => Effort::None,
        config::Effort::Low => Effort::Low,
        config::Effort::Medium => Effort::Medium,
        config::Effort::High => Effort::High,
        config::Effort::Xhigh => Effort::Xhigh,
        config::Effort::Max => Effort::Max,
    }
}

/// What the reducer needs from the kernel: the Ring directory, admission and
/// the ids a new instance may take.
struct Bridge<'a> {
    kernel: &'a mut Kernel,
    /// The vacancy selected under this command's exclusive Harness borrow.
    child_id: Option<String>,
    now: u64,
    /// The slot a `set` or `extend` replaces, so admission replaces its load.
    editing: Option<Handle>,
    /// The Trigger that issued the command.
    operator: String,
    /// The command creates an instance, which has to have a first timer slot.
    creating: bool,
    /// History anchors, for the reducer's own question whether one resolves.
    history: &'a History,
}
impl Rings for Bridge<'_> {
    fn ring(&self, trigger: &str) -> Option<config::Ring> {
        let h = handle_of(trigger, self.kernel.id)?;
        if id(h) != trigger {
            return None;
        }
        Some(ring_of(self.kernel.ring(h)?))
    }
}
impl Host for Bridge<'_> {
    fn admits(&mut self, config: &TriggerConfig) -> bool {
        self.kernel
            .can_admit(config, self.now, self.editing, self.creating)
    }
    fn resolve_anchor(&mut self, anchor: &Anchor, operator: &str) -> Option<String> {
        match anchor {
            Anchor::Base => Some("base".to_string()),
            Anchor::SelfAnchor => Some("self".to_string()),
            Anchor::Trigger(id) => self.ring(id).map(|_| id.clone()),
            // A history node: it has to exist, and the caller has to be allowed
            // to read it and the nodes before it. Nothing is bound here.
            Anchor::Checkpoint(_) | Anchor::Node(_) => {
                let caller = handle_of(operator, self.kernel.id).filter(|h| id(*h) == operator);
                self.history
                    .access(self.kernel, caller, node_id(anchor))
                    .ok()
                    .map(|_| anchor.to_string())
            }
        }
    }
    fn allocate_id(&mut self) -> Option<String> {
        self.child_id.take()
    }
    fn allocate_generation(&mut self, old: &str) -> Option<String> {
        // Only an instance with no round in flight can hand its slot on. The
        // one exception is the round that issues the command itself.
        let h = handle_of(old, self.kernel.id)?;
        let s = self.kernel.lookup(h)?;
        if s.active > 1 || (s.active == 1 && old != self.operator) {
            return None;
        }
        let (number, generation) = old.split_once('.').unwrap_or((old, "1"));
        Some(format!(
            "{number}.{}",
            generation.parse::<u64>().ok()?.checked_add(1)?
        ))
    }
}

/// Why a history anchor could not be used. The reason is a diagnostic for the
/// host: the Trigger that issued the command is only told that the anchor
/// cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorRefusal {
    /// The harness has no archive to resolve nodes in.
    NoArchive,
    /// The anchor names no node the archive holds.
    NotFound,
    /// The Ring of the caller may not manage the Ring the node was committed in.
    Ring,
    /// The caller may not read the node or a node whose items come before it.
    Denied,
    /// The prefix cannot be brought inside the context budget.
    Budget,
    /// The archive could not be read.
    Unavailable,
}

/// What the context budget cut from the prefix of a history anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorTrim {
    /// The gate that bounds the prefix: `tokens`, `bytes` or `turns`.
    pub gate: &'static str,
    /// The value of the gate.
    pub budget: u64,
    /// Accumulated amount of the whole prefix before the cut.
    pub before: u64,
    /// Accumulated amount of what is left.
    pub after: u64,
    /// The nodes that were cut, oldest first.
    pub cut: Vec<i64>,
    /// Why these nodes were cut and, when the cut stopped early, what stayed.
    pub reason: String,
}

/// What one anchor resolution did. These are diagnostics of the harness and
/// are not part of the contract's event queue: a refused command still leaves
/// no configuration event, no grant change and no instance behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnchorEvent {
    /// A history node was bound as the prefix of an instance.
    Bound {
        /// The Trigger that issued the command; `None` for the host itself.
        trigger: Option<String>,
        /// The anchor text the configuration carries.
        anchor: String,
        /// The node the prefix was taken from.
        node: i64,
        /// The nodes whose items the prefix holds, oldest first.
        prefix: Vec<i64>,
        /// What the context budget cut, if it cut anything.
        trimmed: Option<AnchorTrim>,
    },
    /// A history anchor was not used.
    Refused {
        trigger: Option<String>,
        anchor: String,
        reason: AnchorRefusal,
    },
}

/// A history anchor resolved for one caller.
struct NodeBinding {
    anchor: String,
    node: i64,
    prefix: Vec<i64>,
    trimmed: Option<AnchorTrim>,
    point: Arc<CachePoint>,
}

/// Everything a prefix taken over from an instance descends from.
#[derive(Default)]
struct Lineage {
    /// Nodes the configuration or the recipe names; each one is checked with
    /// the nodes before it.
    named: Vec<(i64, Anchor)>,
    /// The archived nodes the prefix itself holds, oldest first.
    chain: Vec<i64>,
}

/// The node an anchor names, if it names a history node. A `node:` id that is
/// not a number names nothing the archive can hold.
fn node_id(anchor: &Anchor) -> Option<i64> {
    match anchor {
        Anchor::Checkpoint(id) => i64::try_from(*id).ok(),
        Anchor::Node(text) => (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse().ok())
            .flatten(),
        _ => None,
    }
}

/// The anchor of a configuration when it names a history node.
fn node_anchor(text: &str) -> Option<Anchor> {
    Anchor::parse(text).filter(|anchor| matches!(anchor, Anchor::Checkpoint(_) | Anchor::Node(_)))
}

/// An anchor text that spells a checkpoint number no archive can hold:
/// `C` followed by digits that do not fit a node id. The contract's format
/// rule accepts it, so the harness has to refuse it instead of treating it as
/// an anchor that is not a node.
fn malformed_node_anchor(text: &str) -> bool {
    text.strip_prefix('C')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        && node_anchor(text).and_then(|anchor| node_id(&anchor)).is_none()
}

/// The family and the call id of a tool item, as `history.rs` pairs them.
#[cfg(feature = "sqlite")]
fn tool_key(item: &Value) -> Option<(&'static str, Option<&str>)> {
    let family: &'static str = match item["type"].as_str()? {
        "function_call" => "function_call",
        "custom_tool_call" => "custom_tool_call",
        "tool_search_call" => "tool_search_call",
        "function_call_output" => "function_call",
        "custom_tool_call_output" => "custom_tool_call",
        "tool_search_output" => "tool_search_call",
        _ => return None,
    };
    Some((family, item["call_id"].as_str()))
}

/// The segments each tool call and its result lie in.
#[cfg(feature = "sqlite")]
type Families<'a> = BTreeMap<(&'static str, &'a str), Vec<usize>>;

/// Whether `history.rs` protects an item from removal.
#[cfg(feature = "sqlite")]
fn protected(item: &Value) -> bool {
    matches!(item["role"].as_str(), Some("system" | "developer"))
}

/// What the truncation rule of `budget::plan_compaction` needs to know about
/// the segments of a prefix: which segments may be cut at all, and which
/// segments each tool call and its result lie in. A segment that carries a
/// system or developer item may never be cut, and a tool item without a call
/// id never leaves.
#[cfg(feature = "sqlite")]
fn cuttable(segments: &[(i64, Vec<Value>)]) -> (Vec<bool>, Families<'_>) {
    let ok: Vec<bool> = segments
        .iter()
        .map(|(_, items)| {
            !items.iter().any(protected)
                && !items
                    .iter()
                    .any(|item| tool_key(item).is_some_and(|(_, call)| call.is_none()))
        })
        .collect();
    let mut families: Families<'_> = BTreeMap::new();
    for (index, (_, items)) in segments.iter().enumerate() {
        for item in items {
            if let Some((family, Some(call))) = tool_key(item) {
                families.entry((family, call)).or_default().push(index);
            }
        }
    }
    (ok, families)
}

/// One archived item as the budget estimator counts it. An archived image
/// carries no geometry, so it is counted at the per-image cap.
#[cfg(feature = "sqlite")]
fn shape_item(item: &Value) -> crate::budget::Item {
    use crate::budget::{Detail, ImageShape, Part, Role};
    let role = match item["role"].as_str() {
        Some("system") => Role::System,
        Some("developer") => Role::Developer,
        Some("user") => Role::User,
        Some("assistant") => Role::Assistant,
        _ => match item["type"].as_str() {
            Some("function_call" | "custom_tool_call" | "tool_search_call") => Role::ToolCall,
            Some("function_call_output" | "custom_tool_call_output" | "tool_search_output") => {
                Role::ToolResult
            }
            _ => Role::Other,
        },
    };
    let mut parts = Vec::new();
    match &item["content"] {
        Value::String(text) => parts.push(Part::Text(text.clone())),
        Value::Array(blocks) => {
            for block in blocks {
                if block["type"] == "input_image" {
                    parts.push(Part::Image(ImageShape::new(u32::MAX, u32::MAX, Detail::High).pinned(crate::prompt::image_pinned(block))));
                } else if let Some(text) = block["text"].as_str() {
                    parts.push(Part::Text(text.to_owned()));
                } else {
                    parts.push(Part::Text(block.to_string()));
                }
            }
        }
        _ => {}
    }
    if parts.is_empty() {
        // A tool call or its result carries its payload outside `content`.
        parts.push(Part::Text(item.to_string()));
    }
    crate::budget::Item {
        role,
        call_id: item["call_id"].as_str().map(str::to_owned),
        parts,
        pinned: false,
        deletable: true,
    }
}

/// History anchors: the archive node anchors are resolved against and the
/// clearance every Trigger reaches in it. Without an archive no node anchor
/// resolves. The archive sits behind a mutex so that a harness stays `Sync`.
#[derive(Default)]
struct History {
    #[cfg(feature = "sqlite")]
    archive: Option<std::sync::Mutex<crate::history::Archive>>,
    clearance: BTreeMap<String, u8>,
    /// Semantic content categories a Trigger may read; empty by default.
    classes: BTreeMap<String, crate::content_class::ContentClass>,
}

impl History {
    /// The archive, locked for one resolution.
    #[cfg(feature = "sqlite")]
    fn archive(
        &self,
    ) -> std::result::Result<std::sync::MutexGuard<'_, crate::history::Archive>, AnchorRefusal>
    {
        self.archive
            .as_ref()
            .ok_or(AnchorRefusal::NoArchive)?
            .lock()
            .map_err(|_| AnchorRefusal::Unavailable)
    }
    /// The nodes whose items a round anchored at `node` starts from, in
    /// archive order: the nodes before it, or the node itself when it has no
    /// parent and its items are the whole context. `Ok` means the node
    /// exists, the Ring of the caller may manage the Ring the node was
    /// committed in, and the caller may read the node and every node of the
    /// prefix. Nothing is read from the archive and nothing is written.
    fn access(
        &self,
        kernel: &Kernel,
        caller: Option<Handle>,
        node: Option<i64>,
    ) -> std::result::Result<Vec<i64>, AnchorRefusal> {
        #[cfg(feature = "sqlite")]
        {
            let archive = self.archive()?;
            self.access_in(&archive, kernel, caller, node)
        }
        #[cfg(not(feature = "sqlite"))]
        {
            let _ = (kernel, caller, node);
            Err(AnchorRefusal::NoArchive)
        }
    }
    /// `access` on an archive that is already locked.
    #[cfg(feature = "sqlite")]
    fn access_in(
        &self,
        archive: &crate::history::Archive,
        kernel: &Kernel,
        caller: Option<Handle>,
        node: Option<i64>,
    ) -> std::result::Result<Vec<i64>, AnchorRefusal> {
        let node = node.ok_or(AnchorRefusal::NotFound)?;
        let info = archive
            .node(node)
            .map_err(|_| AnchorRefusal::Unavailable)?
            .ok_or(AnchorRefusal::NotFound)?;
        let chain = archive.chain(node).map_err(|_| AnchorRefusal::Unavailable)?;
        let prefix: Vec<i64> = if info.parent.is_some() {
            chain[..chain.len() - 1].to_vec()
        } else {
            chain.clone()
        };
        let who = match caller {
            None => crate::history::Principal::host(),
            Some(h) => {
                // The Ring of the caller has to manage the Ring the node was
                // committed in. A node the host saved has no Ring.
                if let Some(node_ring) = info.ring {
                    let ring = kernel.ring(h).ok_or(AnchorRefusal::Denied)?;
                    if !may_manage(ring_of(ring), ring_of(node_ring)) {
                        return Err(AnchorRefusal::Ring);
                    }
                }
                self.principal(kernel, caller)?
            }
        };
        for id in prefix.iter().copied().chain([node]) {
            if !archive.may_read(&who, id).map_err(|_| AnchorRefusal::Unavailable)? {
                return Err(AnchorRefusal::Denied);
            }
        }
        Ok(prefix)
    }
    /// The archive identity of a caller: the trusted host, or the Trigger
    /// with the clearance the host gave it.
    #[cfg(feature = "sqlite")]
    fn principal(
        &self,
        kernel: &Kernel,
        caller: Option<Handle>,
    ) -> std::result::Result<crate::history::Principal, AnchorRefusal> {
        match caller {
            None => Ok(crate::history::Principal::host()),
            Some(h) => {
                let ring = kernel.ring(h).ok_or(AnchorRefusal::Denied)?;
                let name = id(h);
                let clearance = self.clearance.get(&name).copied().unwrap_or(0);
                let classes = self.classes.get(&name).copied().unwrap_or_default();
                crate::history::Principal::new(name, ring, clearance)
                    .map(|principal| principal.with_allowed_classes(classes))
                    .ok_or(AnchorRefusal::Denied)
            }
        }
    }
    /// Whether a caller may read every field of every node of a chain. There
    /// is no node to name here: the caller receives the items of the chain.
    #[cfg(feature = "sqlite")]
    fn reads_chain(
        &self,
        kernel: &Kernel,
        caller: Option<Handle>,
        nodes: &[i64],
    ) -> std::result::Result<(), AnchorRefusal> {
        let archive = self.archive()?;
        let who = self.principal(kernel, caller)?;
        for &node in nodes {
            if !archive.may_read(&who, node).map_err(|_| AnchorRefusal::Unavailable)? {
                return Err(AnchorRefusal::Denied);
            }
        }
        Ok(())
    }
    #[cfg(not(feature = "sqlite"))]
    fn reads_chain(
        &self,
        kernel: &Kernel,
        caller: Option<Handle>,
        nodes: &[i64],
    ) -> std::result::Result<(), AnchorRefusal> {
        let _ = (kernel, caller, nodes);
        Err(AnchorRefusal::NoArchive)
    }

    /// The prefix a round anchored at this anchor starts from, cut to the
    /// context budget of `config`. The prefix is the context before the node
    /// and is never written back: without a cut it is the archive's own
    /// chain, with a cut it is a new root that holds the kept items.
    #[cfg(feature = "sqlite")]
    fn bind(
        &self,
        kernel: &Kernel,
        caller: Option<Handle>,
        anchor: &Anchor,
        config: &TriggerConfig,
    ) -> std::result::Result<NodeBinding, AnchorRefusal> {
        use crate::budget::{ModelLimits, RequestShape, Segment, estimate};
        let node = node_id(anchor).ok_or(AnchorRefusal::NotFound)?;
        // One lock for the authorization and for the prefix it lets through.
        let archive = self.archive()?;
        let who = self.principal(kernel, caller)?;
        let prefix = self.access_in(&archive, kernel, caller, Some(node))?;
        // access_in checked every prefix node's read authority including its
        // content-category mask; the actual load is bound to the same principal
        // so no raw model-visible path can skip the category/clearance gate.
        let tip = archive.load_for(&who, node).map_err(|_| AnchorRefusal::Unavailable)?;
        let mut points: Vec<&Arc<CachePoint>> = Vec::new();
        let mut current = Some(&tip);
        while let Some(point) = current {
            points.push(point);
            current = point.parent();
        }
        points.reverse();
        let own = points.len() == 1;
        if !own && points.len() != prefix.len() + 1 {
            return Err(AnchorRefusal::Unavailable);
        }
        // The uncut prefix: the archive's own chain.
        let uncut = || {
            let point = if own {
                tip.clone()
            } else {
                tip.parent().cloned().ok_or(AnchorRefusal::Unavailable)?
            };
            Ok(NodeBinding {
                anchor: anchor.to_string(),
                node,
                prefix: if own { vec![node] } else { prefix.clone() },
                trimmed: None,
                point,
            })
        };
        // No gate: the prefix is bound as the archive records it without cloning deltas.
        let gate = &config.context.rewind_gate;
        let (kind, budget) = match (gate.tokens, gate.bytes, gate.turns) {
            (Some(budget), _, _) => ("tokens", budget),
            (_, Some(budget), _) => ("bytes", budget),
            (_, _, Some(budget)) => ("turns", budget),
            _ => return uncut(),
        };
        let segment_count = if own { 1 } else { prefix.len() };
        if kind == "turns" && (segment_count as u64) <= budget {
            return uncut();
        }
        let owned_delta = |point: &CachePoint| -> Vec<Value> {
            point.delta.iter().map(|value| value.as_ref().clone()).collect()
        };
        let segments: Vec<(i64, Vec<Value>)> = if own {
            vec![(node, owned_delta(points[0]))]
        } else {
            prefix
                .iter()
                .copied()
                .zip(&points)
                .map(|(id, point)| (id, owned_delta(point)))
                .collect()
        };
        let amounts: Vec<u64> = match kind {
            "turns" => vec![1; segments.len()],
            "bytes" => segments
                .iter()
                .map(|(_, items)| {
                    items
                        .iter()
                        .map(|item| {
                            struct ByteCounter(u64);
                            impl std::io::Write for ByteCounter {
                                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                                    self.0 += buf.len() as u64;
                                    Ok(buf.len())
                                }
                                fn flush(&mut self) -> std::io::Result<()> {
                                    Ok(())
                                }
                            }
                            let mut counter = ByteCounter(0);
                            let _ = serde_json::to_writer(&mut counter, item);
                            counter.0
                        })
                        .fold(0, u64::saturating_add)
                })
                .collect(),
            _ => {
                let shape = RequestShape {
                    path: segments
                        .iter()
                        .map(|(id, items)| {
                            Segment::new(
                                u64::try_from(*id).unwrap_or_default(),
                                items.iter().map(shape_item).collect(),
                            )
                        })
                        .collect(),
                    anchor: None,
                    suffix: Vec::new(),
                    tools: Vec::new(),
                    max_output: None,
                };
                let model = config
                    .inference
                    .model
                    .as_deref()
                    .and_then(ModelLimits::preset)
                    .unwrap_or_default();
                estimate(&shape, &model)
                    .segments
                    .iter()
                    .map(|segment| segment.tokens)
                    .collect()
            }
        };
        let before = amounts.iter().copied().fold(0, u64::saturating_add);
        if before <= budget {
            return uncut();
        }
        // Oldest first, whole segments, until the prefix fits. A segment
        // whose tool call has its partner in a segment that stays is not cut
        // either: a call is never separated from its result.
        let (allowed, families) = cuttable(&segments);
        let mut cut = vec![false; segments.len()];
        let mut after = before;
        let mut stayed = Vec::new();
        for (index, ((id, _), amount)) in segments.iter().zip(&amounts).enumerate() {
            if after <= budget {
                break;
            }
            let whole = families.iter().all(|(_, members)| {
                !members.contains(&index)
                    || members.iter().all(|&member| member == index || cut[member])
            });
            if allowed[index] && whole {
                cut[index] = true;
                after = after.saturating_sub(*amount);
            } else if !stayed.contains(id) {
                stayed.push(*id);
            }
        }
        if after > budget {
            return Err(AnchorRefusal::Budget);
        }
        let items: Vec<Value> = segments
            .iter()
            .zip(&cut)
            .filter(|(_, cut)| !**cut)
            .flat_map(|((_, items), _)| items.iter().cloned())
            .collect();
        let (source_classes, source_clearance) = archive
            .content_provenance(node)
            .map_err(|_| AnchorRefusal::Unavailable)?;
        let point = CachePoint::committed(items, tip.core.as_ref().clone(), tip.protocol)
            .ok_or(AnchorRefusal::Unavailable)?;
        // The budget-trimmed root has `parent = None`, so it cannot inherit its
        // labels from a structural parent at save time. Preserve the union and
        // maximum clearance of the labeled source lineage (including the
        // edited_from chain) on the synthetic point for its first save_batch.
        *point
            .provenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(crate::prompt::PointProvenance {
            content_classes: source_classes.bits(),
            clearance: source_clearance,
        });
        let mut reason = format!("{kind} gate {budget}: {before} before the cut");
        if !stayed.is_empty() {
            reason.push_str(&format!(
                "; {stayed:?} stays: protected items or a tool call whose partner stays"
            ));
        }
        Ok(NodeBinding {
            anchor: anchor.to_string(),
            node,
            prefix: segments
                .iter()
                .zip(&cut)
                .filter(|(_, cut)| !**cut)
                .map(|((id, _), _)| *id)
                .collect(),
            trimmed: Some(AnchorTrim {
                gate: kind,
                budget,
                before,
                after,
                cut: segments
                    .iter()
                    .zip(&cut)
                    .filter(|(_, cut)| **cut)
                    .map(|((id, _), _)| *id)
                    .collect(),
                reason,
            }),
            point,
        })
    }

    #[cfg(not(feature = "sqlite"))]
    fn bind(
        &self,
        kernel: &Kernel,
        caller: Option<Handle>,
        anchor: &Anchor,
        config: &TriggerConfig,
    ) -> std::result::Result<NodeBinding, AnchorRefusal> {
        let _ = (kernel, caller, anchor, config);
        Err(AnchorRefusal::NoArchive)
    }
}

pub struct Harness {
    kernel: Kernel,
    /// Host registrations still waiting for their program. No instance yet.
    pending_slots: BTreeSet<usize>,
    perms: PermStore,
    /// Versioned configuration of every instance this harness manages, by id.
    configs: BTreeMap<String, ConfigStore>,
    /// Runtime state the reducer reads and writes, rebuilt before each command.
    states: BTreeMap<String, StateParts>,
    /// Children waiting for the commit of the round that created them.
    staged: BTreeSet<String>,
    /// Authorization names of the old browser host, which the contract has no
    /// object for: `(holder, target, name, issuer)`.
    extra: Vec<(Handle, Handle, String, Option<Handle>)>,
    /// Permission changes and renewals, in order.
    events: Vec<HarnessEvent>,
    /// The archive node anchors are resolved against.
    history: History,
    /// What anchor resolutions did, in order.
    anchors: Vec<AnchorEvent>,
    /// A failure a test forces into one step of a creation command.
    fault: Option<HarnessFault>,
    clock: u64,
    pub(crate) browser_children: bool,
}
impl Harness {
    pub fn new(kernel: Kernel) -> Self {
        Self {
            kernel,
            pending_slots: BTreeSet::new(),
            perms: PermStore::new(),
            configs: BTreeMap::new(),
            states: BTreeMap::new(),
            staged: BTreeSet::new(),
            extra: Vec::new(),
            events: Vec::new(),
            history: History::default(),
            anchors: Vec::new(),
            fault: None,
            clock: 0,
            browser_children: false,
        }
    }
    pub fn kernel(&self) -> &Kernel {
        &self.kernel
    }
    pub fn kernel_mut(&mut self) -> &mut Kernel {
        &mut self.kernel
    }
    /// Keep a vacant slot out of dynamic child allocation until the host
    /// installs or abandons its planned Trigger. This never creates a Handle,
    /// consumes a generation, or changes an existing Trigger.
    pub fn set_registration_pending(&mut self, slot: usize, pending: bool) -> bool {
        if pending {
            self.kernel.slots.get(slot).is_some_and(|s| s.state == State::Vacant)
                && self.pending_slots.insert(slot)
        } else {
            self.pending_slots.remove(&slot)
        }
    }
    /// The archive history anchors are resolved against, if one is attached.
    #[cfg(feature = "sqlite")]
    pub fn archive(&self) -> Option<std::sync::MutexGuard<'_, crate::history::Archive>> {
        self.history.archive.as_ref().map(|archive| {
            archive
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }
    /// The archive, to save what the host commits into it.
    #[cfg(feature = "sqlite")]
    pub fn archive_mut(&mut self) -> Option<&mut crate::history::Archive> {
        self.history
            .archive
            .as_mut()
            .map(|archive| archive.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner))
    }
    /// The archive to resolve history anchors against. Returns the one it
    /// replaces. Without an archive every node anchor is refused.
    #[cfg(feature = "sqlite")]
    pub fn set_archive(
        &mut self,
        archive: Option<crate::history::Archive>,
    ) -> Option<crate::history::Archive> {
        std::mem::replace(&mut self.history.archive, archive.map(std::sync::Mutex::new)).map(
            |archive| {
                archive
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            },
        )
    }
    /// The highest node clearance a Trigger reaches in the archive. A Trigger
    /// reaches clearance 0 until the host says otherwise.
    pub fn set_clearance(&mut self, who: Handle, clearance: u8) {
        self.history.clearance.insert(id(who), clearance);
    }
    /// Whether `who` holds a live use-level whole-target contract read grant on
    /// `target`. Used by the read-only provenance surface: a Trigger may audit
    /// its own rounds unconditionally, another Trigger only with this grant.
    pub fn contract_reads(&self, who: Handle, target: Handle) -> bool {
        self.perms
            .list(&Principal::Trigger(id(who)), &id(target))
            .iter()
            .any(|grant| {
                grant.level == Level::Use
                    && grant.right.verb == Verb::Read
                    && grant.right.path.is_none()
            })
    }
    /// Whether `who` has an explicit manage/manage-manage grant for whole-target
    /// read on `target`. This is the provenance all-holders visibility gate;
    /// Ring alone never grants it.
    pub fn contract_manages_read(&self, who: Handle, target: Handle) -> bool {
        self.perms
            .list(&Principal::Trigger(id(who)), &id(target))
            .iter()
            .any(|grant| {
                matches!(grant.level, Level::Manage | Level::ManageManage)
                    && grant.right.verb == Verb::Read
                    && grant.right.path.is_none()
            })
    }
    /// The semantic content categories a Trigger may read in the archive;
    /// none until the host sets them. Kept in sync by `Host::set_content_classes`.
    pub fn set_content_classes(&mut self, who: Handle, classes: crate::content_class::ContentClass) {
        self.history.classes.insert(id(who), classes);
    }
    /// Every anchor resolution since the last call: what was bound to which
    /// node, what the budget cut, and what was refused and why.
    pub fn drain_anchor_events(&mut self) -> Vec<AnchorEvent> {
        std::mem::take(&mut self.anchors)
    }
    /// The prefix the trusted host starts a round from at a history anchor,
    /// cut to the context budget of `config`. The host is the authorization
    /// root: no grant and no Ring is checked. A refusal is recorded like any
    /// other.
    pub fn host_prefix(
        &mut self,
        anchor: &Anchor,
        config: &TriggerConfig,
    ) -> Result<Arc<CachePoint>> {
        if malformed_node_anchor(&anchor.to_string()) {
            return Err(Invalid);
        }
        let outcome = self.history.bind(&self.kernel, None, anchor, config);
        let binding = self.node_outcome(None, anchor, outcome)?;
        self.node_bound(None, &binding);
        Ok(binding.point)
    }
    /// Resolve a history anchor for a caller. A refusal is recorded; the
    /// caller is told `Capacity` when the prefix cannot be brought inside the
    /// context budget and `Denied` for every other reason, so that a node it
    /// may not read looks the same as a node that does not exist.
    fn node_outcome<T>(
        &mut self,
        caller: Option<Handle>,
        anchor: &Anchor,
        outcome: std::result::Result<T, AnchorRefusal>,
    ) -> Result<T> {
        match outcome {
            Ok(value) => Ok(value),
            Err(reason) => {
                self.anchors.push(AnchorEvent::Refused {
                    trigger: caller.map(id),
                    anchor: anchor.to_string(),
                    reason,
                });
                Err(if reason == AnchorRefusal::Budget {
                    Capacity
                } else {
                    Denied
                })
            }
        }
    }
    /// Whether a caller may start a round from this anchor.
    fn node_access(&mut self, caller: Option<Handle>, anchor: &Anchor) -> Result<Vec<i64>> {
        let outcome = self.history.access(&self.kernel, caller, node_id(anchor));
        self.node_outcome(caller, anchor, outcome)
    }
    /// The prefix a caller binds to this anchor.
    fn node_point(
        &mut self,
        caller: Option<Handle>,
        anchor: &Anchor,
        config: &TriggerConfig,
    ) -> Result<NodeBinding> {
        let outcome = self.history.bind(&self.kernel, caller, anchor, config);
        self.node_outcome(caller, anchor, outcome)
    }
    /// Record a prefix that was bound.
    fn node_bound(&mut self, caller: Option<Handle>, binding: &NodeBinding) {
        self.anchors.push(AnchorEvent::Bound {
            trigger: caller.map(id),
            anchor: binding.anchor.clone(),
            node: binding.node,
            prefix: binding.prefix.clone(),
            trimmed: binding.trimmed.clone(),
        });
    }
    /// Where the prefix an instance is bound to comes from: the node its
    /// recipe records, the node its configuration names, and the archived
    /// nodes the prefix itself holds. Every one of them is a source of the
    /// prefix: the archive decides the last one, so a host that reloads a
    /// prefix from a node does not lose its lineage by doing so.
    fn inherited_lineage(&self, h: Handle) -> Lineage {
        let mut lineage = Lineage::default();
        let named = self
            .configs
            .get(&id(h))
            .and_then(|store| node_anchor(&store.config().context.anchor))
            .and_then(|anchor| node_id(&anchor).map(|node| (node, anchor)));
        let recipe = self.kernel.lookup(h).and_then(|s| s.recipe.as_ref());
        if let Some(named) = named {
            lineage.named.push(named);
        }
        if let Some(recipe) = recipe {
            if let Some(node) = recipe.anchor_node
                && !lineage.named.iter().any(|(named, _)| *named == node)
            {
                lineage.named.push((node, Anchor::Node(node.to_string())));
            }
            #[cfg(feature = "sqlite")]
            {
                lineage.chain = self.archived_chain(&recipe.point);
            }
            #[cfg(not(feature = "sqlite"))]
            let _ = recipe;
        }
        lineage
    }
    /// The archived nodes a prefix holds, oldest first: every point of its
    /// chain that this archive saved or loaded. Empty without an archive.
    #[cfg(feature = "sqlite")]
    fn archived_chain(&self, point: &CachePoint) -> Vec<i64> {
        let Some(archive) = self.history.archive.as_ref() else {
            return Vec::new();
        };
        let key = archive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .key();
        let mut nodes = Vec::new();
        let mut current = Some(point);
        while let Some(p) = current {
            let storage = p
                .storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((_, node)) = storage.iter().find(|(k, _)| *k == key) {
                nodes.push(*node);
            }
            current = p.parent().map(|parent| &**parent);
        }
        nodes.reverse();
        nodes
    }
    /// A prefix that descends from a node changes hands only to a creator
    /// that may read every source of it: each node the recipe or the
    /// configuration names, with the nodes before it, and every archived
    /// node the prefix itself holds. Returns the node to record for the next
    /// hand-over, when there is one to name.
    fn check_inherited(&mut self, who: Handle, source: Handle) -> Result<Option<i64>> {
        let lineage = self.inherited_lineage(source);
        for (_, anchor) in &lineage.named {
            self.node_access(Some(who), anchor)?;
        }
        if !lineage.chain.is_empty() {
            // No node is named for this source: the caller receives the items
            // of the chain, and has to be allowed to read every one of them.
            // The diagnostic names the newest node of the chain.
            let newest = lineage.chain.last().copied().unwrap_or_default();
            let outcome = self
                .history
                .reads_chain(&self.kernel, Some(who), &lineage.chain);
            self.node_outcome(Some(who), &Anchor::Node(newest.to_string()), outcome)?;
        }
        Ok(lineage.named.first().map(|(node, _)| *node))
    }
    /// Force one step of a creation command to fail, or clear the fault.
    #[doc(hidden)]
    pub fn inject_fault(&mut self, fault: Option<HarnessFault>) {
        self.fault = fault;
    }
    /// Every event of the management operations since the last call: the
    /// harness's own permission and renewal events first, then the
    /// configuration events of the kernel queue. Read-only commands leave
    /// nothing.
    pub fn drain_events(&mut self) -> Vec<HarnessEvent> {
        let mut out = std::mem::take(&mut self.events);
        out.extend(
            self.kernel
                .drain_events()
                .into_iter()
                .map(HarnessEvent::Config),
        );
        out
    }
    /// Only the harness's own management events since the last call
    /// (`GrantChanged` for grants a Trigger issued or had revoked, including
    /// the deletions' cascade, and `Renewed`). The kernel's configuration
    /// event queue is left untouched, so a host can mirror the live grant
    /// source into another ACL (the archive) without stealing the `Config`
    /// events it drains separately. Read-only commands leave nothing behind.
    pub fn take_harness_events(&mut self) -> Vec<HarnessEvent> {
        std::mem::take(&mut self.events)
    }

    /// Concrete whole-Read authority behind the mirror. The three levels
    /// are independent and reissuing a permission produces a new identity.
    #[cfg(feature = "sqlite")]
    pub(crate) fn archive_read_source(
        &self,
        holder: Handle,
        target: Handle,
        op: &str,
    ) -> Option<crate::contract::GrantId> {
        let ("read" | "get", level) = split_marks(op)? else {
            return None;
        };
        self.perms.holds(
            &Principal::trigger(id(holder)),
            &id(target),
            &Right::whole(Verb::Read),
            level,
        )
    }

    #[cfg(feature = "sqlite")]
    pub(crate) fn archive_read_live(&self, source: crate::contract::GrantId) -> bool {
        self.perms.is_live(source)
    }

    /// The current generation of an instance that is still in service.
    fn handle(&self, text: &str) -> Option<Handle> {
        let h = handle_of(text, self.kernel.id)?;
        (id(h) == text && self.kernel.lookup(h).is_some_and(|s| s.terminal.is_none())).then_some(h)
    }
    fn legacy(&self, h: Handle) -> bool {
        self.kernel.lookup(h).is_some_and(|s| s.schedule.is_some())
    }
    /// Whether the slot still holds this generation, stopped ones included.
    fn present(&self, h: Handle) -> bool {
        self.kernel.lookup(h).is_some_and(|s| s.terminal.is_none())
    }
    /// The generation behind an id such as `T2` or `T2.2` that is still in
    /// service; a stopped instance stays addressable.
    pub fn resolve(&self, s: &str) -> Result<Handle> {
        self.handle(s).ok_or(Denied)
    }
    /// Whether `who` holds exactly this authorization name on `target`.
    pub fn has(&self, who: Handle, target: Handle, op: &str) -> bool {
        let Some((name, level)) = split_marks(op) else {
            return false;
        };
        if matches!(name, "macro" | "policy") {
            return self
                .extra
                .iter()
                .any(|(w, t, o, _)| (*w, *t, o.as_str()) == (who, target, op));
        }
        let Some(rights) = rights_of(name) else {
            return false;
        };
        let holder = Principal::trigger(id(who));
        let target = id(target);
        rights
            .iter()
            .any(|right| self.perms.holds(&holder, &target, right, level).is_some())
    }
    /// A host root: the holder may exercise, and pass on, what it says.
    pub fn allow(&mut self, who: Handle, target: Handle, op: &str) -> Result<()> {
        let (name, level) = split_marks(op).ok_or(Invalid)?;
        if !self.present(who)
            || !self.present(target)
            // The kernel-bit ceiling belongs to the legacy authorization
            // names; a contract instance's bits follow its configuration.
            || (self.legacy(who) && !self.kernel.permits(who, ceiling(op)))
            || !self
                .kernel
                .ring(who)
                .ok_or(Denied)?
                .may_manage(self.kernel.ring(target).ok_or(Denied)?)
        {
            return Err(Denied);
        }
        if matches!(name, "macro" | "policy") {
            if !self.has(who, target, op) {
                self.extra.push((who, target, op.to_string(), None));
            }
            return Ok(());
        }
        let rights = rights_of(name).ok_or(Invalid)?;
        let holder = Principal::trigger(id(who));
        let target = id(target);

        for right in rights {
            // A host root is idempotent: an identical live grant is enough.
            if self.perms.holds(&holder, &target, &right, level).is_some() {
                continue;
            }
            self.perms
                .grant(
                    Principal::Host,
                    holder.clone(),
                    target.clone(),
                    right,
                    level,
                    self.clock,
                    &Directory { kernel: &self.kernel },
                )
                .map_err(|_| Denied)?;
        }
        Ok(())
    }
    /// Cap what a holder may ever hold on this target and right; `None` lifts
    /// the cap. Only grants a Trigger issues are capped.
    pub fn set_ceiling(
        &mut self,
        who: Handle,
        target: Handle,
        right: &str,
        level: Option<Level>,
    ) -> bool {
        let Ok(right) = Right::parse(right) else {
            return false;
        };
        self.perms
            .set_ceiling(Principal::trigger(id(who)), id(target), right, level);
        true
    }
    /// Host roots are never removable by a model.
    pub fn withdraw(&mut self, who: Handle, target: Handle, op: &str) {
        let Some((name, level)) = split_marks(op) else {
            return;
        };
        if matches!(name, "macro" | "policy") {
            self.extra
                .retain(|(w, t, o, _)| !(*w == who && *t == target && o == op));
        } else if let Some(rights) = rights_of(name) {
            let holder = Principal::trigger(id(who));
            let target = id(target);
            for right in rights {
                for view in self
                    .perms
                    .list(&holder, &target)
                    .into_iter()
                    .filter(|v| v.right == right && v.level == level)
                {
                    let _ = self.perms.revoke(&Principal::Host, view.id);
                }
            }
        }
        self.prune()
    }
    /// Drop everything that hangs off an instance that is no longer in service.
    pub(crate) fn prune(&mut self) {
        let known: Vec<String> = self
            .configs
            .keys()
            .cloned()
            .chain(self.extra.iter().flat_map(|(w, t, _, _)| [id(*w), id(*t)]))
            .collect();
        for text in known {
            if self.handle(&text).is_none() {
                self.perms.revoke_all_for(&text);
                self.configs.remove(&text);
            }
        }
        let keep: Vec<bool> = self
            .extra
            .iter()
            .map(|(w, t, _, _)| self.handle(&id(*w)).is_some() && self.handle(&id(*t)).is_some())
            .collect();
        let mut keep = keep.into_iter();
        self.extra.retain(|_| keep.next().unwrap_or(false));
        // A staged child whose parent may no longer create loses its reservation.
        let staged: Vec<usize> = self
            .kernel
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.awaiting.is_some_and(|(who, _)| !self.has(who, who, "new")))
            .map(|(i, _)| i)
            .collect();
        for index in staged {
            let slot = &mut self.kernel.slots[index];
            slot.awaiting = None;
            slot.awaiting_commit_only = false;
            slot.retire();
        }
    }
    fn advance(&mut self, now: u64) -> Result<()> {
        if now < self.clock {
            return Err(Invalid);
        }
        self.clock = now;
        self.kernel.expire(now);
        Ok(())
    }
    /// Next timer or expiry. The host also wakes on external events and
    /// returned capacity. A denied due Once must wait for capacity, not spin.
    pub fn deadline(&self) -> Option<u64> {
        self.kernel
            .slots
            .iter()
            .enumerate()
            .filter_map(|(index, s)| {
                if !matches!(
                    s.state,
                    State::Running | State::InGrace | State::PendingGrace
                ) {
                    return None;
                }
                if let Some(p) = &s.schedule {
                    return Some(
                        if s.paused || s.awaiting.is_some() || s.state == State::InGrace {
                            p.config.expires_us
                        } else if s.state == State::PendingGrace {
                            self.clock
                        } else if p.remaining > 0
                            && matches!(
                                p.config.source,
                                Source::Periodic { .. } | Source::Once { .. }
                            )
                        {
                            p.due.min(p.config.expires_us)
                        } else {
                            p.config.expires_us
                        },
                    );
                }
                let c = s.config.as_ref()?;
                let expiry = c.limits.expires_at_us.unwrap_or(u64::MAX);
                let h = Handle {
                    kernel: self.kernel.id,
                    slot: index,
                    generation: s.generation,
                };
                if s.awaiting.is_some() {
                    return Some(expiry);
                }
                // A stopped instance emits nothing any more; only its expiry
                // is left, and `ready` ends it there.
                if s.stopped {
                    return Some(expiry);
                }
                Some(match s.state {
                    State::PendingGrace if crate::triggers::grace_schedulable(s) => self.clock,
                    State::PendingGrace | State::InGrace => expiry,
                    _ => match self.kernel.next_due_us(h) {
                        Some(due) => due.min(expiry),
                        None => expiry,
                    },
                })
            })
            .min()
    }
    /// Single non-blocking scheduler pass. Host must finish/fail each returned turn.
    pub fn ready(&mut self, now: u64, admit: impl FnMut(Handle) -> bool) -> Result<Vec<Turn>> {
        self.ready_skipping(now, |_| false, admit)
    }
    /// `ready` without the instances `skip` names: they are not offered at
    /// all, so nothing is spent and no admission decision is made for them,
    /// until `skip` stops naming them.
    pub fn ready_skipping(
        &mut self,
        now: u64,
        mut skip: impl FnMut(Handle) -> bool,
        mut admit: impl FnMut(Handle) -> bool,
    ) -> Result<Vec<Turn>> {
        self.advance(now)?;
        let mut out = vec![];
        for slot in 0..self.kernel.slots.len() {
            let s = &self.kernel.slots[slot];
            if s.schedule.is_none() {
                continue;
            }
            let h = Handle {
                kernel: self.kernel.id,
                slot,
                generation: s.generation,
            };
            if skip(h) {
                continue;
            }
            let event = if s.state == State::PendingGrace && !s.paused {
                Event::Grace
            } else if self.kernel.next_due_us(h).is_some_and(|d| d <= now) {
                Event::Timer
            } else {
                continue;
            };
            if let Some(t) = self.kernel.trigger(h, event, now, || admit(h)) {
                out.push(t)
            }
        }
        out.extend(self.kernel.ready_skipping(now, skip, admit));
        Ok(out)
    }
    pub fn finish(&mut self, t: Turn) -> Outcome {
        let d = if t.renew_requested {
            Decision::Renew
        } else {
            Decision::Silent
        };
        self.kernel.finish(t, d)
    }

    /// Give every live instance a versioned configuration and the rights an
    /// instance has on itself.
    fn adopt_all(&mut self) {
        // A staged child that never started leaves nothing behind.
        if !self.staged.is_empty() {
            let staged: Vec<String> = self.staged.iter().cloned().collect();
            for text in staged {
                let Some(h) = handle_of(&text, self.kernel.id) else {
                    self.staged.remove(&text);
                    continue;
                };
                let s = &self.kernel.slots[h.slot];
                if s.generation != h.generation || s.state == State::Vacant || s.terminal.is_some() {
                    self.staged.remove(&text);
                    self.configs.remove(&text);
                    self.perms.revoke_all_for(&text);
                } else if s.awaiting.is_none() {
                    self.staged.remove(&text);
                }
            }
        }
        let mut key_buf = String::with_capacity(16);
        for index in 0..self.kernel.slots.len() {
            let s = &self.kernel.slots[index];
            if s.state == State::Vacant || s.terminal.is_some() {
                continue;
            }
            key_buf.clear();
            write_id(
                &mut key_buf,
                Handle {
                    kernel: self.kernel.id,
                    slot: index,
                    generation: s.generation,
                },
            );
            // Reads and partial edits use the definition named by latest_version,
            // even when the host parked it outside the Harness. Running turns
            // and state.version keep the effective revision until drain.
            let latest = s.latest_config();
            if let Some(store) = self.configs.get(&key_buf)
                && latest.is_none_or(|config| store.config() == config)
            {
                continue;
            }
            let text = key_buf.clone();
            let config = match (latest, &s.schedule) {
                (Some(c), _) => Some((**c).clone()),
                (None, Some(plan)) => {
                    let (mut c, _) = self.kernel.config_of(&plan.config);
                    c.inference.effort = effort_of(s.inference.effort);
                    c.inference.protocol = match s.inference.protocol {
                        Protocol::Functions => config::Protocol::Functions,
                        Protocol::Compact => config::Protocol::Compact,
                        Protocol::Symbols => config::Protocol::Symbols,
                    };
                    c.inference.target_ttfa_ms = s.inference.target_ms.map(|n| n.get());
                    c.input.blocks = legacy_blocks(s.recipe.as_deref(), &mut c.capture.feeds);
                    Some(c)
                }
                (None, None) => None,
            };
            let Some(config) = config else { continue };
            let Ok((store, _, _)) = ConfigStore::create(config, self.clock, Actor::Host) else {
                continue;
            };
            // The store follows host edits. Grants belong to the generation,
            // so only its first adoption may seed the default self rights.
            if self.configs.insert(text.clone(), store).is_some() {
                continue;
            }
            let holder = Principal::trigger(text.clone());
            let seeds: Vec<Seed> = BASE_SELF_RIGHTS
                .iter()
                .filter(|verb| {
                    self.perms
                        .never_granted_use(&holder, &text, &Right::whole(**verb))
                })
                .map(|verb| Seed::Root {
                    holder: holder.clone(),
                    target: text.clone(),
                    right: Right::whole(*verb),
                    level: Level::Use,
                })
                .collect();
            // The rights an adopted instance has on itself are grants like any
            // other, and they are reported like any other.
            for grant in self.perms.grant_batch(seeds, self.clock).unwrap_or_default() {
                let Some(view) = self.perms.view(grant) else {
                    continue;
                };
                self.events.push(HarnessEvent::GrantChanged {
                    holder: view.holder.to_string(),
                    target: view.target.clone(),
                    right: view.right.to_string(),
                    level: view.level,
                    granted: true,
                    by: view.issuer.to_string(),
                    at_us: self.clock,
                });
            }
        }
    }
    fn sync_states(&mut self) {
        self.states.clear();
        for index in 0..self.kernel.slots.len() {
            let s = &self.kernel.slots[index];
            if s.state == State::Vacant {
                continue;
            }
            let h = Handle {
                kernel: self.kernel.id,
                slot: index,
                generation: s.generation,
            };
            if let Some(state) = self.kernel.state(h) {
                self.states.insert(id(h), state.parts().clone());
            }
        }
    }
    /// What a Trigger of this turn may say. A legacy Supervisor without
    /// `enable_management` keeps its old gate: `+` and nothing else.
    fn exposure(&self, t: &Turn) -> Exposure {
        let ring = ring_of(t.ring());
        if t.recipe.as_ref().is_some_and(|r| r.advanced_tg) {
            Exposure::complete(ring)
        } else if ring == config::Ring::Supervisor && self.legacy(t.source) {
            Exposure::for_ring(config::Ring::Reactor)
        } else {
            Exposure::for_ring(ring)
        }
    }
    /// The legacy spellings of grant, revoke and of the three patch keys.
    fn legacy_line(&self, line: &str, me: &str) -> Result<String> {
        let (verb, args) = split(line);
        match verb {
            "grant" | "revoke" => {
                let words: Vec<&str> = args.split_whitespace().collect();
                if words.len() < 3 || words.len() > 4 {
                    return Ok(line.to_string());
                }
                let (name, mut level) = split_marks(words[2]).ok_or(Invalid)?;
                if let Some(mark) = words.get(3) {
                    if words[2].starts_with('@') || !matches!(*mark, "@" | "@@") {
                        return Err(Invalid);
                    }
                    level = if *mark == "@" { Level::Manage } else { Level::ManageManage };
                }
                let name = match name {
                    "get" => "read",
                    other => other,
                };
                Ok(format!(
                    "{verb} {} {} {name} {}",
                    words[0],
                    words[1],
                    level.mark()
                ))
            }
            "new" | "copy" | "set" | "extend" | "reincarnate" => {
                let (name, rest) = split(args);
                if !rest.contains('{') {
                    return Ok(line.to_string());
                }
                let value: Value = serde_json::from_str(rest).map_err(|_| Invalid)?;
                let Some(obj) = value.as_object() else {
                    return Err(Invalid);
                };
                let create = matches!(verb, "new" | "copy");
                let subject = match verb {
                    "new" => match Anchor::parse(name) {
                        Some(Anchor::Trigger(id)) => self.handle(&id),
                        Some(Anchor::Base | Anchor::SelfAnchor) => self.handle(me),
                        _ => None,
                    },
                    _ => self.handle(name),
                };
                let base = subject.and_then(|h| self.configs.get(&id(h))).map(|s| s.config().clone());
                let legacy = subject.is_some_and(|h| self.legacy(h));
                let mut out = obj.clone();
                if let Some(ms) = out.remove("ms") {
                    let ms = ms.as_u64().filter(|ms| *ms > 0).ok_or(Invalid)?;
                    if !create && !base.as_ref().is_some_and(|c| c.source.kind == SourceKind::Periodic)
                    {
                        return Err(Invalid);
                    }
                    let mut source = Map::new();
                    if create {
                        source.insert("kind".into(), json!("periodic"));
                        source.insert("first_ms".into(), Value::Null);
                    }
                    source.insert("period_ms".into(), json!(ms));
                    out.insert("source".into(), Value::Object(source));
                }
                if let Some(text) = out.remove("text") {
                    let text = text.as_str().ok_or(Invalid)?;
                    let mut block = Map::new();
                    if create {
                        block.insert("kind".into(), json!("text"));
                    } else if !base.as_ref().is_some_and(|c| {
                        c.input.blocks.first().is_some_and(|b| b.kind == BlockKind::Text)
                    }) {
                        return Err(Invalid);
                    }
                    block.insert("text".into(), json!(text));
                    out.insert("input".into(), json!({"blocks": [Value::Object(block)]}));
                }
                if let Some(effort) = out.remove("effort") {
                    if base.as_ref().is_some_and(|c| c.target.kind != TargetKind::Llm) {
                        return Err(Invalid);
                    }
                    out.insert("inference".into(), json!({"effort": effort}));
                }
                if create && legacy {
                    // A child of a legacy instance is a periodic model instance
                    // whose first slot is one period after its creation.
                    let anchor = base.as_ref().ok_or(Invalid)?;
                    if anchor.target.kind != TargetKind::Llm {
                        return Err(Invalid);
                    }
                    if !out.contains_key("source") {
                        let period = if verb == "copy" {
                            anchor.source.period_ms.ok_or(Invalid)?
                        } else {
                            return Err(Invalid);
                        };
                        out.insert("source".into(), periodic_source(period));
                    }
                    // A periodic model instance draws from the reserved pool.
                    if !out.contains_key("limits") {
                        out.insert(
                            "limits".into(),
                            json!({"budget": {"rpm_class": "reserved"}}),
                        );
                    }
                    if !out.contains_key("input") {
                        let text = if verb == "copy" {
                            match anchor.input.blocks.first() {
                                None => String::new(),
                                Some(b) if b.kind == BlockKind::Text => b.text.clone(),
                                Some(_) => return Err(Invalid),
                            }
                        } else {
                            String::new()
                        };
                        out.insert(
                            "input".into(),
                            json!({"blocks": [{"kind": "text", "text": text}]}),
                        );
                    }
                    if !out.contains_key("inference")
                        && (verb == "copy" || self.browser_children)
                    {
                        out.insert(
                            "inference".into(),
                            json!({"effort": effort_of(effort_back(anchor.inference.effort))}),
                        );
                    }
                }
                Ok(format!("{verb} {name} {}", Value::Object(out)))
            }
            _ => Ok(line.to_string()),
        }
    }
    // Check before preparing edits, allocating a generation, resolving
    // anchors, or forwarding legacy grants outside the contract reducer.
    fn check_scope(&self, who: Handle, target: Handle) -> Result<()> {
        let ring = ring_of(self.kernel.ring(who).ok_or(Denied)?);
        if let Some(config) = self.kernel.config(target)
            && !manage::scope_allows(config, &id(who), ring)
        {
            return Err(Denied);
        }
        Ok(())
    }

    /// `grant` and `revoke` of the two browser-only names, with the old rules.
    fn legacy_extra(&mut self, verb: &str, t: &Turn, words: &[&str]) -> Result<Value> {
        let who = t.source;
        let holder = self.resolve(words[0])?;
        let target = self.resolve(words[1])?;
        self.check_scope(who, target)?;
        let op = words[2];
        if !valid(op) || who == holder || !self.has(who, target, &format!("@{op}")) || !self.kernel.may_manage(t, holder) {
            return Err(Denied);
        }
        if verb == "grant" {
            if self.has(holder, target, op) {
                return Err(Denied);
            }
            self.extra.push((holder, target, op.to_string(), Some(who)));
        } else {
            let issued = self
                .extra
                .iter()
                .any(|(w, tg, o, by)| (*w, *tg, o.as_str(), *by) == (holder, target, op, Some(who)));
            if !issued {
                return Err(Denied);
            }
            self.extra
                .retain(|(w, tg, o, _)| !(*w == holder && *tg == target && o == op));
            self.prune();
        }
        Ok(json!(true))
    }

    /// Route a complete provider function_call named tg, after host deduplication.
    pub fn tg_call(&mut self, t: &mut Turn, arguments: &str, now: u64) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            cmd: String,
        }
        if !t.recipe.as_ref().is_some_and(|r| r.offers_tg()) {
            return Err(Denied);
        }
        if arguments.len() > 65536 {
            return Err(self.over_long(t));
        }
        let args: Args = serde_json::from_str(arguments).map_err(|_| Invalid)?;
        self.tg(t, &args.cmd, now)
    }
    /// The error for an input longer than the grammar takes: a Trigger that
    /// may only renew gets the ring error, every other one a length error.
    fn over_long(&self, t: &Turn) -> Error {
        if self.exposure(t).ring() == config::Ring::Reactor {
            Denied
        } else {
            TooLong
        }
    }
    /// One complete native command. Never parse reasoning or injected text.
    pub fn tg(&mut self, t: &mut Turn, line: &str, now: u64) -> Result<Value> {
        self.advance(now)?;
        let who = t.source;
        // A stopped instance still finishes the round it is in.
        if !self.kernel.can_execute(t)
            || !(self.kernel.permits(who, Rights::FIRE) || self.kernel.is_stopped(who))
        {
            return Err(Denied);
        }
        let me = id(who);
        self.adopt_all();
        let line = line.trim();
        let exposure = self.exposure(t);
        // Exposure comes first, on the line as it arrived, however long it is:
        // whatever the spelling, a command this Trigger may not use is a ring
        // error.
        if let Err(error) = tg::parse(line, exposure)
            && error.code() == ErrorCode::Ring
        {
            return Err(Denied);
        }
        if line.len() > tg::MAX_LINE_LEN {
            return Err(TooLong);
        }
        let (verb, args) = split(line);
        if matches!(verb, "grant" | "revoke") {
            let words: Vec<&str> = args.split_whitespace().collect();
            if let Some(name) = words.get(2).and_then(|op| split_marks(op)).map(|(name, _)| name)
                && matches!(name, "macro" | "policy")
            {
                if words.len() != 3 {
                    return Err(Invalid);
                }
                return self.legacy_extra(verb, t, &words);
            }
        }
        let line = self.legacy_line(line, &me)?;
        let mut command = match tg::parse(&line, exposure) {
            Ok(command) => command,
            // `new node:<id> {json}` is the one anchor the grammar itself does
            // not take; a harness that resolves history nodes does.
            Err(error) if error.code() == ErrorCode::Syntax => {
                tg::parse_node_new(&line, exposure).map_err(map_error)?
            }
            Err(error) => return Err(map_error(error)),
        };
        if let Some(name) = manage::managed_target(&command)
            && let Some(target) = self.handle(name)
            && !(target == who && matches!(command, TgCommand::Stop { .. }))
        {
            self.check_scope(who, target)?;
        }
        // A renewal needs the kernel bit as well as the grant.
        if matches!(command, TgCommand::Renew { .. }) && !self.kernel.permits(who, Rights::RENEW) {
            return Err(Denied);
        }
        // An instance that is ending takes no further management.
        if let Some(target) = match &command {
            TgCommand::Set { target, .. }
            | TgCommand::Extend { target, .. } => Some(target.as_str()),
            TgCommand::Pause { target } | TgCommand::Resume { target }
                if !target.starts_with("group:") => Some(target.as_str()),
            _ => None,
        } && self.handle(target).is_none()
        {
            return Err(Denied);
        }
        // The model counts versions the way the kernel does; the reducer's
        // store counts its own. `"v"` is translated at this boundary.
        if let TgCommand::Set { target, patch }
        | TgCommand::Extend { target, patch }
        | TgCommand::Reincarnate { target, patch } = &mut command
            && patch.get("v").is_some()
            && let Some(h) = self.handle(target).filter(|h| !self.legacy(*h))
        {
            let latest = self.kernel.latest_version(h).ok_or(Denied)?;
            let store = self.configs.get(target.as_str()).ok_or(Denied)?;
            if patch["v"].as_u64() != Some(latest.get()) {
                return Err(Invalid);
            }
            patch["v"] = json!(store.version().get());
        }
        // Everything a creation needs is settled before the reducer runs.
        let mut prepared = self.prepare(t, &command, &me, now)?;
        self.sync_states();

        let before = self.configs.clone();
        let perms_before = self.perms.snapshot();
        let editing = match &command {
            TgCommand::Set { target, .. }
            | TgCommand::Extend { target, .. }
            | TgCommand::Reincarnate { target, .. } => self.handle(target),
            _ => None,
        };
        let creating = matches!(
            command,
            TgCommand::New { .. } | TgCommand::Copy { .. } | TgCommand::Reincarnate { .. }
        );
        let outcome = {
            let Self {
                kernel,
                perms,
                configs,
                states,
                history,
                ..
            } = self;
            let mut bridge = Bridge {
                kernel,
                child_id: prepared.child_id.take(),
                now,
                editing,
                operator: me.clone(),
                creating,
                history,
            };
            let mut world = World {
                perms,
                configs,
                states,
                host: &mut bridge,
                now_us: now,
            };
            manage::apply(&mut world, &me, exposure, &command)
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                self.configs = before;
                self.perms.restore(perms_before);
                return Err(map_error(error));
            }
        };
        match self.execute(t, &command, outcome, &before, prepared, now) {
            Ok(value) => Ok(value),
            Err(error) => {
                self.configs = before;
                self.perms.restore(perms_before);
                Err(error)
            }
        }
    }

    /// Everything a creation needs, settled before the reducer runs. The
    /// authority of the caller comes first, exactly as the reducer demands it:
    /// without it the answer is the same `Denied` whatever the target is,
    /// whether it exists or not, and whatever the anchor says. Only then are
    /// the anchor and its prefix, a prefix the new configuration fits, and a
    /// free slot or generation looked at. A refusal here changes nothing at
    /// all.
    fn prepare(&mut self, t: &Turn, command: &TgCommand, me: &str, now: u64) -> Result<Prepared> {
        let mut prepared = Prepared::default();
        let who = t.source;
        match command {
            TgCommand::New { anchor, patch } => {
                let subject_text = match anchor {
                    Anchor::Trigger(id) => id.as_str(),
                    _ => me,
                };
                // Host policy follows the source of a derived instance: the
                // Trigger an id-anchored new asks to inherit from, otherwise
                // the caller (`self` / base / node).
                let policy_source = self.handle(subject_text);
                if let Some(source) = policy_source {
                    prepared.policy = inherited_policy(&self.kernel, source);
                }
                self.authorized(me, subject_text, Right::whole(Verb::New))?;
                if matches!(anchor, Anchor::SelfAnchor) {
                    self.authorized(me, me, Right::whole(Verb::Commit))?;
                }
                // The node a prefix taken over from another instance descends from.
                let mut inherited = None;
                let (subject, anchor_text) = match anchor {
                    Anchor::Base => (self.handle(me), "base".to_string()),
                    Anchor::SelfAnchor => (self.handle(me), "self".to_string()),
                    Anchor::Trigger(id) => {
                        let h = self.handle(id).ok_or(Denied)?;
                        self.check_direction(who, h)?;
                        // A prefix that descends from a node changes hands
                        // only to a creator that may read that node.
                        inherited = self.check_inherited(who, h)?;
                        (Some(h), id.clone())
                    }
                    // A history node: the prefix is the context before it.
                    Anchor::Checkpoint(_) | Anchor::Node(_) => {
                        (self.handle(me), anchor.to_string())
                    }
                };
                // The node the prefix of the issuing round descends from.
                let from_round = match anchor {
                    Anchor::Base | Anchor::SelfAnchor => {
                        t.recipe.as_ref().and_then(|recipe| recipe.anchor_node)
                    }
                    _ => None,
                };
                // The anchor of the command is spelled in the line, whatever
                // the patch writes into the configuration.
                if malformed_node_anchor(&anchor_text) {
                    return Err(Invalid);
                }
                let base = subject
                    .and_then(|h| self.configs.get(&id(h)))
                    .ok_or(Denied)?;
                let mut template = TriggerConfig {
                    limits: base.config().limits.clone(),
                    ..TriggerConfig::default()
                };
                template.context.anchor = anchor_text.clone();
                let (candidate, _) =
                    apply_patch(&template, patch, PatchMode::Create).map_err(|_| Invalid)?;
                if !self.kernel.can_admit(&candidate, now, None, true) {
                    return Err(Capacity);
                }
                if malformed_node_anchor(&candidate.context.anchor) {
                    return Err(Invalid);
                }
                if candidate.target.kind == TargetKind::Llm {
                    let (point, binding) = self.prefix_for(t, &anchor_text, &candidate)?;
                    self.check_binding(&candidate, &point)?;
                    prepared.point = Some(point);
                    prepared.node = binding
                        .as_ref()
                        .map(|binding| binding.node)
                        .or(inherited)
                        .or(from_round);
                    prepared.anchor = binding;
                } else if let Some(node) = node_anchor(&candidate.context.anchor) {
                    // A target without a prefix still has to resolve its anchor.
                    self.node_access(Some(who), &node)?;
                }
                if let Some(node) = node_anchor(&candidate.context.anchor)
                    && !matches!(anchor, Anchor::Checkpoint(_) | Anchor::Node(_))
                {
                    // The patch names a node the command does not: the command
                    // still decides the prefix, and the node has to resolve.
                    self.node_access(Some(who), &node)?;
                }
                validate_inherited_policy(prepared.policy, &candidate, prepared.point.is_some())
                    .map_err(|_| Invalid)?;
                prepared.child_id = Some(self.free_id().ok_or(Capacity)?);
            }
            TgCommand::Sleep { delay_ms, patch } => {
                // Sleep is authorized as `new self` (NEW + COMMIT) plus the
                // self stop fire (STOP). Policy follows the issuing source.
                let source_cfg = self
                    .configs
                    .get(me)
                    .ok_or(Denied)?
                    .config()
                    .clone();
                if let Some(source) = self.handle(me) {
                    prepared.policy = inherited_policy(&self.kernel, source);
                }
                if !source_cfg.lifecycle.enabled || self.kernel.is_stopped(who) {
                    return Err(Invalid);
                }
                self.authorized(me, me, Right::whole(Verb::New))?;
                self.authorized(me, me, Right::whole(Verb::Commit))?;
                self.authorized(me, me, Right::whole(Verb::Stop))?;
                let (_, _, candidate) = manage::sleep_candidate(
                    &source_cfg, me, now, *delay_ms, patch.as_ref(),
                )
                .map_err(map_error)?;
                if malformed_node_anchor(&candidate.context.anchor) {
                    return Err(Invalid);
                }
                let (point, binding) = self.prefix_for(t, "self", &candidate)?;
                self.check_binding(&candidate, &point)?;
                prepared.point = Some(point);
                prepared.node = binding
                    .as_ref()
                    .map(|binding| binding.node)
                    .or_else(|| t.recipe.as_ref().and_then(|recipe| recipe.anchor_node));
                prepared.anchor = binding;
                validate_inherited_policy(prepared.policy, &candidate, true)
                    .map_err(|_| Invalid)?;
                prepared.child_id = Some(self.free_id().ok_or(Capacity)?);
            }
            TgCommand::Copy { target, patch } => {
                for verb in [Verb::Read, Verb::New, Verb::Copy] {
                    self.authorized(me, target, Right::whole(verb))?;
                }
                let h = self.handle(target).ok_or(Denied)?;
                self.check_direction(who, h)?;
                prepared.policy = inherited_policy(&self.kernel, h);
                let base = self.configs.get(target).ok_or(Denied)?.config().clone();
                let candidate = match patch {
                    Some(patch) => apply_patch(&base, patch, PatchMode::Create)
                        .map_err(|_| Invalid)?
                        .0,
                    None => (*base).clone(),
                };
                if malformed_node_anchor(&candidate.context.anchor) {
                    return Err(Invalid);
                }
                if candidate.target.kind == TargetKind::Llm {
                    // The command names the prefix: the one the source is
                    // bound to, whatever the configuration or the patch says
                    // about its anchor, unless that anchor names a history
                    // node, which the caller has to be allowed to read. A
                    // prefix of the source that descends from a node changes
                    // hands on the same terms.
                    let (point, binding, node) = match node_anchor(&candidate.context.anchor) {
                        Some(anchor) => {
                            let binding = self.node_point(Some(who), &anchor, &candidate)?;
                            let node = binding.node;
                            (binding.point.clone(), Some(binding), Some(node))
                        }
                        None => {
                            let node = self.check_inherited(who, h)?;
                            (self.inherited_point(h)?, None, node)
                        }
                    };
                    self.check_binding(&candidate, &point)?;
                    prepared.point = Some(point);
                    prepared.node = node;
                    prepared.anchor = binding;
                } else if let Some(anchor) = node_anchor(&candidate.context.anchor) {
                    self.node_access(Some(who), &anchor)?;
                }
                validate_inherited_policy(prepared.policy, &candidate, prepared.point.is_some())
                    .map_err(|_| Invalid)?;
                if !self.kernel.can_admit(&candidate, now, None, true) {
                    return Err(Capacity);
                }
                prepared.child_id = Some(self.free_id().ok_or(Capacity)?);
            }
            TgCommand::Reincarnate { target, patch } => {
                self.authorized(me, target, Right::whole(Verb::Reincarnate))?;
                let mut rest = patch.clone();
                if let Some(map) = rest.as_object_mut() {
                    map.remove("v");
                }
                // Every leaf the patch writes needs `write`, the three
                // identity fields excepted, judged on the same base the
                // reducer uses.
                let fallback = TriggerConfig::default();
                let base = self
                    .configs
                    .get(target)
                    .map_or(&fallback, |store| store.config().as_ref());
                for leaf in manage::named_leaves(base, &rest).map_err(map_error)? {
                    use crate::contract::field::Segment as FieldSegment;
                    let is_identity = matches!(
                        leaf.segments(),
                        [FieldSegment::Name(root), FieldSegment::Name(field)]
                            if root == "identity"
                                && matches!(field.as_str(), "ring" | "owner" | "scope")
                    );
                    if !is_identity {
                        self.authorized(me, target, Right::write(leaf))?;
                    }
                }
                let h = self.handle(target).ok_or(Denied)?;
                self.check_direction(who, h)?;
                prepared.policy = inherited_policy(&self.kernel, h);
                let base = self.configs.get(target).ok_or(Denied)?.config().clone();
                let (candidate, _) =
                    apply_patch(&base, &rest, PatchMode::Create).map_err(|_| Invalid)?;
                if malformed_node_anchor(&candidate.context.anchor) {
                    return Err(Invalid);
                }
                // The generation takes over the prefix of the old one, unless
                // the new configuration names a node. A prefix that descends
                // from a node changes hands only to a creator that may read
                // that node.
                let inherited = match node_anchor(&candidate.context.anchor) {
                    Some(_) => None,
                    None if candidate.target.kind == TargetKind::Llm => {
                        self.check_inherited(who, h)?
                    }
                    None => None,
                };
                // Only the round that issues the command may still be in flight.
                let active = self.kernel.lookup(h).map_or(0, |s| s.active);
                if self.fault == Some(HarnessFault::Slot)
                    || active > 1
                    || (active == 1 && target != me)
                {
                    return Err(Capacity);
                }
                let point = match self.fault {
                    Some(HarnessFault::Anchor) => None,
                    _ => self
                        .kernel
                        .lookup(h)
                        .and_then(|s| s.recipe.as_ref())
                        .map(|r| r.point.clone()),
                };
                if !self.kernel.can_admit(&candidate, now, Some(h), true) {
                    return Err(Capacity);
                }
                if let Some(anchor) = node_anchor(&candidate.context.anchor) {
                    // A generation anchored at a history node starts from the
                    // context before it, like a copy does.
                    if candidate.target.kind == TargetKind::Llm
                        && self.fault != Some(HarnessFault::Anchor)
                    {
                        let binding = self.node_point(Some(who), &anchor, &candidate)?;
                        self.check_binding(&candidate, &binding.point)?;
                        prepared.node = Some(binding.node);
                        prepared.anchor = Some(binding);
                    } else {
                        self.node_access(Some(who), &anchor)?;
                    }
                } else {
                    prepared.node = inherited;
                }
                if candidate.target.kind == TargetKind::Llm {
                    let prefix = prepared
                        .anchor
                        .as_ref()
                        .map(|binding| binding.point.clone())
                        .or(point.clone())
                        .ok_or(Denied)?;
                    self.check_binding(&candidate, &prefix)?;
                    prepared.point = Some(prefix);
                } else {
                    prepared.point = point;
                }
                validate_inherited_policy(prepared.policy, &candidate, prepared.point.is_some())
                    .map_err(|_| Invalid)?;
            }
            _ => {}
        }
        Ok(prepared)
    }
    /// One right of the caller on a target, before anything else is looked at.
    fn authorized(&self, me: &str, target: &str, right: Right) -> Result<()> {
        if self
            .perms
            .check(&Principal::trigger(me.to_string()), target, &right)
            .is_none()
        {
            return Err(Denied);
        }
        Ok(())
    }
    /// The prefix an instance hands on: the one its own recipe is bound to.
    fn inherited_point(&self, h: Handle) -> Result<Arc<CachePoint>> {
        if self.fault == Some(HarnessFault::Anchor) {
            return Err(Denied);
        }
        self.kernel
            .lookup(h)
            .and_then(|s| s.recipe.as_ref())
            .map(|r| r.point.clone())
            .ok_or(Denied)
    }
    /// The Ring of the caller has to be able to manage the Ring of the target.
    fn check_direction(&self, who: Handle, target: Handle) -> Result<()> {
        let issuer = ring_of(self.kernel.ring(who).ok_or(Denied)?);
        let target = ring_of(self.kernel.ring(target).ok_or(Denied)?);
        if self.fault == Some(HarnessFault::Ring) || !may_manage(issuer, target) {
            return Err(Denied);
        }
        Ok(())
    }
    /// The prefix a creation command binds, and the history anchor it came
    /// from when the command names one.
    fn prefix_for(
        &mut self,
        t: &Turn,
        anchor: &str,
        config: &TriggerConfig,
    ) -> Result<(Arc<CachePoint>, Option<NodeBinding>)> {
        if self.fault == Some(HarnessFault::Anchor) {
            return Err(Denied);
        }
        match node_anchor(anchor) {
            Some(anchor) => {
                let binding = self.node_point(Some(t.source), &anchor, config)?;
                Ok((binding.point.clone(), Some(binding)))
            }
            None => Ok((self.anchor_point(t, anchor)?, None)),
        }
    }
    fn check_binding(&self, config: &TriggerConfig, point: &Arc<CachePoint>) -> Result<()> {
        if self.fault == Some(HarnessFault::Bind)
            || self.kernel.check_config_binding(config, point).is_err()
        {
            return Err(Invalid);
        }
        Ok(())
    }
    /// The first unreserved vacancy, unless a grant still names that id.
    fn free_id(&self) -> Option<String> {
        if self.fault == Some(HarnessFault::Slot) {
            return None;
        }
        let (slot, generation) = self
            .kernel
            .slots
            .iter()
            .enumerate()
            .filter(|(slot, s)| s.state == State::Vacant && !self.pending_slots.contains(slot))
            .find_map(|(i, s)| Some((i, s.generation.checked_add(1)?)))?;
        let text = id(Handle {
            kernel: self.kernel.id,
            slot,
            generation,
        });
        (!self.configs.contains_key(&text) && !self.perms.has_target(&text)).then_some(text)
    }

    /// Give a newly created model child a node-level read grant on every
    /// archived node of the exact prefix it inherited from an authorized anchor
    /// or parent. This is the read-only capability the old host gave creators
    /// children for their own context; it never grants Edit and never carries
    /// content_classes/clearance credentials, which remain default on the child.
    #[cfg(feature = "sqlite")]
    fn grant_anchored_prefix_read(&mut self, child: Handle, prepared: &Prepared) {
        if prepared.node.is_none() {
            return;
        }
        let holder = id(child);
        let Some(archive) = self.archive_mut() else { return; };
        let mut cursor = prepared.point.as_ref();
        while let Some(point) = cursor {
            if let Some(node) = archive.node_of_point(point) {
                let _ = archive.grant(
                    &crate::history::Principal::host(),
                    &holder,
                    crate::history::Verb::Read,
                    crate::history::Scope::Node,
                    node,
                    None,
                );
            }
            cursor = point.parent();
        }
    }

    /// Carry the reducer's effects out on the kernel and shape the receipt.
    /// First everything that can still refuse, then the commit: nothing in
    /// the commit phase can fail, so a refusal leaves the world as it was.
    fn execute(
        &mut self,
        t: &mut Turn,
        command: &TgCommand,
        mut outcome: manage::Outcome,
        before: &BTreeMap<String, ConfigStore>,
        prepared: Prepared,
        now: u64,
    ) -> Result<Value> {
        let who = t.source;
        let anchor_legacy = match command {
            TgCommand::New {
                anchor: Anchor::Trigger(anchor),
                ..
            } => self.handle(anchor).is_some_and(|h| self.legacy(h)),
            TgCommand::Copy { target, .. } => self.handle(target).is_some_and(|h| self.legacy(h)),
            _ => false,
        };
        // The version an instance had when a command that ends it arrived:
        // after the commit the instance is gone and the kernel cannot say.
        let gone_version = match command {
            TgCommand::Delete { target }
            | TgCommand::Stop { target, .. }
            | TgCommand::Reincarnate { target, .. }
            | TgCommand::RevokeCaps { target, .. } => self
                .handle(target)
                .and_then(|h| self.kernel.latest_version(h))
                .map(|version| (target.clone(), version)),
            _ => None,
        };
        // Phase one: everything that can still refuse. Nothing is changed.
        let mut steps: Vec<Step> = Vec::new();
        // What a capability revocation really takes away: the names it asked
        // for and the ones the instance holds right now.
        let mut capability: Option<(String, Vec<Verb>)> = None;
        // A capability revocation that ends the instance: it is `stop all`.
        let mut stop_all: Option<(Handle, String)> = None;
        for effect in &outcome.effects {
            match effect {
                Effect::Register {
                    id: text,
                    config,
                    deferred,
                    ..
                } => {
                    let h = handle_of(text, self.kernel.id)
                        .filter(|h| id(*h) == *text)
                        .ok_or(Capacity)?;
                    if self.fault == Some(HarnessFault::Adopt) {
                        return Err(Capacity);
                    }
                    let rights = self.created_rights(who, config)?;
                    self.kernel
                        .can_adopt(h.slot, rights, config, now, None)
                        .map_err(map_register)?;
                    if config.target.kind == TargetKind::Llm && prepared.point.is_none() {
                        return Err(Denied);
                    }
                    steps.push(Step::Register {
                        h,
                        config: config.clone(),
                        rights,
                        deferred: *deferred,
                    });
                }
                Effect::Reincarnate { old, config, ring } => {
                    let h = self.handle(old).ok_or(Denied)?;
                    if self.fault == Some(HarnessFault::Adopt) {
                        return Err(Capacity);
                    }
                    let rights = self.created_rights(who, config)?;
                    self.kernel
                        .can_reincarnate(
                            h,
                            rights,
                            config,
                            prepared.point.as_ref(),
                            now,
                        )
                        .map_err(map_register)?;
                    steps.push(Step::Reincarnate {
                        h,
                        config: config.clone(),
                        rights,
                        ring: *ring,
                    });
                }
                Effect::Pause { target } | Effect::Resume { target } | Effect::ReAdmit { target } => {
                    if let Some(h) = self.handle(target)
                        && !steps.iter().any(|s| s.syncs(h))
                    {
                        steps.push(self.check_slot(who, h, before, now)?);
                    }
                }
                Effect::Revoke { target, bits } if capability_bits(bits) => {
                    let h = self.handle(target).ok_or(Denied)?;
                    let Bits::Verbs(verbs) = bits else {
                        continue;
                    };
                    if verbs.contains(&Verb::Run) && self.kernel.ends_on_run_revocation(h) {
                        // The kernel ends this instance when its RUN bit goes,
                        // whatever the configuration says about the target
                        // right now: a parked replacement has not taken
                        // effect. That is `stop all`, and it needs what `stop`
                        // needs, judged on the kernel's own state.
                        self.authorized(&id(who), target, Right::whole(Verb::Stop))?;
                        let issuer = ring_of(self.kernel.ring(who).ok_or(Denied)?);
                        let subject = ring_of(self.kernel.ring(h).ok_or(Denied)?);
                        if !may_manage(issuer, subject) {
                            return Err(Denied);
                        }
                        stop_all = Some((h, target.clone()));
                        continue;
                    }
                    // The caller's own revocation: every gate of the kernel,
                    // checked before anything is changed.
                    if !self
                        .kernel
                        .can_revoke(Some(t), h, bits_rights(bits), |_, _, _| true)
                    {
                        return Err(Denied);
                    }
                    let held: Vec<Verb> = verbs
                        .iter()
                        .copied()
                        .filter(|verb| {
                            self.kernel
                                .permits(h, bits_rights(&Bits::Verbs(vec![*verb])))
                        })
                        .collect();
                    capability = Some((verb_names(verbs), held));
                }
                Effect::Revoke { target, bits } => {
                    if let Some(h) = self.handle(target) {
                        let fire_only = matches!(bits, Bits::Verbs(verbs) if verbs.as_slice() == [Verb::Fire]);
                        let gate = if fire_only && !self.legacy(h) {
                            self.kernel.can_stop_firing(h)
                        } else {
                            self.kernel
                                .can_revoke(None, h, bits_rights(bits), |_, _, _| true)
                        };
                        if !gate {
                            return Err(Denied);
                        }
                    }
                }
                _ => {}
            }
        }
        if let TgCommand::Set { target, .. } = command
            && let Some(h) = self.handle(target)
            && !steps.iter().any(|s| s.syncs(h))
        {
            steps.push(self.check_slot(who, h, before, now)?);
        }
        // The forced failure of the commit phase belongs to creation commands
        // only; every other command commits whatever passed the checks.
        if self.fault == Some(HarnessFault::Commit)
            && matches!(
                command,
                TgCommand::New { .. } | TgCommand::Copy { .. } | TgCommand::Reincarnate { .. } | TgCommand::Sleep { .. }
            )
        {
            return Err(Invalid);
        }
        // Phase two: the commit. Every gate was checked in phase one and
        // nothing below can fail.
        let mut renewed = false;
        for effect in outcome.effects {
            match effect {
                Effect::Renew { .. } => {
                    t.renew_requested = true;
                    renewed = true;
                }
                Effect::Revoke { target, bits } => {
                    if stop_all.as_ref().is_some_and(|(_, text)| *text == target) {
                        // Carried out below, as `stop all`.
                        continue;
                    }
                    if let Some(h) = self.handle(&target) {
                        if matches!(&bits, Bits::Verbs(verbs) if verbs.as_slice() == [Verb::Fire])
                            && !self.legacy(h)
                        {
                            // Stop the emission and keep the generation: the
                            // rounds in flight finish, the record stays.
                            self.kernel.stop_firing(h);
                } else if capability_bits(&bits) {
                            // The caller's own revocation. The kernel checks
                            // its Ring and its REVOKE bit again. Only what the
                            // instance holds is taken; the instance keeps
                            // everything else.
                            let held = capability
                                .as_ref()
                                .map(|(_, held)| held.clone())
                                .unwrap_or_default();
                            let mut revoke = bits_rights(&Bits::Verbs(held.clone()));
                            // A model slot does not hold RUN, but revoking it in
                            // this generation still forbids a parked program
                            // target from acquiring it when it installs.
                            if capability
                                .as_ref()
                                .is_some_and(|(requested, _)| requested.split(',').any(|v| v == "run"))
                            {
                                revoke = revoke | Rights::RUN;
                            }
                            if revoke.0 != 0 {
                                self.kernel.revoke(
                                    Some(t),
                                    h,
                                    revoke,
                                    |_, _, _| true,
                                );
                            }
                        } else {
                            self.kernel
                                .revoke(None, h, bits_rights(&bits), |_, _, _| true);
                            self.kernel.suppress_terminal(h);
                        }
                    }
                }
                Effect::Retire { target } => {
                    // The step that installs the next generation retires the
                    // old one itself.
                    if steps
                        .iter()
                        .any(|s| matches!(s, Step::Reincarnate { h, .. } if id(*h) == target))
                    {
                        continue;
                    }
                    if let Some(h) = self.handle(&target) {
                        self.kernel.revoke(None, h, Rights::ALL, |_, _, _| true);
                        self.kernel.suppress_terminal(h);
                    }
                }
                _ => {}
            }
        }
        // A capability revocation that ends the instance is `stop all`: the
        // kernel ends it, the permission store lets go of its routes and
        // entries, and the report is the one of `stop`.
        let mut stopped = None;
        let is_stop_all = stop_all.is_some();
        if let Some((h, target)) = stop_all {
            let snapshot = self.configs.get(&target).map(|store| store.snapshot());
            self.kernel.revoke(None, h, Rights::ALL, |_, _, _| true);
            self.kernel.suppress_terminal(h);
            outcome.grants = self
                .perms
                .revoke_all_for(&target)
                .into_iter()
                .map(GrantChange::Revoked)
                .collect();
            self.configs.remove(&target);
            self.states.remove(&target);
            stopped = snapshot.map(|snapshot| {
                ConfigEvent::stopped(&snapshot, now, Actor::Trigger(id(who)), Some("all".to_string()))
            });
        }
        for step in steps {
            match step {
                Step::Nothing => {}
                Step::Sync {
                    h,
                    next,
                    plan,
                    version,
                    anchor,
                } => {
                    // The prefix takes effect with the configuration it was
                    // resolved for: now, or once the rounds in flight drain.
                    self.kernel.set_pending_anchor(
                        h,
                        anchor.as_ref().map(|binding| {
                            (binding.anchor.clone(), binding.point.clone(), binding.node)
                        }),
                    );
                    if let Some(binding) = &anchor {
                        self.node_bound(Some(who), binding);
                    }
                    self.kernel.commit_replacement(h, next, plan, version, now, false)
                }
                Step::Legacy(h, change) => self.apply_legacy(h, change, now),
                Step::Register { h, config, rights, deferred } => {
                    let child = self.kernel.install_instance(
                        h.slot,
                        kernel_ring(config.identity.ring),
                        rights,
                        config.clone(),
                        now,
                    );
                    if config.target.kind == TargetKind::Llm
                        && let Some(point) = prepared.point.clone()
                    {
                        self.kernel.install_config_prompt(child, point);
                        self.kernel.set_recipe_anchor_node(child, prepared.node);
                        if let Some(binding) = &prepared.anchor {
                            self.node_bound(Some(who), binding);
                        }
                        // An authorized anchor/inherited prefix becomes a read-only
                        // grant for the child on those exact archive nodes. It does
                        // not carry the host's class/clearance credentials: a labeled
                        // node stays hidden while the child's masks remain default.
                        #[cfg(feature = "sqlite")]
                        self.grant_anchored_prefix_read(child, &prepared);
                    }
                    // The source's locked host policy is replayed before any
                    // later round can be assembled for this child.
                    apply_inherited_policy(&mut self.kernel, child, prepared.policy);
                    if deferred {
                        self.kernel.slots[child.slot].awaiting = Some((t.source, t.sequence));
                        if matches!(command, TgCommand::Sleep { .. }) {
                            self.kernel.slots[child.slot].awaiting_commit_only = true;
                        }
                        self.staged.insert(id(child));
                        t.staged = true;
                    }
                    if anchor_legacy {
                        // What the old host granted a creator on its child.
                        for op in ["get", "text", "ms", "effort", "pause", "delete"] {
                            if self.kernel.permits(t.source, ceiling(op)) {
                                let _ = self.allow(t.source, child, op);
                            }
                        }
                    }
                }
                Step::Reincarnate { h, config, rights, ring } => {
                    let next = self.kernel.commit_reincarnate(
                        h,
                        kernel_ring(ring),
                        rights,
                        config.clone(),
                        prepared.point.clone(),
                        now,
                    );
                    if config.target.kind == TargetKind::Llm {
                        self.kernel.set_recipe_anchor_node(next, prepared.node);
                        if let Some(binding) = &prepared.anchor {
                            self.node_bound(Some(who), binding);
                        }
                        #[cfg(feature = "sqlite")]
                        self.grant_anchored_prefix_read(next, &prepared);
                    }
                    // The new generation keeps the old one's locked policies.
                    apply_inherited_policy(&mut self.kernel, next, prepared.policy);
                }
            }
        }
        // An instance that leaves service leaves no route behind: a deleted
        // instance, `stop all`, a capability revocation that ends the instance,
        // and the old generation of a reincarnate.
        let gone = match command {
            TgCommand::Delete { target }
            | TgCommand::Stop {
                target,
                scope: StopScope::All,
            }
            | TgCommand::Reincarnate { target, .. } => handle_of(target, self.kernel.id),
            TgCommand::RevokeCaps { target, .. } if is_stop_all => {
                handle_of(target, self.kernel.id)
            }
            _ => None,
        };
        if let Some(h) = gone {
            self.prune_routes(h);
        }
        // Nothing was reported until here: a command that failed on the way
        // leaves no event behind.
        let mut events = outcome.events;
        if stopped.is_some() {
            events = stopped.into_iter().collect();
        }
        // A capability revocation reports what it really took away; when the
        // instance held none of the bits, it reports nothing.
        if let Some((requested, held)) = &capability
            && !is_stop_all
        {
            let held = verb_names(held);
            events.retain_mut(|event| {
                if event.kind == ConfigEventKind::Revoked
                    && event.note.as_deref() == Some(requested.as_str())
                {
                    if held.is_empty() {
                        return false;
                    }
                    event.note = Some(held.clone());
                }
                true
            });
        }
        for mut event in events {
            let text = event
                .after
                .as_ref()
                .or(event.before.as_ref())
                .map(|c| c.identity.id.as_str());
            let handle = text.and_then(|id| self.handle(id)).filter(|h| !self.legacy(*h));
            let version = handle
                .and_then(|h| self.kernel.latest_version(h))
                .or_else(|| {
                    gone_version
                        .as_ref()
                        .filter(|(id, _)| Some(id.as_str()) == text)
                        .map(|(_, version)| *version)
                });
            if let Some(version) = version {
                event.version = version;
            }
            // Decide at acceptance. By the time the host drains the queue,
            // this revision may have taken effect or been superseded.
            let parked = handle
                .and_then(|h| self.kernel.lookup(h))
                .is_some_and(|s| s.pending.is_some());
            self.kernel.events.push_back(crate::QueuedConfigEvent { event, parked });
        }
        for change in &outcome.grants {
            let (grant, granted) = match change {
                GrantChange::Issued(view) => (view.id, true),
                GrantChange::Revoked(id) => (*id, false),
            };
            let Some(view) = self.perms.view(grant) else {
                continue;
            };
            self.events.push(HarnessEvent::GrantChanged {
                holder: view.holder.to_string(),
                target: view.target.clone(),
                right: view.right.to_string(),
                level: view.level,
                granted,
                by: view.issuer.to_string(),
                at_us: now,
            });
        }
        if renewed {
            self.events.push(HarnessEvent::Renewed { trigger: id(who) });
        }
        Ok(match command {
            TgCommand::List => {
                let mut rows = outcome.receipt.json["triggers"].clone();
                if let Some(rows) = rows.as_array_mut() {
                    for row in rows {
                        if row["id"].as_str().is_some_and(|text| {
                            self.handle(text).is_some_and(|h| self.kernel.is_stopped(h))
                        }) {
                            row["status"] = json!("stopped");
                        }
                    }
                }
                rows
            }
            TgCommand::Get { target, .. } => {
                let mut value = outcome.receipt.json.clone();
                let handle = self.handle(target);
                if let Some(h) = handle.filter(|h| !self.legacy(*h))
                    && let Some(version) = self.kernel.latest_version(h)
                {
                    value["version"] = json!(version.get());
                }
                let rights: Vec<String> = self
                    .perms
                    .list(&Principal::trigger(id(who)), target)
                    .iter()
                    .take(manage::MAX_RIGHTS_PER_ROW)
                    .map(|view| format!("{}{}", view.level.mark(), view.right))
                    .collect();
                value["rights"] = json!(rights);
                if let Some(text) = value["config"]["input"]["blocks"][0]["text"].as_str() {
                    value["text"] = json!(text);
                }
                if let Some(ms) = value["config"]["source"]["period_ms"].as_u64() {
                    value["ms"] = json!(ms);
                }
                if let Some(effort) = value["config"]["inference"]["effort"].as_str() {
                    value["effort"] = json!(effort);
                }
                if handle.is_some_and(|h| self.kernel.is_stopped(h)) {
                    value["state"]["status"] = json!("stopped");
                }
                value["paused"] = json!(value["state"]["status"] == "paused");
                if !value["state"]["remaining_fires"].is_null() {
                    value["remaining"] = value["state"]["remaining_fires"].clone();
                }
                if let Some(expiry) = value["config"]["limits"]["expires_at_us"].as_u64() {
                    value["expires_us"] = json!(expiry);
                }
                if let Some(h) = handle {
                    value["capabilities"] = json!(self.capabilities(h));
                }
                if value["config"]["context"]["anchor"].is_string()
                    && let Some(h) = handle.filter(|h| !self.legacy(*h))
                    && let Some(slot) = self.kernel.lookup(h)
                    && let Some(effective) = slot.config.as_ref()
                {
                    // The anchor in effect, and the one that waits for the
                    // rounds in flight to drain.
                    value["anchor"] = json!(effective.context.anchor);
                    if let Some((parked, _)) = slot
                        .pending
                        .as_ref()
                        .filter(|(config, _)| config.context.anchor != effective.context.anchor)
                    {
                        value["anchor_pending"] = json!(parked.context.anchor);
                    }
                }
                value
            }
            // Sleep returns the whole receipt: the model needs to see the
            // pending child id, `deferred:true` and the scheduled `at_ms`, not
            // just the id an ordinary new/copy/reincarnate prints.
            TgCommand::Pause { target } | TgCommand::Resume { target }
                if target.starts_with("group:") => outcome.receipt.json.clone(),
            TgCommand::Sleep { .. } => outcome.receipt.json.clone(),
            TgCommand::New { .. } | TgCommand::Copy { .. } | TgCommand::Reincarnate { .. } => {
                outcome.receipt.json["id"].clone()
            }
            TgCommand::Perms { target } => {
                let mut value = outcome.receipt.json.clone();
                // The capabilities of a target are shown to a caller that
                // holds something on it, and to nobody else.
                if let Some(target) = target
                    && let Some(h) = self.handle(target)
                    && !self
                        .perms
                        .list(&Principal::trigger(id(who)), target)
                        .is_empty()
                {
                    value["capabilities"] = json!(self.capabilities(h));
                }
                value
            }
            // The receipt names the instance and the capabilities that went.
            // A revocation that ended the instance is `stop all`, and says so.
            TgCommand::RevokeCaps { target, .. } => {
                if is_stop_all {
                    return Ok(json!({"ok": true, "id": target, "scope": "all"}));
                }
                let mut value = outcome.receipt.json.clone();
                if let Some((_, held)) = &capability {
                    let names: Vec<&str> = held.iter().map(|verb| verb.as_str()).collect();
                    value["revoked"] = json!(names);
                    if names.is_empty() {
                        value["note"] = json!("the instance holds none of them");
                    }
                }
                value
            }
            _ => json!(true),
        })
    }

    /// The capability bits a live instance still holds, by name.
    fn capabilities(&self, h: Handle) -> Vec<&'static str> {
        tg::CAPABILITIES
            .iter()
            .filter(|verb| self.kernel.permits(h, bits_rights(&Bits::Verbs(vec![**verb]))))
            .map(|verb| verb.as_str())
            .collect()
    }
    /// The kernel bits a created instance starts with: the contract's own,
    /// plus REVOKE when the creator holds it, so that an instance a model
    /// created can give up capabilities the way its creator does. Only a
    /// model target inherits it: an entry has to carry every bit of the
    /// instance bound to it.
    fn created_rights(&self, creator: Handle, config: &TriggerConfig) -> Result<Rights> {
        // A frame-change source gets VIEW and CAPTURE at creation. Check
        // the creator now, before installing or reserving a generation.
        if config.source.kind == SourceKind::FrameChange
            && !self.kernel.permits(creator, Rights::VIEW | Rights::CAPTURE)
        {
            return Err(Denied);
        }
        let mut rights = Kernel::instance_rights(config);
        if config.target.kind == TargetKind::Llm && self.kernel.permits(creator, Rights::REVOKE) {
            rights = rights | Rights::REVOKE;
        }
        Ok(rights)
    }

    /// Check what a slot takes from its configuration. Nothing is changed.
    fn check_slot(
        &mut self,
        who: Handle,
        h: Handle,
        before: &BTreeMap<String, ConfigStore>,
        now: u64,
    ) -> Result<Step> {
        let text = id(h);
        let Some(store) = self.configs.get(&text) else {
            return Ok(Step::Nothing);
        };
        let next = store.config().clone();
        if !self.legacy(h) {
            // The kernel's version is the one that counts; the store's own
            // counter never reaches the kernel.
            let version = self
                .kernel
                .latest_version(h)
                .and_then(|v| v.next())
                .ok_or(Invalid)?;
            let (next, mut plan) = self
                .kernel
                .check_replacement(h, &next, version, now)
                .map_err(map_replace)?;
            let mut anchor = None;
            let effective = self.kernel.config(h).map(|c| c.context.anchor.clone());
            if effective.as_deref() != Some(next.context.anchor.as_str()) {
                if malformed_node_anchor(&next.context.anchor) {
                    // A checkpoint number no archive can hold.
                    return Err(Invalid);
                }
                if let Some(node) = node_anchor(&next.context.anchor) {
                    // A history anchor is a drain field: the rounds in flight
                    // keep the prefix they were emitted with, and no new round
                    // starts until the new prefix takes effect.
                    if next.target.kind == TargetKind::Llm {
                        if !self.kernel.lookup(h).is_some_and(|s| s.recipe.is_some()) {
                            return Err(Invalid);
                        }
                        let mut binding = self.node_point(Some(who), &node, &next)?;
                        // The prefix is parked for the text the configuration
                        // carries, which is not always the canonical one.
                        binding.anchor = next.context.anchor.clone();
                        if self.kernel.lookup(h).is_some_and(|s| s.active > 0) {
                            plan = crate::triggers::Plan::Park;
                        }
                        anchor = Some(binding);
                    } else {
                        self.node_access(Some(who), &node)?;
                    }
                }
            }
            return Ok(Step::Sync {
                h,
                next,
                plan,
                version,
                anchor,
            });
        }
        let old = before
            .get(&text)
            .map(|s| s.config().clone())
            .unwrap_or_else(|| next.clone());
        let mut change = LegacyChange::default();
        for leaf in crate::triggers::diff(&old, &next) {
            use crate::contract::field::{Index as FieldIndex, Segment as FieldSegment};
            match leaf.path.segments() {
                [
                    FieldSegment::Name(a),
                    FieldSegment::Name(b),
                    FieldSegment::Index(FieldIndex::At(0)),
                    FieldSegment::Name(c),
                ] if a == "input" && b == "blocks" && c == "text" => {
                    let text = leaf.after.as_str().ok_or(Invalid)?;
                    if !self
                        .kernel
                        .lookup(h)
                        .and_then(|s| s.recipe.as_ref())
                        .is_some_and(|r| matches!(r.blocks.first(), Some(Block::Text(_))))
                    {
                        return Err(Invalid);
                    }
                    change.text = Some(text.to_string());
                }
                [FieldSegment::Name(a), FieldSegment::Name(b)]
                    if a == "source" && b == "period_ms" =>
                {
                    let ms = leaf.after.as_u64().filter(|ms| *ms > 0).ok_or(Invalid)?;
                    change.period = Some(self.check_period(h, ms, now)?);
                }
                [FieldSegment::Name(a), FieldSegment::Name(b)]
                    if a == "inference" && b == "effort" =>
                {
                    let effort = leaf.after.as_str().ok_or(Invalid)?;
                    change.effort = Some(match effort {
                        "none" => Effort::None,
                        "low" => Effort::Low,
                        "medium" => Effort::Medium,
                        "high" => Effort::High,
                        "xhigh" => Effort::Xhigh,
                        "max" => Effort::Max,
                        _ => return Err(Invalid),
                    });
                }
                [FieldSegment::Name(a), FieldSegment::Name(b)]
                    if a == "lifecycle" && b == "enabled" =>
                {
                    change.enabled = Some(leaf.after == Value::Bool(false))
                }
                _ => return Err(Invalid),
            }
        }
        Ok(Step::Legacy(h, change))
    }
    /// The schedule a legacy instance takes from a new period, checked against
    /// its expiry and the model quota. Nothing is changed.
    fn check_period(
        &mut self,
        h: Handle,
        ms: u64,
        now: u64,
    ) -> Result<crate::triggers::ScheduleState> {
        let period_us = ms
            .checked_mul(1000)
            .and_then(std::num::NonZeroU64::new)
            .ok_or(Invalid)?;
        let first_us = now.checked_add(period_us.get()).ok_or(Invalid)?;
        let mut plan = self.kernel.slots[h.slot].schedule.ok_or(Invalid)?;
        if !matches!(plan.config.source, Source::Periodic { .. })
            || first_us >= plan.config.expires_us
        {
            return Err(Invalid);
        }
        plan.config.source = Source::Periodic { first_us, period_us };
        plan.due = first_us;
        // Replace the reservation, never double-count this trigger.
        if let Some(a) = &self.kernel.admission {
            let old = self.kernel.slots[h.slot].schedule.take();
            let fits = a.fits(&self.kernel.slots, plan.config);
            self.kernel.slots[h.slot].schedule = old;
            if !fits {
                return Err(Capacity);
            }
        }
        Ok(plan)
    }
    /// Apply what a legacy slot takes from its configuration.
    fn apply_legacy(&mut self, h: Handle, change: LegacyChange, _now: u64) {
        if let Some(text) = change.text {
            self.kernel
                .edit_text(None, h, 0, text, |_, _, _| true);
        }
        if let Some(plan) = change.period {
            self.kernel.slots[h.slot].schedule = Some(plan);
        }
        if let Some(effort) = change.effort {
            self.kernel.slots[h.slot].inference.effort = effort;
        }
        if let Some(paused) = change.enabled {
            self.kernel.slots[h.slot].paused = paused;
        }
    }

    fn anchor_point(&self, t: &Turn, anchor: &str) -> Result<Arc<CachePoint>> {
        match anchor {
            // The prefix of the round that issued the command.
            "base" | "self" => t.recipe.as_ref().map(|r| r.point.clone()).ok_or(Denied),
            other => self
                .handle(other)
                .and_then(|h| self.kernel.lookup(h)?.recipe.as_ref().map(|r| r.point.clone()))
                .ok_or(Denied),
        }
    }
    /// A deleted instance leaves no route behind.
    fn prune_routes(&mut self, gone: Handle) {
        for slot in &mut self.kernel.slots {
            if let Some(recipe) = &mut slot.recipe
                && recipe.routes.iter().any(|(_, dest)| *dest == gone)
            {
                Arc::make_mut(recipe)
                    .routes
                    .retain(|(_, dest)| *dest != gone);
            }
        }
    }
}

/// Host policies that live in the locked recipe rather than the editable
/// contract config. They must follow a copy / reincarnate / anchored new
/// instance; otherwise an authorised Ring 1 edit could launder a pure-macro
/// or management-bound source into a normal Trigger by copying it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct InheritedPolicy {
    management: bool,
    macro_only: bool,
}

fn inherited_policy(kernel: &Kernel, source: Handle) -> InheritedPolicy {
    kernel
        .lookup(source)
        .and_then(|slot| slot.recipe.as_ref())
        .map(|recipe| InheritedPolicy {
            management: recipe.advanced_tg,
            macro_only: recipe.macro_only,
        })
        .unwrap_or_default()
}

/// Refuse before any mutation when the derived instance cannot carry the
/// source's policy shape. `management` only applies to a Supervisor model
/// recipe; `macro_only` only applies to a Ring 2 model recipe (whose prompt is
/// then locked back to Symbols no matter what the editable config says).
fn validate_inherited_policy(
    policy: InheritedPolicy,
    candidate: &TriggerConfig,
    has_point: bool,
) -> std::result::Result<(), ()> {
    if policy.macro_only
        && (candidate.identity.ring != config::Ring::Reactor
            || candidate.target.kind != TargetKind::Llm)
    {
        return Err(());
    }
    if policy.management
        && candidate.identity.ring == config::Ring::Supervisor
        && (candidate.target.kind != TargetKind::Llm || !has_point)
    {
        return Err(());
    }
    Ok(())
}

/// Replay the source's locked policies on the freshly installed child. The
/// prepare phase already rejected shapes these cannot apply to; the debug
/// assertion catches a future divergence.
fn apply_inherited_policy(kernel: &mut Kernel, handle: Handle, policy: InheritedPolicy) {
    let mut applied = true;
    if policy.macro_only {
        applied &= kernel.set_macro_only(handle, true);
    }
    if policy.management && kernel.ring(handle) == Some(crate::Ring::Supervisor) {
        applied &= kernel.enable_management(handle, true);
    }
    debug_assert!(applied, "validated inherited host policy must apply to the derived instance");
}

/// What a creation command settled before the reducer ran.
#[derive(Default)]
struct Prepared {
    child_id: Option<String>,
    /// The prefix a model instance is bound to.
    point: Option<Arc<CachePoint>>,
    /// The history anchor that prefix was taken from.
    anchor: Option<NodeBinding>,
    /// The node the prefix descends from, when it descends from one.
    node: Option<i64>,
    /// Host policy of the source instance, replayed on the derived child.
    policy: InheritedPolicy,
}

/// One committed change of a command, checked in the first phase.
enum Step {
    /// Nothing: the slot has no configuration the harness manages.
    Nothing,
    /// A contract slot takes a checked replacement.
    Sync {
        h: Handle,
        next: Arc<TriggerConfig>,
        plan: crate::triggers::Plan,
        version: ConfigVersion,
        /// The history anchor the replacement retargets to, if any.
        anchor: Option<NodeBinding>,
    },
    /// A legacy slot takes what its configuration changed.
    Legacy(Handle, LegacyChange),
    /// A new instance takes a checked slot.
    Register {
        h: Handle,
        config: Arc<TriggerConfig>,
        rights: Rights,
        deferred: bool,
    },
    /// A new generation takes the slot of the old one.
    Reincarnate {
        h: Handle,
        config: Arc<TriggerConfig>,
        rights: Rights,
        ring: config::Ring,
    },
}
impl Step {
    fn syncs(&self, h: Handle) -> bool {
        matches!(self, Step::Sync { h: sh, .. } | Step::Legacy(sh, _) if *sh == h)
    }
}

/// What a legacy slot takes from a configuration change.
#[derive(Default)]
struct LegacyChange {
    text: Option<String>,
    period: Option<crate::triggers::ScheduleState>,
    effort: Option<Effort>,
    enabled: Option<bool>,
}
/// The Ring directory of a kernel nobody is changing.
struct Directory<'a> {
    kernel: &'a Kernel,
}
impl Rings for Directory<'_> {
    fn ring(&self, trigger: &str) -> Option<config::Ring> {
        let h = handle_of(trigger, self.kernel.id)?;
        if id(h) != trigger {
            return None;
        }
        Some(ring_of(self.kernel.ring(h)?))
    }
}

/// `{"kind":"periodic","period_ms":N,"first_ms":null}`: one period after creation.
fn periodic_source(period_ms: u64) -> Value {
    json!({"kind": "periodic", "period_ms": period_ms, "first_ms": Value::Null})
}

/// The input blocks a legacy recipe already carries, as configuration.
fn legacy_blocks(recipe: Option<&crate::prompt::Recipe>, feeds: &mut Vec<FeedSpec>) -> Vec<BlockSpec> {
    let Some(recipe) = recipe else {
        return Vec::new();
    };
    recipe
        .blocks
        .iter()
        .map(|block| match block {
            Block::Text(text) => BlockSpec {
                kind: BlockKind::Text,
                text: text.clone(),
                ..Default::default()
            },
            Block::Timing => BlockSpec {
                kind: BlockKind::Timing,
                ..Default::default()
            },
            Block::Tools(_) => BlockSpec {
                kind: BlockKind::Tools,
                ..Default::default()
            },
            Block::Feed(feed) => {
                let preroll_ms = feed.pre_roll_us / 1000;
                match feed.kind {
                    Kind::Frames => {
                        feeds.push(FeedSpec {
                            id: feed.id,
                            window: FeedWindow {
                                latest: Some(LatestWindow::default()),
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                        BlockSpec {
                            kind: BlockKind::Video,
                            source: Some(format!("feed:{}", feed.id)),
                            preroll_ms,
                            ..Default::default()
                        }
                    }
                    Kind::Text => BlockSpec {
                        kind: BlockKind::Sql,
                        source: Some(format!("sql:feed{}", feed.id)),
                        preroll_ms,
                        ..Default::default()
                    },
                    Kind::Audio => BlockSpec {
                        kind: BlockKind::Audio,
                        source: Some(format!("program:{}.audio", feed.id)),
                        preroll_ms,
                        ..Default::default()
                    },
                }
            }
        })
        .collect()
}

// --- P08 controlled Harness definition/permission snapshot and restore ---
impl Harness {
    /// Export the persistent contract definition graph: ConfigStore versions,
    /// reducer state, root/derived grants with revocation flags, ceilings, holder
    /// clearances, old-host authorization names and the harness clock. Transient
    /// events/anchor scans/staged children are deliberately not exported.
    pub fn checkpoint_export(&self) -> std::result::Result<crate::checkpoint::HarnessCheckpoint, String> {
        let mut configs = Vec::new();
        for (id, store) in &self.configs { configs.push(store.checkpoint_export(id)); }
        let mut states = Vec::new();
        for (id, parts) in &self.states { states.push(crate::checkpoint::ConfigStateCheckpoint { id: id.clone(), state: serde_json::to_value(parts).map_err(|e| e.to_string())? }); }
        let extra = self.extra.iter().map(|(h, t, name, issuer)| (
            crate::checkpoint::HandleCheckpoint { kernel: h.kernel, slot: h.slot, generation: h.generation },
            crate::checkpoint::HandleCheckpoint { kernel: t.kernel, slot: t.slot, generation: t.generation },
            name.clone(), issuer.map(|h| crate::checkpoint::HandleCheckpoint { kernel: h.kernel, slot: h.slot, generation: h.generation }),
        )).collect();
        Ok(crate::checkpoint::HarnessCheckpoint { configs, states, clearance: self.history.clearance.clone(), classes: Some(self.history.classes.clone()), extra, clock: self.clock })
    }

    /// Restore definitions/state/permissions into a fresh Harness. No queued
    /// events, anchor resolutions, fault flags, staged children or live tokens
    /// are restored; the new archive attachment is preserved as-is.
    pub fn checkpoint_permissions(&self) -> crate::checkpoint::PermCheckpoint { self.perms.checkpoint_export() }
    pub fn checkpoint_restore(&mut self, cp: &crate::checkpoint::HarnessCheckpoint, perms: &crate::checkpoint::PermCheckpoint) -> std::result::Result<(), String> {
        let mut configs = BTreeMap::new();
        for c in &cp.configs {
            let store = ConfigStore::checkpoint_restore(c).map_err(|v| format!("invalid recovered config {}: {v:?}", c.id))?;
            if configs.insert(c.id.clone(), store).is_some() { return Err(format!("duplicate recovered config {}", c.id)); }
        }
        let mut states = BTreeMap::new();
        for s in &cp.states {
            let parts: StateParts = serde_json::from_value(s.state.clone()).map_err(|e| format!("invalid recovered state {}: {e}", s.id))?;
            if states.insert(s.id.clone(), parts).is_some() { return Err(format!("duplicate recovered state {}", s.id)); }
        }
        let mk = |h: &crate::checkpoint::HandleCheckpoint| Handle { kernel: h.kernel, slot: h.slot, generation: h.generation };
        let extra: Vec<(Handle, Handle, String, Option<Handle>)> = cp.extra.iter().map(|(h, t, name, issuer)| (mk(h), mk(t), name.clone(), issuer.as_ref().map(mk))).collect();
        self.perms.restore_checkpoint(perms)?;
        self.configs = configs;
        self.states = states;
        self.extra = extra;
        // P05 credentials must restore as one consistent pair. A snapshot from
        // before these fields carries neither side: fail closed to clearance 0 /
        // no classes instead of silently keeping old clearance or promoting a
        // legacy config value. New snapshots carry Some and restore exactly.
        if let Some(classes) = &cp.classes {
            self.history.clearance = cp.clearance.clone();
            self.history.classes = classes.clone();
        } else {
            self.history.clearance.clear();
            self.history.classes.clear();
        }
        self.clock = cp.clock;
        self.staged.clear();
        self.events.clear();
        self.anchors.clear();
        self.fault = None;
        // Restore the permission graph first so retiring uncommitted children
        // also withdraws the grants derived from theirs, before any host use.
        self.prune();
        Ok(())
    }
}
