//! The management reducer: applies one `tg` command to configuration,
//! runtime state and permissions.
//!
//! The reducer is a pure function over a [`World`]: no kernel, no clock, no
//! I/O. It checks the Ring exposure and the grants, applies the command and
//! returns a receipt for the model together with the effects the kernel
//! still has to carry out.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};

use serde_json::{Map, Value, json};

use super::config::{Ring, TriggerConfig};
use super::delta::{FieldChange, PatchMode, Reject, apply_delta, apply_patch, leaves_of};
use super::event::{Actor, ConfigEvent};
use super::field::{
    BudgetImpact, FieldPath, FieldType, Index, NodeKind, Segment, classify, is_optional_node,
    leaf_paths_under, lookup,
};
use super::perm::{
    Denied, GrantId, GrantView, Level, PermStore, Principal, Right, Rings, Seed, Verb, may_create,
    may_manage,
};
use super::state::{StateParts, Status, TriggerState};
use super::tg::{Anchor, ErrorCode, Exposure, StopScope, TgCommand, TgError, trigger_id};
use super::validate::{Violation, validate};
use super::version::{ConfigStore, ConfigVersion, EditError, Snapshot};

/// Most Trigger rows in a `list` receipt.
pub const MAX_LIST_ROWS: usize = 16;
/// Most rights in one `list` row.
pub const MAX_RIGHTS_PER_ROW: usize = 8;
/// Most grants in a `perms` receipt.
pub const MAX_PERMS_ROWS: usize = 24;
/// Most hidden field paths in a `get` receipt.
pub const MAX_HIDDEN_PATHS: usize = 64;
/// Longest short receipt, in characters.
pub const MAX_SHORT_LEN: usize = 160;
/// Most rights a creator inherits on the instance it creates.
pub const MAX_MIRRORED_GRANTS: usize = 16;

/// What a new instance may do to itself: fire, renew, pause, resume, stop
/// and branch from its own rounds, and commit its context. Nothing else.
pub const BASE_SELF_RIGHTS: &[Verb] = &[
    Verb::Fire,
    Verb::Renew,
    Verb::Pause,
    Verb::Resume,
    Verb::Stop,
    Verb::New,
    Verb::Commit,
];

/// What the reducer needs from the host besides the Ring directory.
pub trait Host: Rings {
    /// Whether a configuration passes admission: budget, reservations,
    /// capacity.
    fn admits(&mut self, config: &TriggerConfig) -> bool;

    /// The `context.anchor` text an instance created from this anchor gets;
    /// `None` when the anchor cannot be used here.
    fn resolve_anchor(&mut self, anchor: &Anchor, operator: &str) -> Option<String>;

    /// An unused instance id; `None` when the kernel has no free slot.
    fn allocate_id(&mut self) -> Option<String>;

    /// The id of the next generation of an existing instance: `T<n>.<g+1>`.
    /// `None` when the slot cannot take another generation.
    fn allocate_generation(&mut self, old: &str) -> Option<String> {
        next_generation(old)
    }
}

/// Everything one command reads and writes.
pub struct World<'a> {
    pub perms: &'a mut PermStore,
    /// Current configuration of every instance, by id.
    pub configs: &'a mut BTreeMap<String, ConfigStore>,
    /// Runtime state of every instance, by id.
    pub states: &'a mut BTreeMap<String, StateParts>,
    pub host: &'a mut dyn Host,
    /// Monotonic microseconds, injected by the host.
    pub now_us: u64,
}

/// What the model is told back.
#[derive(Debug, Clone, PartialEq)]
pub struct Receipt {
    /// The receipt of a Functions round.
    pub json: Value,
    /// The receipt of a Compact or Symbols round.
    pub short: String,
}

/// Which kernel permission bits a revocation takes away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bits {
    /// Only the named verbs.
    Verbs(Vec<Verb>),
    /// Every permission bit of the generation.
    All,
}

/// What the kernel still has to do. The reducer changes no kernel state.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Unified revocation: take permission bits away from an instance.
    Revoke { target: String, bits: Bits },
    /// Register a new instance. `deferred` waits for this round's commit.
    Register {
        id: String,
        config: Arc<TriggerConfig>,
        owner: String,
        deferred: bool,
    },
    /// Stop scheduling new rounds, keep phase and quota.
    Pause { target: String },
    /// Schedule again.
    Resume { target: String },
    /// Retire the generation.
    Retire { target: String },
    /// Keep the issuing instance running after this round.
    Renew { target: String },
    /// Run admission again for an instance whose budget-relevant fields changed.
    ReAdmit { target: String },
    /// Start a new generation of an instance: `config` is the whole
    /// configuration of the new generation, `ring` its Ring.
    Reincarnate { old: String, config: Arc<TriggerConfig>, ring: Ring },
}

/// A permission change for the `grant.changed` event.
#[derive(Debug, Clone, PartialEq)]
pub enum GrantChange {
    Issued(GrantView),
    Revoked(GrantId),
}

/// The result of one command.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub receipt: Receipt,
    pub effects: Vec<Effect>,
    pub events: Vec<ConfigEvent>,
    pub grants: Vec<GrantChange>,
}

impl Outcome {
    fn receipt(json: Value, short: impl Into<String>) -> Self {
        Self {
            receipt: Receipt { json, short: short.into() },
            effects: Vec::new(),
            events: Vec::new(),
            grants: Vec::new(),
        }
    }
}

fn err(code: ErrorCode, message: impl Into<String>) -> TgError {
    TgError::new(code, message)
}

fn not_found(message: impl Into<String>) -> TgError {
    err(ErrorCode::NotFound, message)
}

fn permission(message: impl Into<String>) -> TgError {
    err(ErrorCode::Permission, message)
}

fn invalid(message: impl Into<String>) -> TgError {
    err(ErrorCode::Invalid, message)
}

fn actor(operator: &str) -> Actor {
    Actor::Trigger(operator.to_string())
}

fn exists(world: &World<'_>, id: &str) -> Result<(), TgError> {
    if world.host.ring(id).is_some() {
        Ok(())
    } else {
        Err(not_found(format!("unknown Trigger {id}")))
    }
}

/// The operator and the target must exist, and the operator's Ring must
/// manage the target's.
fn require_ring_management(world: &World<'_>, operator: &str, target: &str) -> Result<(), TgError> {
    let ring = |id: &str| world.host.ring(id).ok_or_else(|| not_found(format!("unknown Trigger {id}")));
    let operator_ring = ring(operator)?;
    let target_ring = ring(target)?;
    if !may_manage(operator_ring, target_ring) {
        return Err(err(ErrorCode::Ring, format!("Ring {operator_ring} may not manage Ring {target_ring}")));
    }
    Ok(())
}

/// The current time and the target's configuration snapshot, in that order.
fn target_snapshot(world: &World<'_>, target: &str) -> Result<(u64, Snapshot), TgError> {
    exists(world, target)?;
    let now = world.now_us;
    let store = world.configs.get(target).ok_or_else(|| not_found(format!("unknown Trigger {target}")))?;
    Ok((now, store.snapshot()))
}

/// The first live `use` grant that lets the operator do this to the target.
fn need(world: &World<'_>, operator: &str, target: &str, right: &Right) -> Result<GrantId, TgError> {
    world
        .perms
        .check(&Principal::trigger(operator), target, right)
        .ok_or_else(|| permission(format!("{operator} lacks `{right}` on {target}")))
}

fn violations_error(violations: &[Violation]) -> TgError {
    match violations.first() {
        Some(v) => invalid(format!("{}: {}", v.path, v.message)),
        None => invalid("invalid configuration"),
    }
}

