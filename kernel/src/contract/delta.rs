//! Atomic configuration deltas.
//!
//! A delta is nested JSON that uses the tree's own names. Objects are walked,
//! arrays of objects are addressed by position and every JSON leaf is resolved
//! to a canonical path. `null` clears an optional leaf or an optional object,
//! `{"$remove": [..]}` deletes array elements. The whole delta is checked
//! before anything is returned, so a rejected delta never leaves a partially
//! edited tree. A delta comes from a model, so its size, its number of leaves
//! and how far it may append are bounded before any array is grown.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::config::TriggerConfig;
use super::field::{
    ChangeClass, FieldPath, FieldType, Index, NodeKind, Segment, classify, default_node,
    is_optional_node, leaves_under, lookup,
};
use super::validate::{Violation, array_too_long, list_cap, validate};

/// Serialized size of one delta, in bytes.
pub const MAX_PATCH_BYTES: usize = 256 * 1024;
/// Leaves one delta may name.
pub const MAX_CHANGED_LEAVES: usize = 2048;
/// How far past the current end of an array a delta may address.
pub const MAX_APPEND_AHEAD: u64 = 8;

/// Who is allowed to touch which fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchMode {
    /// `set`: only `drain` and `hot` fields may appear.
    Edit,
    /// Creation, copy and `reincarnate`: everything but `runtime` fields.
    Create,
}

/// One leaf touched by a delta, with its value before and after.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldChange {
    pub path: FieldPath,
    /// `None` when the leaf did not exist, for example in an appended element.
    pub before: Option<Value>,
    /// `null` when the leaf was cleared or its element was removed.
    pub after: Value,
}

impl FieldChange {
    pub fn changed(&self) -> bool {
        self.before.as_ref() != Some(&self.after)
    }
}

/// Why a whole delta was refused.
#[derive(Debug, Clone, PartialEq)]
pub enum Reject {
    /// A tree node was given something other than an object.
    NotAnObject { path: String },
    /// The path is not in the registry.
    UnknownField { path: String },
    /// A null was given for a field that is not optional.
    Null { path: String },
    /// The JSON shape does not match the field type.
    TypeMismatch { path: String, expected: String },
    /// The field can never be edited by a delta.
    ChangeClass { path: String, class: ChangeClass },
    /// The field changes only with a new generation.
    NeedsReincarnate { path: String },
    /// `$remove` was written next to ordinary keys.
    MixedRemove { path: String },
    /// The same index was listed twice in `$remove`.
    DuplicateIndex { path: String, index: u64 },
    /// `$remove` named an index the array does not have.
    UnknownIndex { path: String, index: u64 },
    /// A position is too far past the end of its array.
    IndexTooFar { path: String, index: u64, len: usize },
    /// The delta is larger than a model delta may be.
    TooLarge { what: &'static str, limit: usize },
    /// No leaf value differs: there is nothing to apply.
    NoChange,
    /// The edited tree breaks a validation rule.
    Invalid(Vec<Violation>),
    /// The edited tree could not be read back.
    Malformed { detail: String },
}

impl fmt::Display for Reject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnObject { path } => {
                write!(f, "`{path}` is a tree node and needs an object")
            }
            Self::UnknownField { path } => write!(f, "unknown field `{path}`"),
            Self::Null { path } => write!(f, "`{path}` is not optional, null is refused"),
            Self::TypeMismatch { path, expected } => {
                write!(f, "`{path}` expects {expected}")
            }
            Self::ChangeClass { path, class } => {
                write!(f, "`{path}` is {class} and cannot be edited by a delta")
            }
            Self::NeedsReincarnate { path } => write!(
                f,
                "`{path}` is new_generation: give it at creation, copy or an authorized reincarnate, a set delta does not accept it"
            ),
            Self::MixedRemove { path } => {
                write!(f, "`{path}`: $remove must be the only key")
            }
            Self::DuplicateIndex { path, index } => {
                write!(f, "`{path}`: duplicate index {index} in $remove")
            }
            Self::UnknownIndex { path, index } => {
                write!(f, "`{path}`: $remove index {index} does not exist")
            }
            Self::IndexTooFar { path, index, len } => write!(
                f,
                "`{path}` has {len} items: index {index} is more than {MAX_APPEND_AHEAD} past the end"
            ),
            Self::TooLarge { what, limit } => {
                write!(f, "the delta exceeds the limit for {what}: {limit}")
            }
            Self::NoChange => f.write_str("the delta changes no leaf"),
            Self::Invalid(violations) => {
                write!(f, "invalid configuration:")?;
                for v in violations {
                    write!(f, " {} ({}): {}", v.path, v.rule, v.message)?;
                }
                Ok(())
            }
            Self::Malformed { detail } => write!(f, "malformed configuration: {detail}"),
        }
    }
}