/// Map a refused delta to a stable code. Unknown fields and fields a delta
/// may never edit keep their own codes; everything else is `invalid`.
fn reject_error(reject: Reject) -> TgError {
    match reject {
        Reject::UnknownField { path } => err(ErrorCode::UnknownField, format!("unknown field `{path}`")),
        Reject::ChangeClass { path, class } => err(ErrorCode::Immutable, format!("`{path}` is {class}")),
        Reject::NeedsReincarnate { path } => err(
            ErrorCode::Immutable,
            format!("`{path}` changes only with a new generation"),
        ),
        Reject::Null { path } => invalid(format!("`{path}` is not optional")),
        Reject::TypeMismatch { path, expected } => invalid(format!("`{path}` expects {expected}")),
        Reject::NotAnObject { path } => invalid(format!("`{path}` needs an object")),
        Reject::MixedRemove { path } => invalid(format!("`{path}`: $remove must be the only key")),
        Reject::DuplicateIndex { path, index } => {
            invalid(format!("`{path}`: duplicate index {index}"))
        }
        Reject::UnknownIndex { path, index } => {
            invalid(format!("`{path}`: index {index} does not exist"))
        }
        Reject::IndexTooFar { path, index, len } => {
            invalid(format!("`{path}` has {len} items: index {index} is too far"))
        }
        Reject::TooLarge { what, limit } => {
            invalid(format!("the delta exceeds the limit for {what}: {limit}"))
        }
        Reject::NoChange => invalid("the delta changes no leaf"),
        Reject::Invalid(violations) => violations_error(&violations),
        Reject::Malformed { detail } => invalid(detail),
    }
}

fn edit_error(error: EditError) -> TgError {
    match error {
        EditError::VersionMismatch { expected, actual } => err(
            ErrorCode::VersionConflict,
            format!("expected {expected}, the configuration is at {actual}"),
        ),
        EditError::Rejected(reject) => reject_error(reject),
        EditError::Overflow => invalid("the version counter ran out"),
    }
}

fn denied_error(denied: Denied) -> TgError {
    match denied {
        Denied::UnknownTrigger(id) => not_found(format!("unknown Trigger {id}")),
        Denied::RingDirection { .. } => err(ErrorCode::Ring, denied.to_string()),
        Denied::Duplicate => invalid(denied.to_string()),
        Denied::UnknownGrant(_) => not_found(denied.to_string()),
        _ => permission(denied.to_string()),
    }
}

fn right_label(view: &GrantView) -> String {
    format!("{}{}", view.level.mark(), view.right)
}

fn grant_row(view: &GrantView) -> Value {
    json!({
        "target": view.target,
        "right": view.right.to_string(),
        "level": view.level.as_str(),
        "by": view.issuer.to_string(),
        "root": view.root,
        "chain": view.upstream.iter().map(|id| id.get()).collect::<Vec<_>>(),
        "at_us": view.issued_at_us,
    })
}

/// Join short receipt parts, bounded by [`MAX_SHORT_LEN`].
fn join_short(parts: &[String]) -> String {
    if parts.is_empty() {
        return "none".to_string();
    }
    let mut out = String::new();
    for part in parts {
        let separator = if out.is_empty() { "" } else { "; " };
        if out.chars().count() + separator.chars().count() + part.chars().count() > MAX_SHORT_LEN {
            out.push_str("...");
            break;
        }
        out.push_str(separator);
        out.push_str(part);
    }
    out
}

/// Scope limits management even when a broad grant exists. Ownership is
/// generation-specific and never substitutes for a permission check.
pub(crate) fn scope_allows(config: &TriggerConfig, operator: &str, ring: Ring) -> bool {
    config.identity.scope != super::config::Scope::Private
        || ring == Ring::System
        || config.identity.owner == operator
}

pub(crate) fn managed_target(command: &TgCommand) -> Option<&str> {
    match command {
        TgCommand::Set { target, .. }
        | TgCommand::Extend { target, .. }
        | TgCommand::Reincarnate { target, .. }
        | TgCommand::Pause { target }
        | TgCommand::Resume { target }
        | TgCommand::Delete { target }
        | TgCommand::Stop { target, .. }
        | TgCommand::Grant { target, .. }
        | TgCommand::Revoke { target, .. }
        | TgCommand::RevokeCaps { target, .. } => Some(target),
        // Copy and New use their own read and creation rights. Neither
        // mutates the source. Renewal and sleep concern only the caller.
        TgCommand::Copy { .. } | TgCommand::New { .. } | TgCommand::Renew { .. }
        | TgCommand::Sleep { .. } | TgCommand::List | TgCommand::Get { .. }
        | TgCommand::Perms { .. } => None,
    }
}

/// Apply one command issued by the `operator` Trigger.
///
/// The exposure is checked again here: a command parsed under a wider
/// exposure is refused when the issuing Trigger's own exposure forbids it.
pub fn apply(
    world: &mut World<'_>,
    operator: &str,
    exposure: Exposure,
    command: &TgCommand,
) -> Result<Outcome, TgError> {
    if !exposure.allows(command.op()) {
        return Err(err(
            ErrorCode::Ring,
            format!("{} may not use `{}`", exposure.label(), command.op()),
        ));
    }
    exists(world, operator)?;
    if let Some(target) = managed_target(command)
        && !(target == operator && matches!(command, TgCommand::Stop { .. }))
        && let Some(store) = world.configs.get(target)
        && !world.host.ring(operator).is_some_and(|ring| scope_allows(store.config(), operator, ring))
    {
        return Err(permission("management denied"));
    }
    match command {
        TgCommand::Renew { target } => renew(world, operator, target.as_deref()),
        TgCommand::List => list(world, operator),
        TgCommand::Get { target, path } => get(world, operator, target, path.as_ref()),
        TgCommand::New { anchor, patch } => new(world, operator, anchor, patch),
        TgCommand::Copy { target, patch } => copy(world, operator, target, patch.as_ref()),
        TgCommand::Set { target, patch } => edit(world, operator, target, patch, false),
        TgCommand::Extend { target, patch } => edit(world, operator, target, patch, true),
        TgCommand::Reincarnate { target, patch } => reincarnate(world, operator, target, patch),
        TgCommand::Pause { target } => set_enabled(world, operator, target, false),
        TgCommand::Resume { target } => set_enabled(world, operator, target, true),
        TgCommand::Delete { target } => destroy(world, operator, target, true),
        TgCommand::Stop { target, scope } => stop(world, operator, target, *scope),
        TgCommand::Sleep { delay_ms, patch } => sleep(world, operator, *delay_ms, patch.as_ref()),
        TgCommand::Grant { holder, target, right, level } => {
            grant(world, operator, holder, target, right, *level)
        }
        TgCommand::Revoke { holder, target, right, level } => {
            revoke(world, operator, holder, target, right, *level)
        }
        TgCommand::RevokeCaps { target, caps } => revoke_caps(world, operator, target, caps),
        TgCommand::Perms { target } => perms(world, operator, target.as_deref()),
    }
}

/// `+`, `Tn+`, `renew Tn`: only the issuing Trigger renews itself, and a
/// renewal adds neither rounds nor lifetime.
fn renew(world: &mut World<'_>, operator: &str, target: Option<&str>) -> Result<Outcome, TgError> {
    let target = target.unwrap_or(operator);
    if target != operator {
        return Err(permission("a Trigger renews only itself"));
    }
    need(world, operator, operator, &Right::whole(Verb::Renew))?;
    let mut outcome = Outcome::receipt(json!({"ok": true, "renewed": operator}), "ok");
    outcome.effects.push(Effect::Renew { target: operator.to_string() });
    Ok(outcome)
}

fn group_read_right() -> &'static Right {
    static RIGHT: OnceLock<Right> = OnceLock::new();
    RIGHT.get_or_init(|| Right::read(FieldPath::parse("identity.group").expect("group field")))
}

fn labels_read_right() -> &'static Right {
    static RIGHT: OnceLock<Right> = OnceLock::new();
    RIGHT.get_or_init(|| Right::read(FieldPath::parse("identity.labels").expect("labels field")))
}

/// `list`: the issuing Trigger and every Trigger it holds a grant on, with
/// its own rights and where each of them comes from. No grant is needed to
/// see one's own permissions.
fn list(world: &World<'_>, operator: &str) -> Result<Outcome, TgError> {
    let me = Principal::trigger(operator);
    let mut targets = vec![operator.to_string()];
    for target in world.perms.targets_of(&me) {
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    let group = group_read_right();
    let tags = labels_read_right();
    let mut rows = Vec::new();
    let mut short = Vec::new();
    let mut labels = String::new();
    for id in targets.iter().take(MAX_LIST_ROWS) {
        let views = world.perms.list(&me, id);
        let shown = &views[..views.len().min(MAX_RIGHTS_PER_ROW)];
        let rights: Vec<Value> = shown
            .iter()
            .map(|view| {
                json!({
                    "right": right_label(view),
                    "by": view.issuer.to_string(),
                    "root": view.root,
                })
            })
            .collect();
        labels.clear();
        for (idx, view) in shown.iter().enumerate() {
            if idx > 0 {
                labels.push(',');
            }
            let _ = write!(&mut labels, "{}{}", view.level.mark(), view.right);
        }
        let ring = world.host.ring(id).map(|ring| ring.as_str());
        let status = world
            .states
            .get(id)
            .map_or("unknown", |state| state.status.as_str());
        let mut row = json!({"id": id, "ring": ring, "status": status, "rights": rights});
        if let Some(store) = world.configs.get(id) {
            let identity = &store.config().identity;
            if let Some(name) = &identity.group
                && world.perms.check(&me, id, group).is_some()
            {
                row["group"] = json!(name);
            }
            if !identity.labels.is_empty() && world.perms.check(&me, id, tags).is_some() {
                row["labels"] = json!(identity.labels);
            }
        }
        let hidden = views.len().saturating_sub(MAX_RIGHTS_PER_ROW);
        if hidden > 0 {
            row["more"] = json!(hidden);
        }
        rows.push(row);
        short.push(format!("{id} {} {status} {labels}", ring.unwrap_or("?")));
    }
    let mut receipt = json!({"triggers": rows});
    let hidden = targets.len().saturating_sub(MAX_LIST_ROWS);
    if hidden > 0 {
        receipt["more"] = json!(hidden);
    }
    Ok(Outcome::receipt(receipt, join_short(&short)))
}

/// `get Tn [path]`: configuration leaves the operator may read, and the
/// runtime state. Leaves without a covering `read` grant are left out and
/// named in `hidden`, sorted by path and cut at [`MAX_HIDDEN_PATHS`], so
/// that the list says nothing about how many leaves there are or in which
/// order the tree holds them.
///
/// Authority comes first: without a `read` grant the answer is the same
/// whether the Trigger exists or not.
fn get(
    world: &World<'_>,
    operator: &str,
    target: &str,
    path: Option<&FieldPath>,
) -> Result<Outcome, TgError> {
    let me = Principal::trigger(operator);
    let views = world.perms.list(&me, target);
    if !views
        .iter()
        .any(|view| view.level == Level::Use && view.right.verb == Verb::Read)
    {
        return Err(permission(format!("{operator} cannot read {target}")));
    }
    exists(world, target)?;
    let store = world
        .configs
        .get(target)
        .ok_or_else(|| not_found(format!("unknown Trigger {target}")))?;

    let mut visible = Vec::new();
    let mut hidden = Vec::new();
    for (leaf, value) in leaves_of(&store.config().to_value()) {
        if path.is_some_and(|prefix| !prefix.covers(&leaf)) {
            continue;
        }
        if world.perms.check(&me, target, &Right::read(leaf.clone())).is_some() {
            visible.push((leaf, value));
        } else {
            hidden.push(leaf.to_string());
        }
    }
    if visible.is_empty() {
        let what = path.map_or_else(|| target.to_string(), FieldPath::to_string);
        return Err(permission(format!("{operator} cannot read `{what}`")));
    }

    let mut receipt = json!({
        "id": target,
        "version": store.version().get(),
        "config": nest(visible),
    });
    if let Some(parts) = world.states.get(target)
        && let Ok(state) = serde_json::to_value(TriggerState::new(parts.clone()))
    {
        receipt["state"] = state;
    }
    hidden.sort();
    receipt["hidden"] = json!(hidden.iter().take(MAX_HIDDEN_PATHS).collect::<Vec<_>>());
    let status = world
        .states
        .get(target)
        .map_or("unknown", |state| state.status.as_str());
    Ok(Outcome::receipt(
        receipt,
        format!("ok {target} {} {status}", store.version()),
    ))
}

/// Build a nested JSON tree from visible leaves.
fn nest(leaves: Vec<(FieldPath, Value)>) -> Value {
    let mut root = Value::Object(Map::new());
    for (path, value) in leaves {
        let segments = path.segments();
        let Some((last, parents)) = segments.split_last() else {
            continue;
        };
        let mut current = &mut root;
        for (position, segment) in parents.iter().enumerate() {
            // A missing node takes the shape of the step that leads into it.
            let is_list = matches!(parents.get(position + 1), Some(Segment::Index(_)));
            current = match segment {
                Segment::Name(name) => current
                    .as_object_mut()
                    .expect("tree node is an object")
                    .entry(name.clone())
                    .or_insert_with(|| {
                        if is_list {
                            Value::Array(Vec::new())
                        } else {
                            Value::Object(Map::new())
                        }
                    }),
                Segment::Index(Index::At(index)) => {
                    let items = current.as_array_mut().expect("tree node is an array");
                    let index = usize::try_from(*index).unwrap_or(usize::MAX);
                    while items.len() <= index {
                        items.push(Value::Object(Map::new()));
                    }
                    &mut items[index]
                }
                Segment::Index(Index::Any) => unreachable!("leaves carry concrete indices"),
            };
        }
        match last {
            Segment::Name(name) => {
                current
                    .as_object_mut()
                    .expect("tree node is an object")
                    .insert(name.clone(), value);
            }
            Segment::Index(Index::At(index)) => {
                let items = current.as_array_mut().expect("tree node is an array");
                let index = usize::try_from(*index).unwrap_or(usize::MAX);
                while items.len() <= index {
                    items.push(Value::Object(Map::new()));
                }
                items[index] = value;
            }
            Segment::Index(Index::Any) => unreachable!("leaves carry concrete indices"),
        }
    }
    root
}

fn is_field_name(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn remove_indices(path: &FieldPath, map: &Map<String, Value>) -> Result<Vec<u64>, TgError> {
    if map.len() != 1 {
        return Err(invalid(format!("`{path}`: $remove must be the only key")));
    }
    let Some(items) = map["$remove"].as_array() else {
        return Err(invalid(format!("`{path}`: $remove takes indices")));
    };
    let mut indices = Vec::new();
    for item in items {
        let Some(index) = item.as_u64() else {
            return Err(invalid(format!("`{path}`: $remove takes indices")));
        };
        if indices.contains(&index) {
            return Err(invalid(format!("`{path}`: duplicate index {index}")));
        }
        indices.push(index);
    }
    Ok(indices)
}

/// The leaf types a delta addresses with `{"$remove": [..]}`.
fn is_list(ty: FieldType) -> bool {
    matches!(ty, FieldType::NameList | FieldType::IntPair | FieldType::Edits)
}

/// Every registry leaf under a node, re-based on the node's own segments so
/// that an element keeps its concrete index.
fn registry_leaves(prefix: &FieldPath) -> Vec<FieldPath> {
    leaf_paths_under(prefix)
        .map(|(spec_path, _)| {
            let mut segments = prefix.segments().to_vec();
            segments.extend_from_slice(&spec_path.segments()[prefix.len()..]);
            FieldPath::from_segments(segments)
        })
        .collect()
}

/// The outermost node on the way to a leaf that the base does not have.
/// `delta::apply_patch` materializes such a node with its registry defaults
/// and reports its other leaves as changed, so they are written too.
fn first_absent_ancestor(original: &Value, path: &FieldPath) -> Option<FieldPath> {
    let segments = path.segments();
    (1..segments.len())
        .map(|k| FieldPath::from_segments(segments[..k].to_vec()))
        .find(|prefix| prefix.get(original).is_none_or(Value::is_null))
}

/// Every leaf a delta writes against `base`, in document order.
///
/// This is what `delta::apply_patch` resolves and then touches: the leaves
/// the patch names, the other leaves of an optional object it materializes,
/// every leaf of an array element it appends, of an object it clears and of
/// an element it removes. Write permission is checked against this set
/// before a patch is evaluated, so an unauthorized caller learns nothing
/// about the configuration.
pub fn named_leaves(base: &TriggerConfig, patch: &Value) -> Result<Vec<FieldPath>, TgError> {
    let original = base.patch_base(patch);
    let mut out = Vec::new();
    named_leaves_under(&original, &FieldPath::root(), patch, &mut out)?;
    if out.len() > 1 {
        let mut seen = std::collections::HashSet::with_capacity(out.len());
        out.retain(|leaf| seen.insert(leaf.clone()));
    }
    Ok(out)
}

fn named_leaves_under(
    original: &Value,
    prefix: &FieldPath,
    value: &Value,
    out: &mut Vec<FieldPath>,
) -> Result<(), TgError> {
    let Some(map) = value.as_object() else {
        return Err(invalid(format!("`{prefix}` needs an object")));
    };
    for (key, child) in map {
        let path = prefix.join_name(key);
        if !is_field_name(key) {
            return Err(err(ErrorCode::UnknownField, format!("unknown field `{path}`")));
        }
        match classify(&path) {
            NodeKind::Unknown => {
                return Err(err(ErrorCode::UnknownField, format!("unknown field `{path}`")));
            }
            NodeKind::Struct => match child {
                Value::Object(_) => named_leaves_under(original, &path, child, out)?,
                Value::Null if is_optional_node(&path) => out.extend(registry_leaves(&path)),
                Value::Null => return Err(invalid(format!("`{path}` is not optional"))),
                _ => return Err(invalid(format!("`{path}` needs an object"))),
            },
            NodeKind::StructList => match child {
                Value::Array(items) => {
                    for (index, item) in items.iter().enumerate() {
                        let element = path.join_index(index as u64);
                        // An element past the end is appended whole: every
                        // leaf of it is written, the unnamed ones with their
                        // defaults.
                        if element.get(original).is_none() {
                            out.extend(registry_leaves(&element));
                        }
                        match item {
                            Value::Object(_) => named_leaves_under(original, &element, item, out)?,
                            _ => return Err(invalid(format!("`{element}` needs an object"))),
                        }
                    }
                }
                Value::Object(map) if map.contains_key("$remove") => {
                    for index in remove_indices(&path, map)? {
                        out.extend(registry_leaves(&path.join_index(index)));
                    }
                }
                Value::Null => return Err(invalid(format!("`{path}` is not optional"))),
                _ => return Err(invalid(format!("`{path}` needs an array"))),
            },
            NodeKind::Leaf(spec) => match child {
                Value::Null if !spec.optional() => {
                    return Err(invalid(format!("`{path}` is not optional")));
                }
                Value::Object(map) if is_list(spec.ty) && map.contains_key("$remove") => {
                    remove_indices(&path, map)?;
                    out.push(path);
                }
                _ => {
                    out.push(path.clone());
                    if let Some(node) = first_absent_ancestor(original, &path) {
                        out.extend(registry_leaves(&node));
                    }
                }
            },
        }
    }
    Ok(())
}

/// The leaves a patch names against the target's configuration, or the defaults.
fn named_leaves_for(world: &World<'_>, target: &str, rest: &Value) -> Result<Vec<FieldPath>, TgError> {
    let fallback = TriggerConfig::default();
    let base = world.configs.get(target).map_or(&fallback, |store| store.config().as_ref());
    named_leaves(base, rest)
}

/// Take the optimistic concurrency condition out of a patch.
fn split_version<'a>(patch: &'a Value) -> Result<(Option<ConfigVersion>, Cow<'a, Value>), TgError> {
    let Some(map) = patch.as_object() else {
        return Err(invalid("the patch must be a JSON object"));
    };
    let Some(raw_version) = map.get("v") else {
        return Ok((None, Cow::Borrowed(patch)));
    };
    let expected = match raw_version {
        Value::Number(number) => number
            .as_u64()
            .and_then(ConfigVersion::new)
            .ok_or_else(|| invalid("\"v\" is a positive integer"))?,
        _ => return Err(invalid("\"v\" is a positive integer")),
    };
    let mut rest = map.clone();
    rest.remove("v");
    Ok((Some(expected), Cow::Owned(Value::Object(rest))))
}

/// Refuse a patch whose `"v"` does not match the target's version.
fn check_expected(target: &str, expected: Option<ConfigVersion>, version: ConfigVersion) -> Result<(), TgError> {
    if let Some(expected) = expected.filter(|expected| *expected != version) {
        let message = format!("expected {expected}, {target} is at {version}");
        return Err(err(ErrorCode::VersionConflict, message));
    }
    Ok(())
}

fn lifecycle_enabled() -> &'static FieldPath {
    static PATH: OnceLock<FieldPath> = OnceLock::new();
    PATH.get_or_init(|| FieldPath::parse("lifecycle.enabled").expect("registry path is canonical"))
}