impl std::error::Error for Reject {}

fn is_name(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_list(ty: FieldType) -> bool {
    matches!(
        ty,
        FieldType::NameList | FieldType::IntPair | FieldType::Edits
    )
}

/// Write one leaf. An optional object that was absent on the way is
/// materialized with its registry defaults, so its other leaves exist too.
fn set_leaf(root: &mut Value, path: &FieldPath, value: Value) -> Result<(), Reject> {
    let refuse = || Reject::NotAnObject {
        path: path.to_string(),
    };
    let segments = path.segments();
    let (last, parents) = segments.split_last().ok_or_else(refuse)?;
    let mut current = root;
    for (depth, segment) in parents.iter().enumerate() {
        current = match segment {
            Segment::Name(name) => {
                let object = current.as_object_mut().ok_or_else(refuse)?;
                let entry = object.entry(name.clone()).or_insert(Value::Null);
                if entry.is_null() {
                    let node = FieldPath::from_segments(segments[..=depth].to_vec());
                    *entry = default_node(&node).unwrap_or_else(|| Value::Object(Map::new()));
                }
                entry
            }
            Segment::Index(Index::At(i)) => current
                .as_array_mut()
                .ok_or_else(refuse)?
                .get_mut(*i as usize)
                .ok_or_else(refuse)?,
            Segment::Index(Index::Any) => return Err(refuse()),
        };
    }
    match last {
        Segment::Name(name) => {
            current
                .as_object_mut()
                .ok_or_else(refuse)?
                .insert(name.clone(), value);
        }
        Segment::Index(Index::At(i)) => {
            let array = current.as_array_mut().ok_or_else(refuse)?;
            *array.get_mut(*i as usize).ok_or_else(refuse)? = value;
        }
        Segment::Index(Index::Any) => return Err(refuse()),
    }
    Ok(())
}

/// The indices of a `{"$remove": [..]}` object, which must hold nothing else.
fn parse_remove(path: &FieldPath, map: &Map<String, Value>) -> Result<Vec<u64>, Reject> {
    let text = path.to_string();
    if map.len() != 1 {
        return Err(Reject::MixedRemove { path: text });
    }
    let expected = "$remove: uint[]".to_string();
    let Some(items) = map["$remove"].as_array() else {
        return Err(Reject::TypeMismatch {
            path: text,
            expected,
        });
    };
    let mut indices = Vec::new();
    for item in items {
        let Some(index) = item.as_u64() else {
            return Err(Reject::TypeMismatch {
                path: text,
                expected,
            });
        };
        if indices.contains(&index) {
            return Err(Reject::DuplicateIndex { path: text, index });
        }
        indices.push(index);
    }
    Ok(indices)
}

fn check_class(class: ChangeClass, mode: PatchMode, path: &str) -> Result<(), Reject> {
    match mode {
        PatchMode::Edit => match class {
            ChangeClass::Drain | ChangeClass::Hot => Ok(()),
            ChangeClass::NewGeneration => Err(Reject::NeedsReincarnate {
                path: path.to_string(),
            }),
            ChangeClass::Immutable | ChangeClass::Runtime => Err(Reject::ChangeClass {
                path: path.to_string(),
                class,
            }),
        },
        PatchMode::Create => match class {
            ChangeClass::Runtime => Err(Reject::ChangeClass {
                path: path.to_string(),
                class,
            }),
            _ => Ok(()),
        },
    }
}

/// A position may lie at most `MAX_APPEND_AHEAD` past the current end.
fn check_index(original: &Value, array: &FieldPath, index: u64) -> Result<(), Reject> {
    let len = array
        .get(original)
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if index > len as u64 + MAX_APPEND_AHEAD {
        return Err(Reject::IndexTooFar {
            path: array.to_string(),
            index,
            len,
        });
    }
    Ok(())
}

/// Every array position on a path must pass [`check_index`].
fn check_indices(original: &Value, path: &FieldPath) -> Result<(), Reject> {
    for (k, segment) in path.segments().iter().enumerate() {
        if let Segment::Index(Index::At(index)) = segment {
            check_index(original, &FieldPath::from_segments(path.segments()[..k].to_vec()), *index)?;
        }
    }
    Ok(())
}

/// The outermost node on the way to a leaf that the base does not have.
fn first_absent_ancestor(original: &Value, path: &FieldPath) -> Option<FieldPath> {
    let segments = path.segments();
    (1..segments.len())
        .map(|k| FieldPath::from_segments(segments[..k].to_vec()))
        .find(|prefix| prefix.get(original).is_none_or(Value::is_null))
}

/// Whether the path lies inside an element this delta appended.
fn under_appended(path: &FieldPath, appended: &BTreeSet<(String, u64)>) -> bool {
    path.segments()
        .iter()
        .enumerate()
        .any(|(k, segment)| match segment {
            Segment::Index(Index::At(i)) => appended.contains(&(
                FieldPath::from_segments(path.segments()[..k].to_vec()).to_string(),
                *i,
            )),
            _ => false,
        })
}

/// One operation of a delta, in document order.
#[derive(Debug, Clone, PartialEq)]
enum Op {
    Leaf(FieldPath, Value),
    /// `null` at an optional object node.
    Clear(FieldPath),
    /// `$remove` at an array position or at a list leaf.
    Remove(FieldPath, Vec<u64>),
}

#[derive(Default)]
struct Found {
    ops: Vec<Op>,
    /// Every array element the delta addresses by position, even an empty one.
    elements: Vec<FieldPath>,
}

impl Found {
    fn push(&mut self, op: Op) -> Result<(), Reject> {
        if self.ops.len() >= MAX_CHANGED_LEAVES {
            return Err(Reject::TooLarge {
                what: "changed leaves",
                limit: MAX_CHANGED_LEAVES,
            });
        }
        self.ops.push(op);
        Ok(())
    }
}

/// Length of the array at a path in the base.
fn base_len(original: &Value, path: &FieldPath) -> usize {
    path.get(original)
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// Refuse a list the delta would leave longer than its cap, before anything
/// is grown. Same violation as `validate` reports.
fn check_cap(path: &FieldPath, len: usize) -> Result<(), Reject> {
    match list_cap(path) {
        Some(cap) if len > cap => Err(Reject::Invalid(vec![array_too_long(
            &path.to_string(),
            len,
            cap,
        )])),
        _ => Ok(()),
    }
}

/// Resolve the operations of a delta to canonical paths. Nothing is grown
/// here: the bounds are checked against the base first.
fn collect(
    prefix: &FieldPath,
    value: &Value,
    original: &Value,
    out: &mut Found,
) -> Result<(), Reject> {
    let Some(map) = value.as_object() else {
        return Err(Reject::NotAnObject {
            path: prefix.to_string(),
        });
    };
    for (key, child) in map {
        if !is_name(key) {
            return Err(Reject::UnknownField {
                path: if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                },
            });
        }
        let path = prefix.join_name(key);
        let text = path.to_string();
        match classify(&path) {
            NodeKind::Unknown => return Err(Reject::UnknownField { path: text }),
            NodeKind::Struct => match child {
                Value::Object(_) => collect(&path, child, original, out)?,
                Value::Null if is_optional_node(&path) => out.push(Op::Clear(path))?,
                Value::Null => return Err(Reject::Null { path: text }),
                _ => return Err(Reject::NotAnObject { path: text }),
            },
            NodeKind::StructList => match child {
                Value::Array(items) => {
                    // Positions past the end append.
                    check_cap(&path, base_len(original, &path).max(items.len()))?;
                    for (i, item) in items.iter().enumerate() {
                        check_index(original, &path, i as u64)?;
                        let element = path.join_index(i as u64);
                        let element_text = element.to_string();
                        out.elements.push(element.clone());
                        match item {
                            Value::Object(_) => collect(&element, item, original, out)?,
                            Value::Null => return Err(Reject::Null { path: element_text }),
                            _ => return Err(Reject::NotAnObject { path: element_text }),
                        }
                    }
                }
                // `{"$remove": [..]}` at the array position.
                Value::Object(m) if m.contains_key("$remove") => {
                    let indices = parse_remove(&path, m)?;
                    check_cap(&path, base_len(original, &path).saturating_sub(indices.len()))?;
                    out.push(Op::Remove(path.clone(), indices))?;
                }
                Value::Null => return Err(Reject::Null { path: text }),
                _ => return Err(Reject::NotAnObject { path: text }),
            },
            NodeKind::Leaf(spec) => match child {
                Value::Null if spec.optional() => out.push(Op::Leaf(path, Value::Null))?,
                Value::Null => return Err(Reject::Null { path: text }),
                Value::Object(m) if is_list(spec.ty) && m.contains_key("$remove") => {
                    let indices = parse_remove(&path, m)?;
                    check_cap(&path, base_len(original, &path).saturating_sub(indices.len()))?;
                    out.push(Op::Remove(path.clone(), indices))?;
                }
                Value::Object(_) if spec.ty != FieldType::Object => {
                    return Err(Reject::TypeMismatch {
                        path: text,
                        expected: spec.ty.label(),
                    });
                }
                _ => {
                    check_indices(original, &path)?;
                    if is_list(spec.ty)
                        && let Some(items) = child.as_array()
                    {
                        check_cap(&path, items.len())?;
                    }
                    out.push(Op::Leaf(path, child.clone()))?;
                }
            },
        }
    }
    Ok(())
}

/// Every leaf of a JSON tree that follows the registry, in document order.
pub fn walk(prefix: &FieldPath, value: &Value, out: &mut Vec<(FieldPath, Value)>) {
    match classify(prefix) {
        NodeKind::Leaf(_) => out.push((prefix.clone(), value.clone())),
        NodeKind::Struct => {
            if let Some(map) = value.as_object() {
                for (key, child) in map {
                    walk(&prefix.join_name(key), child, out);
                }
            }
        }
        NodeKind::StructList => {
            if let Some(items) = value.as_array() {
                for (i, item) in items.iter().enumerate() {
                    walk(&prefix.join_index(i as u64), item, out);
                }
            }
        }
        NodeKind::Unknown => {}
    }
}

/// Every leaf of a configuration tree with its value.
pub fn leaves_of(root: &Value) -> Vec<(FieldPath, Value)> {
    let mut out = Vec::new();
    walk(&FieldPath::root(), root, &mut out);
    out
}

/// Apply a `set` delta: unknown fields, a null on a field that is not
/// optional, type mismatches, fields whose change class forbids editing,
/// a broken `$remove`, an oversized delta and any broken validation rule
/// reject the whole delta. The base is never modified.
pub fn apply_delta(
    base: &TriggerConfig,
    patch: &Value,
) -> Result<(TriggerConfig, Vec<FieldChange>), Reject> {
    apply_patch(base, patch, PatchMode::Edit)
}

/// Apply a delta in the given mode.
pub fn apply_patch(
    base: &TriggerConfig,
    patch: &Value,
    mode: PatchMode,
) -> Result<(TriggerConfig, Vec<FieldChange>), Reject> {
    apply_components(base, patch, mode, base.patch_base(patch))
}

fn apply_components(
    base: &TriggerConfig,
    patch: &Value,
    mode: PatchMode,
    original: Value,
) -> Result<(TriggerConfig, Vec<FieldChange>), Reject> {
    let mut root = original.clone();
    let mut found = Found::default();
    // The cheap structural bounds come first: a list cap is known without
    // serializing anything.
    collect(&FieldPath::root(), patch, &original, &mut found)?;
    // Still before anything grows: the serialized size.
    if serde_json::to_vec(patch).map_or(usize::MAX, |bytes| bytes.len()) > MAX_PATCH_BYTES {
        return Err(Reject::TooLarge {
            what: "serialized bytes",
            limit: MAX_PATCH_BYTES,
        });
    }

    // 1. An index past the end appends: grow every array addressed by position.
    let mut appended: BTreeSet<(String, u64)> = BTreeSet::new();
    let addressed = found.elements.iter().chain(found.ops.iter().filter_map(|op| {
        match op {
            Op::Leaf(path, _) | Op::Clear(path) => Some(path),
            Op::Remove(..) => None,
        }
    }));
    for path in addressed {
        for (k, segment) in path.segments().iter().enumerate() {
            let Segment::Index(Index::At(index)) = segment else {
                continue;
            };
            let array_path = FieldPath::from_segments(path.segments()[..k].to_vec());
            let text = array_path.to_string();
            let index = *index as usize;
            let node = array_path
                .get_mut(&mut root)
                .ok_or_else(|| Reject::NotAnObject { path: text.clone() })?;
            let Value::Array(items) = node else {
                return Err(Reject::NotAnObject { path: text });
            };
            while items.len() <= index {
                let element = TriggerConfig::default_list_element(&array_path).ok_or_else(|| {
                    Reject::NotAnObject { path: text.clone() }
                })?;
                items.push(element);
                appended.insert((text.clone(), items.len() as u64 - 1));
            }
        }
    }

    // 2. Positional merge: leaves and cleared optional objects.
    let mut changes: Vec<FieldChange> = Vec::new();
    let mut recorded: BTreeMap<String, usize> = BTreeMap::new();
    for op in &found.ops {
        match op {
            Op::Leaf(path, value) => {
                let text = path.to_string();
                let spec = lookup(path).expect("collect resolved the leaf against the registry");
                check_class(spec.change, mode, &text)?;
                let cleared = value.is_null() && spec.optional();
                if !cleared && !spec.ty.accepts(value) {
                    return Err(Reject::TypeMismatch {
                        path: text,
                        expected: spec.ty.label(),
                    });
                }
                if under_appended(path, &appended) {
                    set_leaf(&mut root, path, value.clone())?;
                    continue;
                }
                let before = path.get(&original).cloned();
                set_leaf(&mut root, path, value.clone())?;
                record(&mut changes, &mut recorded, path.clone(), before, value.clone());
                // An optional object that was absent is materialized with its
                // defaults: its other leaves change too.
                if let Some(node) = first_absent_ancestor(&original, path) {
                    let materialized = node.get(&root).cloned().unwrap_or(Value::Null);
                    let mut leaves = Vec::new();
                    walk(&node, &materialized, &mut leaves);
                    for (leaf, after) in leaves {
                        let before = leaf.get(&original).cloned();
                        record(&mut changes, &mut recorded, leaf, before, after);
                    }
                }
            }
            Op::Clear(path) => {
                for spec in leaves_under(path) {
                    check_class(spec.change, mode, spec.path)?;
                }
                let before = path.get(&original).cloned();
                set_leaf(&mut root, path, Value::Null)?;
                if under_appended(path, &appended) {
                    continue;
                }
                if let Some(old) = before.filter(Value::is_object) {
                    let mut leaves = Vec::new();
                    walk(path, &old, &mut leaves);
                    for (leaf, value) in leaves {
                        record(&mut changes, &mut recorded, leaf, Some(value), Value::Null);
                    }
                }
            }
            Op::Remove(..) => {}
        }
    }

    // 3. Removals, after the positional merge. Indices count the array before
    //    any deletion and are applied from the highest down.
    let mut removed: BTreeSet<(String, u64)> = BTreeSet::new();
    for op in &found.ops {
        let Op::Remove(path, indices) = op else {
            continue;
        };
        let text = path.to_string();
        let struct_list = matches!(classify(path), NodeKind::StructList);
        let before = path.get(&original).cloned();
        let node = path.get_mut(&mut root).ok_or_else(|| Reject::UnknownIndex {
            path: text.clone(),
            index: indices.first().copied().unwrap_or(0),
        })?;
        let Value::Array(items) = node else {
            return Err(Reject::NotAnObject { path: text });
        };
        for &index in indices {
            if index >= items.len() as u64 {
                return Err(Reject::UnknownIndex { path: text, index });
            }
        }
        let mut order = indices.clone();
        order.sort_unstable_by(|a, b| b.cmp(a));
        if struct_list {
            for index in order {
                let element = items.remove(index as usize);
                removed.insert((text.clone(), index));
                if appended.contains(&(text.clone(), index)) {
                    // Appended and removed in the same delta: nothing happened.
                    continue;
                }
                let mut leaves = Vec::new();
                walk(&path.join_index(index), &element, &mut leaves);
                for (leaf, value) in leaves {
                    record(&mut changes, &mut recorded, leaf, Some(value), Value::Null);
                }
            }
        } else {
            for index in order {
                items.remove(index as usize);
            }
            let after = Value::Array(items.clone());
            record(&mut changes, &mut recorded, path.clone(), before, after);
        }
    }

    // 4. Appended elements that survived: every leaf is new.
    for (array, index) in &appended {
        if removed.contains(&(array.clone(), *index)) {
            continue;
        }
        let element_path = FieldPath::parse(array)
            .expect("array paths come from the registry")
            .join_index(*index);
        let element = element_path.get(&root).cloned().unwrap_or(Value::Null);
        let mut leaves = Vec::new();
        walk(&element_path, &element, &mut leaves);
        for (path, after) in leaves {
            changes.push(FieldChange {
                path,
                before: None,
                after,
            });
        }
    }

    if changes.len() > MAX_CHANGED_LEAVES {
        return Err(Reject::TooLarge {
            what: "changed leaves",
            limit: MAX_CHANGED_LEAVES,
        });
    }
    if !changes.iter().any(FieldChange::changed) && mode == PatchMode::Edit {
        return Err(Reject::NoChange);
    }
    let config = base.with_components(&root).map_err(|e| Reject::Malformed {
        detail: e.to_string(),
    })?;
    validate(&config).map_err(Reject::Invalid)?;
    Ok((config, changes))
}

/// Record a leaf once. A later operation on the same leaf keeps the original
/// `before` and replaces the `after`.
fn record(
    changes: &mut Vec<FieldChange>,
    recorded: &mut BTreeMap<String, usize>,
    path: FieldPath,
    before: Option<Value>,
    after: Value,
) {
    match recorded.get(&path.to_string()) {
        Some(&i) => changes[i].after = after,
        None => {
            recorded.insert(path.to_string(), changes.len());
            changes.push(FieldChange { path, before, after });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn component_patch_matches_full_document_for_edits_and_rejections() {
        use serde_json::json;
        let base = TriggerConfig::from_value(&json!({
            "source":{"kind":"external","external":{"channel":"jobs"}},
            "limits":{"expires_at_us":3_600_000_000_u64},
            "input":{"blocks":[{"kind":"text","text":"keep me"},{"kind":"text","text":"second"}]},
            "schedule":{"priority":9},
            "context":{"follow":false},
            "identity":{"labels":["retain"]}
        }))
        .unwrap();
        validate(&base).unwrap();
        let original = base.to_value();
        for (path, _) in leaves_of(&original) {
            assert_eq!(base.leaf(&path), path.get(&original).cloned(), "{path}");
        }
        let priority = json!({"schedule":{"priority":17}});
        let (next, changes) = apply_delta(&base, &priority).unwrap();
        assert_eq!(
            base.patch_base(&priority),
            json!({"schedule":base.schedule})
        );
        assert_eq!(changes, crate::triggers::diff(&base, &next));
        assert_eq!(base.input, next.input);
        assert_eq!(base.context, next.context);
        for patch in [
            priority,
            json!({"schedule":{"priority":9}}),
            json!({"schedule":{"priority":256}}),
            json!({"schedule":{"priority":null}}),
            json!({"schedule":{"max_inflight":0}}),
            json!({"source":{"kind":"periodic","external":null,"period_ms":100}}),
            json!({"source":{"signal":{"name":"ready"}}}),
            json!({"limits":{"expires_at_us":null}}),
            json!({"input":{"blocks":[{},{"text":"edited"},{"kind":"text","text":"append"}]}}),
            json!({"input":{"blocks":{"$remove":[0]}},"schedule":{"priority":4}}),
            json!({"input":{"blocks":{"$remove":[9]}}}),
            json!({"identity":{"labels":{"$remove":[0]}}}),
            json!({"identity":{"id":"T7"}}),
            json!({"output":{"max_actions":3},"validity":{"max_age_ms":150}}),
            json!({"inference":{"protocol":"functions"},"context":{"follow":true}}),
            json!({"unknown":3}),
            json!({}),
            json!([]),
        ] {
            for mode in [PatchMode::Edit, PatchMode::Create] {
                let full = apply_components(&base, &patch, mode, original.clone());
                assert_eq!(apply_patch(&base, &patch, mode), full, "{mode:?} {patch}");
            }
        }
        assert_eq!(base.to_value(), original);
    }

    #[test]
    fn the_leaf_cap_guards_the_operation_list() {
        let mut found = Found::default();
        let path = FieldPath::root().join_name("x");
        for _ in 0..MAX_CHANGED_LEAVES {
            found
                .push(Op::Leaf(path.clone(), Value::Null))
                .expect("under the cap");
        }
        assert_eq!(
            found.push(Op::Leaf(path, Value::Null)),
            Err(Reject::TooLarge {
                what: "changed leaves",
                limit: MAX_CHANGED_LEAVES
            })
        );
    }
}