fn limits_path() -> &'static FieldPath {
    static PATH: OnceLock<FieldPath> = OnceLock::new();
    PATH.get_or_init(|| FieldPath::parse("limits").expect("registry path is canonical"))
}

/// `set Tn {json}` and `extend Tn {json}`.
///
/// Every leaf the patch names needs a covering `write` grant; one leaf
/// without it refuses the whole patch. The patch is then applied atomically
/// by the versioned store, which enforces `"v"`. A patch that changes a
/// budget-relevant field, and every `extend`, has to pass admission first.
fn edit(
    world: &mut World<'_>,
    operator: &str,
    target: &str,
    patch: &Value,
    extend: bool,
) -> Result<Outcome, TgError> {
    let (expected, rest) = split_version(patch)?;
    // Naming reads the base. An unknown target is named against the
    // defaults, so that a caller without a grant gets the same answer as
    // for a Trigger that exists.
    let named = named_leaves_for(world, target, &rest)?;
    if extend {
        let limits = limits_path();
        if let Some(leaf) = named.iter().find(|leaf| !limits.covers(leaf)) {
            return Err(invalid(format!("extend only changes limits, not `{leaf}`")));
        }
    }
    for leaf in &named {
        need(world, operator, target, &Right::write(leaf.clone()))?;
    }

    let now = world.now_us;
    let store = world
        .configs
        .get_mut(target)
        .ok_or_else(|| not_found(format!("unknown Trigger {target}")))?;
    check_expected(target, expected, store.version())?;
    let re_admit = extend
        || named
            .iter()
            .any(|leaf| lookup(leaf).is_some_and(|spec| spec.budget == BudgetImpact::ReAdmit));
    if re_admit {
        let (preview, changes) = apply_delta(store.config(), &rest).map_err(reject_error)?;
        if (extend || changes.iter().any(FieldChange::changed)) && !world.host.admits(&preview) {
            return Err(err(ErrorCode::Budget, "admission refused the new limits"));
        }
    }

    let (snapshot, event) = store
        .apply(patch, now, actor(operator))
        .map_err(edit_error)?;

    let mut effects = Vec::new();
    if re_admit && event.changed() {
        effects.push(Effect::ReAdmit { target: target.to_string() });
    }
    let enabled = lifecycle_enabled();
    if let Some(change) = event.changes.iter().find(|change| &change.path == enabled) {
        match (&change.before, change.after.as_bool()) {
            (Some(Value::Bool(true)), Some(false)) => {
                effects.push(Effect::Pause { target: target.to_string() });
            }
            (Some(Value::Bool(false)), Some(true)) => {
                effects.push(Effect::Resume { target: target.to_string() });
            }
            _ => {}
        }
    }
    if let Some(state) = world.states.get_mut(target) {
        state.version = snapshot.version;
        state.updated_at_us = now;
    }

    let changed: Vec<String> = event
        .changes
        .iter()
        .filter(|change| change.changed())
        .map(|change| change.path.to_string())
        .collect();
    let receipt = json!({
        "ok": true,
        "id": target,
        "version": snapshot.version.get(),
        "changed": changed,
    });
    let mut outcome = Outcome::receipt(receipt, format!("ok {target} {}", snapshot.version));
    outcome.effects = effects;
    outcome.events.push(event);
    Ok(outcome)
}

/// Snapshot only members whose group the caller can read. Stage all
/// updates before publishing any versions, even for direct reducer users.
fn set_group_enabled(
    world: &mut World<'_>, operator: &str, name: &str, enabled: bool,
) -> Result<Outcome, TgError> {
    let holder = Principal::trigger(operator);
    let read = group_read_right();
    let ring = world.host.ring(operator).ok_or_else(|| permission("management denied"))?;
    let mut configs = BTreeMap::new();
    let mut states = BTreeMap::new();
    for (id, store) in world.configs.iter() {
        if store.config().identity.group.as_deref() != Some(name)
            || world.perms.check(&holder, id, read).is_none()
        {
            continue;
        }
        let state = world.states.get(id);
        if state.is_some_and(|s| matches!(s.status, Status::Expired | Status::Exhausted | Status::Revoked)) {
            continue;
        }
        if !scope_allows(store.config(), operator, ring) {
            return Err(permission("management denied"));
        }
        configs.insert(id.clone(), store.clone());
        if let Some(state) = state {
            states.insert(id.clone(), state.clone());
        }
    }
    if configs.is_empty() {
        return Err(permission("management denied"));
    }
    let members: Vec<_> = configs.keys().cloned().collect();
    let mut staged = World {
        configs: &mut configs, states: &mut states, perms: world.perms,
        host: world.host, now_us: world.now_us,
    };
    let mut result = Outcome::receipt(json!({"ok":true,"members":members.len()}), "ok");
    for id in &members {
        let update = set_enabled(&mut staged, operator, id, enabled)?;
        result.events.extend(update.events);
        result.effects.extend(update.effects);
    }
    result.receipt.json["changed"] = json!(result.events.len());
    world.configs.extend(configs);
    world.states.extend(states);
    Ok(result)
}

/// `pause Tn` and `resume Tn`: one verb per direction.
fn set_enabled(
    world: &mut World<'_>,
    operator: &str,
    target: &str,
    enabled: bool,
) -> Result<Outcome, TgError> {
    if let Some(name) = target.strip_prefix("group:") {
        return set_group_enabled(world, operator, name, enabled);
    }
    let verb = if enabled { Verb::Resume } else { Verb::Pause };
    need(world, operator, target, &Right::whole(verb))?;
    exists(world, target)?;
    let now = world.now_us;
    let store = world
        .configs
        .get_mut(target)
        .ok_or_else(|| not_found(format!("unknown Trigger {target}")))?;
    if store.config().lifecycle.enabled == enabled {
        return Ok(Outcome::receipt(
            json!({"ok": true, "id": target, "changed": false}),
            "ok unchanged",
        ));
    }
    let before = store.snapshot();
    let (after, _) = store
        .apply(&json!({"lifecycle": {"enabled": enabled}}), now, actor(operator))
        .map_err(edit_error)?;
    let event = if enabled {
        ConfigEvent::resumed(&before, &after)
    } else {
        ConfigEvent::paused(&before, &after)
    }
    .map_err(|_| invalid("the lifecycle flag did not flip"))?;

    if let Some(state) = world.states.get_mut(target) {
        state.version = after.version;
        state.updated_at_us = now;
        if enabled && state.status == Status::Paused {
            state.status = Status::Running;
        } else if !enabled && state.status == Status::Running {
            state.status = Status::Paused;
        }
    }

    let mut outcome = Outcome::receipt(
        json!({"ok": true, "id": target, "version": after.version.get(), "changed": true}),
        format!("ok {target} {}", after.version),
    );
    outcome.effects.push(if enabled {
        Effect::Resume { target: target.to_string() }
    } else {
        Effect::Pause { target: target.to_string() }
    });
    outcome.events.push(event);
    Ok(outcome)
}

/// `stop Tn [fire|all]`.
///
/// `fire` produces the revocation of the fire bit and marks the instance
/// revoked. It does not touch the permission store: the contract's `fire`
/// verb and the kernel's permission bits are two models, and the executor
/// goes by the effect and the state, never by the stored grant.
fn stop(
    world: &mut World<'_>,
    operator: &str,
    target: &str,
    scope: StopScope,
) -> Result<Outcome, TgError> {
    if scope == StopScope::All {
        return destroy(world, operator, target, false);
    }
    need(world, operator, target, &Right::whole(Verb::Stop))?;
    let (now, snapshot) = target_snapshot(world, target)?;
    let event = ConfigEvent::revoked(&snapshot, now, actor(operator), Some("fire".to_string()));
    if let Some(state) = world.states.get_mut(target) {
        state.status = Status::Revoked;
        state.updated_at_us = now;
    }
    let mut outcome = Outcome::receipt(json!({"ok": true, "id": target, "scope": "fire"}), "ok");
    outcome.effects.push(Effect::Revoke {
        target: target.to_string(),
        bits: Bits::Verbs(vec![Verb::Fire]),
    });
    outcome.events.push(event);
    Ok(outcome)
}

/// `stop Tn all` and `delete Tn`: take every permission bit, retire the
/// generation and invalidate every grant it holds or is the target of.
fn destroy(
    world: &mut World<'_>,
    operator: &str,
    target: &str,
    delete: bool,
) -> Result<Outcome, TgError> {
    let verb = if delete { Verb::Delete } else { Verb::Stop };
    need(world, operator, target, &Right::whole(verb))?;
    let (now, snapshot) = target_snapshot(world, target)?;
    let event = if delete {
        ConfigEvent::deleted(&snapshot, now, actor(operator), None)
    } else {
        ConfigEvent::stopped(&snapshot, now, actor(operator), Some("all".to_string()))
    };
    let revoked = world.perms.revoke_all_for(target);
    world.configs.remove(target);
    world.states.remove(target);

    let scope = if delete { "delete" } else { "all" };
    let mut outcome = Outcome::receipt(json!({"ok": true, "id": target, "scope": scope}), "ok");
    outcome.effects.push(Effect::Revoke {
        target: target.to_string(),
        bits: Bits::All,
    });
    outcome.effects.push(Effect::Retire { target: target.to_string() });
    outcome.events.push(event);
    outcome.grants = revoked.into_iter().map(GrantChange::Revoked).collect();
    Ok(outcome)
}

/// `revoke <Tn> <caps>`: take the named kernel capability bits away from an
/// instance and keep every other bit, its configuration and its grants.
///
/// The caller needs a `use` grant on the target for every capability it names;
/// one missing grant refuses the whole command, and nothing is taken away.
/// The permission store is not touched: host roots stay where they are. The
/// instance keeps running; only `stop` ends it.
///
/// Whether the instance is one the kernel ends when its RUN bit goes is the
/// kernel's own state, not something this configuration says: a replacement of
/// `target.kind` may be parked while the slot still runs the old target. The
/// executor decides that before it carries the effect out, and turns such a
/// revocation into `stop <Tn> all` with the authority of `stop`.
fn revoke_caps(
    world: &mut World<'_>,
    operator: &str,
    target: &str,
    caps: &[Verb],
) -> Result<Outcome, TgError> {
    if caps.is_empty() {
        return Err(invalid("no capability is named"));
    }
    // Authority first, every capability or none, before anything is looked at.
    for cap in caps {
        need(world, operator, target, &Right::whole(*cap))?;
    }
    require_ring_management(world, operator, target)?;
    let (now, snapshot) = target_snapshot(world, target)?;
    let names: Vec<&str> = caps.iter().map(|cap| cap.as_str()).collect();
    let event = ConfigEvent::revoked(&snapshot, now, actor(operator), Some(names.join(",")));
    let mut outcome = Outcome::receipt(
        json!({"ok": true, "id": target, "revoked": names}),
        "ok",
    );
    outcome.effects.push(Effect::Revoke {
        target: target.to_string(),
        bits: Bits::Verbs(caps.to_vec()),
    });
    outcome.events.push(event);
    Ok(outcome)
}

/// The id of the next generation of an instance: `T2` becomes `T2.2`, `T2.2`
/// becomes `T2.3`.
fn next_generation(old: &str) -> Option<String> {
    let (number, generation) = old.split_once('.').unwrap_or((old, "1"));
    let generation = generation.parse::<u64>().ok()?.checked_add(1)?;
    Some(format!("{number}.{generation}"))
}

/// The identity fields only `reincarnate` may give.
fn identity_fields() -> &'static [FieldPath; 3] {
    static FIELDS: OnceLock<[FieldPath; 3]> = OnceLock::new();
    FIELDS.get_or_init(|| {
        ["identity.ring", "identity.owner", "identity.scope"]
            .map(|path| FieldPath::parse(path).expect("registry path is canonical"))
    })
}

/// `reincarnate Tn {json}`: a new generation of Tn; the old one retires.
///
/// The caller needs `reincarnate` on Tn, and its Ring must be able to manage
/// Tn's. The delta is applied to Tn's current configuration under the
/// creation rules, so this is the only command that may give `identity.ring`
/// and `identity.scope`; every other leaf it writes needs a `write` grant as
/// in `set`. As for `new` and `copy`, the caller owns what it creates: the
/// patch may name `identity.owner` only with the caller's own id. The new
/// Ring may not be higher than the caller's. The host allocates the id,
/// `T<n>.<g+1>`, and admission decides whether the generation may exist at
/// all: a new generation starts with its full budget.
///
/// Nothing is inherited: every grant that mentions the old instance dies
/// with it. The new instance gets the base rights on itself, and its creator
/// the `use` rights it held on the old instance, capability verbs excluded;
/// those are host roots, because the grants they mirror are gone. Every
/// check runs before anything changes; a refusal leaves the old instance
/// exactly as it was.
fn reincarnate(
    world: &mut World<'_>,
    operator: &str,
    target: &str,
    patch: &Value,
) -> Result<Outcome, TgError> {
    // Authority first: without the right the answer is the same whether
    // Tn exists or not.
    need(world, operator, target, &Right::whole(Verb::Reincarnate))?;
    let (expected, rest) = split_version(patch)?;
    let named = named_leaves_for(world, target, &rest)?;
    let identity = identity_fields();
    for leaf in &named {
        if identity.contains(leaf) {
            continue;
        }
        need(world, operator, target, &Right::write(leaf.clone()))?;
    }
    exists(world, target)?;
    require_ring_management(world, operator, target)?;
    // The guard only decides; `may_create` below needs the caller's Ring.
    let operator_ring = world
        .host
        .ring(operator)
        .ok_or_else(|| not_found(format!("unknown Trigger {operator}")))?;

    let now = world.now_us;
    let store = world
        .configs
        .get(target)
        .ok_or_else(|| not_found(format!("unknown Trigger {target}")))?;
    check_expected(target, expected, store.version())?;
    let (mut config, _) =
        apply_patch(store.config(), &rest, PatchMode::Create).map_err(reject_error)?;
    if !may_create(operator_ring, config.identity.ring) {
        return Err(permission(format!(
            "a {operator_ring} Trigger cannot raise an instance to {}",
            config.identity.ring
        )));
    }
    if patch.pointer("/identity/owner").is_some() && config.identity.owner != operator {
        return Err(permission("identity.owner is the creating Trigger"));
    }
    config.identity.owner = operator.to_string();
    // A generation is a new instance: it passes admission like any other.
    if !world.host.admits(&config) {
        return Err(err(ErrorCode::Budget, "admission refused the new generation"));
    }

    let allocated = world
        .host
        .allocate_generation(target)
        .ok_or_else(|| err(ErrorCode::Budget, "no free slot for the next generation"))?;
    let id = trigger_id(&allocated).map_err(|_| invalid("the allocated id is not a Trigger id"))?;
    if next_generation(target).as_deref() != Some(id.as_str()) {
        return Err(invalid("the allocated id is not the next generation"));
    }
    if world.configs.contains_key(&id) || world.perms.has_target(&id) {
        return Err(invalid(format!("{id} is already in use")));
    }
    config.identity.id = id.clone();

    let old_snapshot = store.snapshot();
    let me = Principal::trigger(operator);
    let child = Principal::trigger(&id);
    let mut seeds: Vec<Seed> = BASE_SELF_RIGHTS
        .iter()
        .map(|verb| Seed::Root {
            holder: child.clone(),
            target: id.clone(),
            right: Right::whole(*verb),
            level: Level::Use,
        })
        .collect();
    seeds.extend(
        world
            .perms
            .list(&me, target)
            .into_iter()
            .filter(|view| view.level == Level::Use && !view.right.verb.is_capability())
            .take(MAX_MIRRORED_GRANTS)
            .map(|view| Seed::Root {
                holder: me.clone(),
                target: id.clone(),
                right: view.right,
                level: Level::Use,
            }),
    );
    let (new_store, snapshot, created) = ConfigStore::create(config, now, actor(operator))
        .map_err(|violations| violations_error(&violations))?;
    let new_config = snapshot.config.clone();
    let ring = new_config.identity.ring;
    // One batch: either every grant is written or none is.
    let issued = world.perms.grant_batch(seeds, now).map_err(denied_error)?;

    // Nothing above changed the world; from here on the command is done.
    world.configs.remove(target);
    world.states.remove(target);
    world.configs.insert(id.clone(), new_store);
    world
        .states
        .insert(id.clone(), initial_state(&new_config, now, &id));
    let revoked = world.perms.revoke_all_for(target);

    let mut outcome = Outcome::receipt(
        json!({
            "ok": true,
            "id": id,
            "old": target,
            "ring": ring.as_str(),
            "version": snapshot.version.get(),
        }),
        format!("ok {id}"),
    );
    outcome.effects.push(Effect::Reincarnate {
        old: target.to_string(),
        config: new_config,
        ring,
    });
    outcome.effects.push(Effect::Retire { target: target.to_string() });
    outcome.events.push(created);
    outcome.events.push(ConfigEvent::deleted(
        &old_snapshot,
        now,
        actor(operator),
        Some(format!("reincarnated as {id}")),
    ));
    for grant in issued {
        outcome
            .grants
            .push(GrantChange::Issued(world.perms.view(grant).expect("the grant was just issued")));
    }
    outcome.grants.extend(revoked.into_iter().map(GrantChange::Revoked));
    Ok(outcome)
}

/// `new <anchor> {json}`: needs `new` on the anchor's Trigger, which is the
/// issuing Trigger itself for `base`, `self` and `C<id>`; `self` also needs
/// `commit`.
fn new(
    world: &mut World<'_>,
    operator: &str,
    anchor: &Anchor,
    patch: &Value,
) -> Result<Outcome, TgError> {
    let anchor_trigger = match anchor {
        Anchor::Trigger(id) => id.clone(),
        _ => operator.to_string(),
    };
    // Authority first: without `new` on the anchor the answer is the same
    // whether the anchor exists or not.
    need(world, operator, &anchor_trigger, &Right::whole(Verb::New))?;
    if let Anchor::Trigger(id) = anchor {
        exists(world, id)?;
    }
    if matches!(anchor, Anchor::SelfAnchor) {
        need(world, operator, operator, &Right::whole(Verb::Commit))?;
    }
    let limits = world
        .configs
        .get(&anchor_trigger)
        .ok_or_else(|| not_found(format!("unknown Trigger {anchor_trigger}")))?
        .config()
        .limits
        .clone();
    let anchor_text = world
        .host
        .resolve_anchor(anchor, operator)
        .ok_or_else(|| not_found("the anchor cannot be used here"))?;
    let mut template = TriggerConfig { limits, ..TriggerConfig::default() };
    template.context.anchor = anchor_text;
    template.identity.owner = operator.to_string();
    spawn(
        world,
        operator,
        template,
        Some(patch),
        matches!(anchor, Anchor::SelfAnchor),
        &anchor_trigger,
    )
}

/// Build the effective child a sleep command would create, without touching
/// the world. Shared by the reducer and `Harness::prepare` so authorization,
/// admission and prefix checks see exactly the same candidate.
///
/// `new self` gives the child a fresh default configuration anchored at
/// `self`, carrying only the source's limit policy; sleep additionally makes
/// the wake source an absolute one-shot at `floor(now_ms)+delay`, forces
/// `max_fires=1`, and drops the source's budget class/raise (the child is a
/// fresh shared model Trigger, never a second voice/burst owner). A JSON
/// patch may change the rest; it cannot loosen the source lifetime.
pub(crate) fn sleep_candidate(
    source: &TriggerConfig,
    operator: &str,
    now_us: u64,
    delay_ms: u64,
    patch: Option<&Value>,
) -> Result<(TriggerConfig, Value, TriggerConfig), TgError> {
    if source.target.kind != super::config::TargetKind::Llm {
        return Err(invalid("sleep is only available to a model Trigger"));
    }
    let mut limits = source.limits.clone();
    limits.budget = Default::default();
    // A sleeping child wakes to continue the same task: it keeps the source's
    // model/input/output/capture/lifecycle configuration, but is a fresh
    // generation-style identity (free id, default Ring/scope/owner), a fresh
    // one-shot source, `self` anchor, and only the source's scalar limits
    // (never its voice/burst class or raise). The optional JSON patch can
    // tighten/change the rest through the ordinary new-self patch path.
    let mut template = source.clone();
    template.identity = Default::default();
    template.source = Default::default();
    template.limits = limits;
    template.context.anchor = "self".to_owned();
    template.identity.owner = operator.to_owned();
    let at_ms = now_us / 1000 + delay_ms;
    let mut map = match patch {
        None => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err(invalid("the sleep patch must be a JSON object")),
    };
    map.insert("source".into(), json!({"kind": "once", "at_ms": at_ms}));
    match map.get_mut("context") {
        Some(Value::Object(context)) => {
            context.insert("anchor".into(), json!("self"));
        }
        Some(_) => return Err(invalid("context must be an object")),
        None => {
            let mut context = Map::new();
            context.insert("anchor".into(), json!("self"));
            map.insert("context".into(), Value::Object(context));
        }
    }
    match map.get_mut("limits") {
        Some(Value::Object(limits)) => {
            limits.insert("max_fires".into(), json!(1));
        }
        Some(_) => return Err(invalid("limits must be an object")),
        None => {
            let mut limits = Map::new();
            limits.insert("max_fires".into(), json!(1));
            map.insert("limits".into(), Value::Object(limits));
        }
    }
    let forced = Value::Object(map);
    let candidate = apply_patch(&template, &forced, PatchMode::Create)
        .map_err(reject_error)?
        .0;
    if candidate.target.kind != super::config::TargetKind::Llm {
        return Err(invalid("sleep only creates a model Trigger"));
    }
    if let Some(source_expiry) = source.limits.expires_at_us
        && candidate.limits.expires_at_us.is_none_or(|expiry| expiry > source_expiry)
    {
        return Err(invalid("sleep may only tighten the source lifetime"));
    }
    Ok((template, forced, candidate))
}

/// `sleep <delay_ms> [json]`: one-shot child at `now_ms + delay`, then stop the
/// source's fire. The child is a deferred `new self` child: it activates only
/// when this round commits with COMMIT (and its own sleep self-stop is the
/// sole reason FIRE was withdrawn), and its reservation is retired on failure,
/// cancellation, stream loss or revocation. The source keeps its generation
/// record and all other rights; it simply no longer fires and gets no Grace.
fn sleep(
    world: &mut World<'_>,
    operator: &str,
    delay_ms: u64,
    patch: Option<&Value>,
) -> Result<Outcome, TgError> {
    let source = world
        .configs
        .get(operator)
        .ok_or_else(|| not_found(format!("unknown Trigger {operator}")))?
        .config()
        .clone();
    if source.target.kind != super::config::TargetKind::Llm {
        return Err(invalid("sleep is only available to a model Trigger"));
    }
    if !source.lifecycle.enabled {
        return Err(invalid("a disabled Trigger cannot sleep"));
    }
    let status = world
        .states
        .get(operator)
        .map(|state| state.status)
        .unwrap_or(Status::Revoked);
    if status != Status::Running {
        return Err(invalid("a stopped, expired, paused or revoked Trigger cannot sleep"));
    }
    // Sleep is `new self` plus `stop fire`: check both authorities before any
    // mutation so a refusal leaves the source and its round untouched.
    need(world, operator, operator, &Right::whole(Verb::New))?;
    need(world, operator, operator, &Right::whole(Verb::Commit))?;
    need(world, operator, operator, &Right::whole(Verb::Stop))?;
    let (template, forced, _) = sleep_candidate(&source, operator, world.now_us, delay_ms, patch)?;
    let at_ms = world.now_us / 1000 + delay_ms;
    let mut outcome = spawn(world, operator, template, Some(&forced), true, operator)?;
    let stopped = stop(world, operator, operator, StopScope::Fire)?;
    outcome.effects.extend(stopped.effects);
    outcome.events.extend(stopped.events);
    if let Some(id) = outcome.receipt.json["id"].as_str() {
        outcome.receipt.short = format!("ok {id} deferred at {at_ms}");
    }
    outcome.receipt.json["at_ms"] = json!(at_ms);
    Ok(outcome)
}

/// `copy Tn [{json}]`: needs `read`, `new` and `copy` on the source.
fn copy(
    world: &mut World<'_>,
    operator: &str,
    target: &str,
    patch: Option<&Value>,
) -> Result<Outcome, TgError> {
    need(world, operator, target, &Right::whole(Verb::Read))?;
    need(world, operator, target, &Right::whole(Verb::New))?;
    need(world, operator, target, &Right::whole(Verb::Copy))?;
    exists(world, target)?;
    let template = (**world
        .configs
        .get(target)
        .ok_or_else(|| not_found(format!("unknown Trigger {target}")))?
        .config())
    .clone();
    spawn(world, operator, template, patch, false, target)
}

fn initial_state(config: &TriggerConfig, now_us: u64, id: &str) -> StateParts {
    let generation = id
        .split_once('.')
        .and_then(|(_, generation)| generation.parse::<u64>().ok())
        .unwrap_or(1);
    StateParts {
        status: Status::Running,
        fires: 0,
        remaining_fires: config.limits.max_fires.map(u64::from),
        last_fire_us: None,
        next_due_us: None,
        inflight: 0,
        created_at_us: now_us,
        updated_at_us: now_us,
        version: ConfigVersion::FIRST,
        generation,
        last_error: None,
    }
}

/// Create the instance a `new` or `copy` command describes.
///
/// The caller is the owner. The instance keeps the limits of the anchor
/// Trigger (`new`) or the whole configuration of the source (`copy`); it
/// never inherits grants, in-flight rounds or consumed rounds. It starts
/// with the base rights on itself, and its creator gets the `use` rights it
/// holds on `mirror_from`, capability verbs excluded. Those are issued by
/// the host, but each one derives from the grant on `mirror_from`: it may
/// not exceed it and it dies with it.
fn spawn(
    world: &mut World<'_>,
    operator: &str,
    mut template: TriggerConfig,
    patch: Option<&Value>,
    deferred: bool,
    mirror_from: &str,
) -> Result<Outcome, TgError> {
    if let Some(patch) = patch {
        template = apply_patch(&template, patch, PatchMode::Create)
            .map_err(reject_error)?
            .0;
    }
    if patch.is_some_and(|patch| patch.pointer("/identity/owner").is_some())
        && template.identity.owner != operator
    {
        return Err(permission("identity.owner is the creating Trigger"));
    }
    template.identity.owner = operator.to_string();

    let operator_ring = world
        .host
        .ring(operator)
        .ok_or_else(|| not_found(format!("unknown Trigger {operator}")))?;
    if !may_create(operator_ring, template.identity.ring) {
        return Err(permission(format!(
            "a {operator_ring} Trigger cannot create a {} instance",
            template.identity.ring
        )));
    }

    let anchor = Anchor::parse(&template.context.anchor)
        .ok_or_else(|| invalid("context.anchor is not an anchor"))?;
    if let Anchor::Trigger(id) = &anchor {
        need(world, operator, id, &Right::whole(Verb::New))?;
        exists(world, id)?;
    }
    template.context.anchor = world
        .host
        .resolve_anchor(&anchor, operator)
        .ok_or_else(|| not_found("the anchor cannot be used here"))?;

    validate(&template).map_err(|violations| violations_error(&violations))?;
    if !world.host.admits(&template) {
        return Err(err(ErrorCode::Budget, "admission refused the instance"));
    }
    let id = world
        .host
        .allocate_id()
        .ok_or_else(|| err(ErrorCode::Budget, "no free slot"))?;
    let id = trigger_id(&id).map_err(|_| invalid("the allocated id is not a Trigger id"))?;
    if world.configs.contains_key(&id) || world.perms.has_target(&id) {
        return Err(invalid(format!("{id} is already in use")));
    }
    template.identity.id = id.clone();

    let now = world.now_us;
    let (store, snapshot, event) = ConfigStore::create(template, now, actor(operator))
        .map_err(|violations| violations_error(&violations))?;
    let config = snapshot.config.clone();

    let me = Principal::trigger(operator);
    let child = Principal::trigger(&id);
    let mut seeds: Vec<Seed> = BASE_SELF_RIGHTS
        .iter()
        .map(|verb| Seed::Root {
            holder: child.clone(),
            target: id.clone(),
            right: Right::whole(*verb),
            level: Level::Use,
        })
        .collect();
    seeds.extend(
        world
            .perms
            .list(&me, mirror_from)
            .into_iter()
            .filter(|view| view.level == Level::Use && !view.right.verb.is_capability())
            .take(MAX_MIRRORED_GRANTS)
            .map(|view| Seed::Derived {
                holder: me.clone(),
                target: id.clone(),
                right: view.right,
                level: Level::Use,
                upstream: view.id,
            }),
    );
    // One batch: either every grant is written or none is, and nothing is
    // registered until they are.
    let issued = world.perms.grant_batch(seeds, now).map_err(denied_error)?;
    world.configs.insert(id.clone(), store);
    world
        .states
        .insert(id.clone(), initial_state(&config, now, &id));

    let mut outcome = Outcome::receipt(
        json!({
            "ok": true,
            "id": id,
            "kind": config.target.kind.as_str(),
            "ring": config.identity.ring.as_str(),
            "deferred": deferred,
        }),
        if deferred {
            format!("ok {id} deferred")
        } else {
            format!("ok {id}")
        },
    );
    outcome.effects.push(Effect::Register {
        id: id.clone(),
        config,
        owner: operator.to_string(),
        deferred,
    });
    outcome.events.push(event);
    for id in issued {
        let view = world.perms.view(id).expect("the grant was just issued");
        outcome.grants.push(GrantChange::Issued(view));
    }
    Ok(outcome)
}

/// `grant <who> <Tn> <verb[:path]> [@|@@]`.
///
/// Authority comes first: a caller that does not manage this right on this
/// target gets the same permission error whether the holder, the target or
/// the grant exist or not.
fn grant(
    world: &mut World<'_>,
    operator: &str,
    holder: &str,
    target: &str,
    right: &Right,
    level: Level,
) -> Result<Outcome, TgError> {
    if holder == operator {
        return Err(permission("a Trigger cannot authorize itself"));
    }
    if !may_manage_right(world, operator, target, right, level) {
        return Err(permission(format!("{operator} may not manage {target}")));
    }
    exists(world, holder)?;
    exists(world, target)?;
    let id = world
        .perms
        .grant(
            Principal::trigger(operator),
            Principal::trigger(holder),
            target,
            right.clone(),
            level,
            world.now_us,
            &*world.host,
        )
        .map_err(denied_error)?;
    let view = world.perms.view(id).expect("the grant was just issued");
    let receipt = json!({
        "ok": true,
        "grant": id.get(),
        "holder": holder,
        "target": target,
        "right": right.to_string(),
        "level": level.as_str(),
    });
    let mut outcome = Outcome::receipt(receipt, "ok");
    outcome.grants.push(GrantChange::Issued(view));
    Ok(outcome)
}

/// Whether the operator may pass on, or take back, this right on this
/// target: it must hold the management level above `level` on the target
/// and right. The store re-checks everything; this is the question the
/// reducer asks before it looks at anything else, so that an unauthorized
/// caller cannot tell what exists.
fn may_manage_right(
    world: &World<'_>,
    operator: &str,
    target: &str,
    right: &Right,
    level: Level,
) -> bool {
    level
        .above()
        .is_some_and(|needed| world.perms.holds(&Principal::trigger(operator), target, right, needed).is_some())
}

/// `revoke <who> <Tn> <verb[:path]> [@|@@]`: only a grant the operator
/// issued itself, and everything that was issued under it.
///
/// The operator must manage this right on this target. Without that the
/// answer is the same permission error whether the grant exists, was issued
/// by somebody else, or the Trigger does not exist; only a caller that may
/// manage the right is told which of the three it is.
fn revoke(
    world: &mut World<'_>,
    operator: &str,
    holder: &str,
    target: &str,
    right: &Right,
    level: Level,
) -> Result<Outcome, TgError> {
    let me = Principal::trigger(operator);
    if !may_manage_right(world, operator, target, right, level) {
        return Err(permission(format!("{operator} may not manage {target}")));
    }
    require_ring_management(world, operator, target)?;
    exists(world, holder)?;
    exists(world, target)?;
    let theirs = Principal::trigger(holder);
    let same = |view: &GrantView| view.right == *right && view.level == level;
    let own: Vec<GrantId> = world
        .perms
        .issued_by(&me, &theirs, target)
        .into_iter()
        .filter(|view| same(view))
        .map(|view| view.id)
        .collect();
    if own.is_empty() {
        let foreign = world
            .perms
            .list(&theirs, target)
            .into_iter()
            .any(|view| same(&view));
        return Err(if foreign {
            permission("the grant was issued by somebody else")
        } else {
            not_found("no such grant")
        });
    }
    let mut revoked = Vec::new();
    for id in own {
        revoked.extend(world.perms.revoke(&me, id).map_err(denied_error)?);
    }
    let receipt = json!({
        "ok": true,
        "holder": holder,
        "target": target,
        "right": right.to_string(),
        "level": level.as_str(),
        "revoked": revoked.iter().map(|id| id.get()).collect::<Vec<_>>(),
    });
    let mut outcome = Outcome::receipt(receipt, "ok");
    outcome.grants = revoked.into_iter().map(GrantChange::Revoked).collect();
    Ok(outcome)
}

/// `perms [Tn]`: the operator's grants with their provenance. It says
/// nothing about Triggers it holds no grant on, so an unknown name and a
/// Trigger without grants look the same.
fn perms(world: &World<'_>, operator: &str, target: Option<&str>) -> Result<Outcome, TgError> {
    let me = Principal::trigger(operator);
    let views = match target {
        Some(id) => world.perms.list(&me, id),
        None => world.perms.list_all(&me),
    };
    let mut receipt = json!({
        "grants": views.iter().take(MAX_PERMS_ROWS).map(grant_row).collect::<Vec<_>>(),
    });
    let hidden = views.len().saturating_sub(MAX_PERMS_ROWS);
    if hidden > 0 {
        receipt["more"] = json!(hidden);
    }
    let short: Vec<String> = views
        .iter()
        .take(MAX_PERMS_ROWS)
        .map(|view| format!("{} on {} {} by {}", view.right, view.target, view.level, view.issuer))
        .collect();
    Ok(Outcome::receipt(receipt, join_short(&short)))
}
