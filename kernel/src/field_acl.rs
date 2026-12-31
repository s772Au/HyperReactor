//! PHASE142 nested Archive field visibility: typed read-only field restriction.
//! Legacy grants remain literal top-level key arrays (v1 bytes untouched).
//! New host-only dotted path grants are stored as a tagged canonical v2 object
//! in the existing grants.fields TEXT (no DDL). Decoding is strict/fail-closed.
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;
#[cfg(feature = "sqlite")]
use serde_json::Map;
use std::collections::BTreeMap;

pub const FIELD_PATHS_FORMAT: &str = "hyperreactor.field-paths/2";
pub const MAX_FIELD_PATHS: usize = 64;
pub const MAX_PATH_SEGMENTS: usize = 8;
pub const MAX_DECODED_PATH_BYTES: usize = 512;
pub const MAX_RAW_DOTTED_BYTES: usize = 1024;
const MAX_STORED_TEXT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct TrieNode { terminal: bool, children: BTreeMap<String, TrieNode> }
impl TrieNode {
    fn insert(&mut self, path: &[String]) {
        if let Some((first, rest)) = path.split_first() {
            let child = self.children.entry(first.clone()).or_default();
            if rest.is_empty() { child.terminal = true; } else { child.insert(rest); }
        }
    }
    #[cfg(feature = "sqlite")]
    fn merge(&mut self, other: &TrieNode) {
        if other.terminal { self.terminal = true; }
        for (k, v) in &other.children { self.children.entry(k.clone()).or_default().merge(v); }
    }
    #[cfg(feature = "sqlite")]
    fn project(&self, value: Value) -> Option<Value> {
        if self.terminal {
            return Some(value);
        }
        let Value::Object(mut map) = value else {
            return None;
        };
        let mut out = Map::new();
        if self.children.len() * 2 < map.len() {
            for (key, child) in &self.children {
                let Some(child_value) = map.remove(key) else {
                    continue;
                };
                if let Some(projected) = child.project(child_value) {
                    out.insert(key.clone(), projected);
                }
            }
        } else {
            for (key, child_value) in map {
                let Some(child) = self.children.get(&key) else {
                    continue;
                };
                if let Some(projected) = child.project(child_value) {
                    out.insert(key, projected);
                }
            }
        }
        if out.is_empty() { None } else { Some(Value::Object(out)) }
    }
    #[cfg(feature = "sqlite")]
    fn collect_paths(&self, prefix: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
        if self.terminal { out.push(prefix.clone()); return; }
        for (k, child) in &self.children {
            prefix.push(k.clone());
            child.collect_paths(prefix, out);
            prefix.pop();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RawAccess {
    Legacy(Vec<String>),
    V2(Vec<Vec<String>>),
    #[cfg(feature = "sqlite")]
    Union,
}

/// Opaque typed read-only field restriction. `Some(FieldAccess)` always means
/// restricted (never full); legacy v1 top-level key grants and v2 nested paths
/// are represented here. Internal trie may be merged only for coverage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldAccess { trie: TrieNode, raw: RawAccess }

// Serialization matches the stored fields representation: legacy v1 arrays keep
// their literal byte shape; v2 is the canonical tagged object. This lets
// pending checkpoint fingerprints carry either form without a side field. The
// DB decoder above remains stricter (raw canonical exact text).
impl Serialize for FieldAccess {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.raw {
            RawAccess::Legacy(keys) => keys.serialize(serializer),
            RawAccess::V2(paths) => StoredV2Out { format: FIELD_PATHS_FORMAT, paths }.serialize(serializer),
            #[cfg(feature = "sqlite")]
            RawAccess::Union => {
                let mut paths = Vec::new(); let mut prefix = Vec::new();
                self.trie.collect_paths(&mut prefix, &mut paths);
                let paths = canonicalize_paths(paths);
                StoredV2Out { format: FIELD_PATHS_FORMAT, paths: &paths }.serialize(serializer)
            }
        }
    }
}
impl<'de> Deserialize<'de> for FieldAccess {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let text = serde_json::to_string(&value).map_err(de::Error::custom)?;
        Self::decode_stored(&text).map_err(|_| de::Error::custom("invalid stored field access"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredV2In { format: String, paths: Vec<Vec<String>> }
#[derive(Serialize)]
struct StoredV2Out<'a> { format: &'static str, paths: &'a [Vec<String>] }

impl FieldAccess {
    /// Legacy v1 decoder/grant path: literal top-level keys, original raw
    /// order and bytes preserved (never parse dots/backslashes in these keys).
    /// Public constructor for legacy v1 literal top-level keys (for callers
    /// migrating Grant.fields values and pending-checkpoint fixtures).
    pub fn from_legacy(keys: Vec<String>) -> Self { Self::legacy(keys) }
    pub(crate) fn legacy(keys: Vec<String>) -> Self {
        let mut trie = TrieNode::default();
        for key in &keys { trie.insert(std::slice::from_ref(key)); }
        Self { trie, raw: RawAccess::Legacy(keys) }
    }
    /// Host-only dotted grammar parser for new nested grants. Dots separate
    /// literal object keys unless escaped; only \. and \\ are escapes.
    /// Exact Unicode, no normalization/casefold/wildcards/array indexing.
    #[cfg(feature = "sqlite")]
    pub(crate) fn from_host_paths(paths: &[&str]) -> Result<Self, ()> {
        if paths.is_empty() || paths.len() > MAX_FIELD_PATHS { return Err(()); }
        let mut parsed = Vec::with_capacity(paths.len());
        for raw in paths { parsed.push(parse_dotted_path(raw)?); }
        let canonical = canonicalize_paths(parsed);
        let trie = build_trie(&canonical);
        Ok(Self { trie, raw: RawAccess::V2(canonical) })
    }
    /// Strict fail-closed decoder for stored grants.fields TEXT: legacy array
    /// of strings (v1 unchanged), or exact canonical tagged v2 object.
    /// Anything else (object with unknown version/extra fields/wrong types/
    /// noncanonical paths/extra whitespace or key order) returns Err; never
    /// falls back to full/legacy interpretation.
    pub(crate) fn decode_stored(text: &str) -> Result<Self, ()> {
        // Legacy v1 arrays keep their historical acceptance and literal semantics
        // (including arrays larger than the v2 raw-text guard below). Only the
        // new tagged-object format is bounded before parsing to avoid spending
        // memory on enormous non-v2 objects; old scalar/array-non-string inputs
        // still fail exactly as the old Vec<String> parser did.
        let first = text.trim_start_matches(|c: char| c.is_ascii_whitespace()).as_bytes().first().copied();
        match first {
            Some(b'[') => {
                let keys: Vec<String> = serde_json::from_str(text).map_err(|_| ())?;
                Ok(Self::legacy(keys))
            }
            Some(b'{') => {
                if text.len() > MAX_STORED_TEXT_BYTES { return Err(()); }
                let value: Value = serde_json::from_str(text).map_err(|_| ())?;
                let decoded: StoredV2In = serde_json::from_value(value).map_err(|_| ())?;
                if decoded.format != FIELD_PATHS_FORMAT { return Err(()); }
                validate_stored_paths(&decoded.paths)?;
                let canonical = canonicalize_paths(decoded.paths);
                let encoded = encode_v2(&canonical);
                // Canonical stored text is authoritative; noncanonical forms
                // (unsorted/duplicate/prefix-shadowed/whitespace/key order)
                // are rejected fail-closed rather than silently normalized.
                if encoded != text { return Err(()); }
                let trie = build_trie(&canonical);
                Ok(Self { trie, raw: RawAccess::V2(canonical) })
            }
            _ => Err(()),
        }
    }
    /// Canonical raw grants.fields TEXT for a new grant (legacy array bytes
    /// exactly as before; v2 fixed-order compact JSON).
    #[cfg(feature = "sqlite")]
    pub(crate) fn encode_stored(&self) -> String {
        match &self.raw {
            RawAccess::Legacy(keys) => serde_json::to_string(keys).expect("legacy field keys serialize"),
            RawAccess::V2(paths) => encode_v2(paths),
            #[cfg(feature = "sqlite")]
            RawAccess::Union => {
                // Merged coverage tries are internal and not persisted. If ever
                // requested, derive canonical v2 paths from the trie.
                let mut paths = Vec::new(); let mut prefix = Vec::new();
                self.trie.collect_paths(&mut prefix, &mut paths);
                encode_v2(&canonicalize_paths(paths))
            }
        }
    }
    #[cfg(feature = "sqlite")]
    pub(crate) fn union_with(&mut self, other: &FieldAccess) {
        self.trie.merge(&other.trie); self.raw = RawAccess::Union;
    }
    #[cfg(feature = "sqlite")]
    pub(crate) fn project_json(&self, body: &str) -> Result<Option<String>, serde_json::Error> {
        let value: Value = serde_json::from_str(body)?;
        Ok(self.trie.project(value).map(|projected| projected.to_string()))
    }
    /// True only for v2 nested path grants; legacy v1 remains literal top-level.
    pub fn is_nested(&self) -> bool { matches!(self.raw, RawAccess::V2(_)) }
    /// Legacy v1 keys only (read-only view); None for v2 nested paths/unions.
    pub fn legacy_keys(&self) -> Option<&[String]> { match &self.raw { RawAccess::Legacy(keys) => Some(keys.as_slice()), _ => None } }
}

/// Compatibility helper for existing legacy callers/tests comparing old
/// `Some(vec!["role"])` values: only legacy v1 exposes a literal key list;
/// nested v2 restrictions never flatten to top-level keys or compare equal.
impl PartialEq<Vec<String>> for FieldAccess {
    fn eq(&self, other: &Vec<String>) -> bool { matches!(&self.raw, RawAccess::Legacy(keys) if keys == other) }
}

fn build_trie(paths: &[Vec<String>]) -> TrieNode {
    let mut trie = TrieNode::default();
    for path in paths { trie.insert(path); }
    trie
}
fn encode_v2(paths: &[Vec<String>]) -> String {
    serde_json::to_string(&StoredV2Out { format: FIELD_PATHS_FORMAT, paths }).expect("canonical field paths serialize")
}
fn validate_stored_paths(paths: &[Vec<String>]) -> Result<(), ()> {
    if paths.is_empty() || paths.len() > MAX_FIELD_PATHS { return Err(()); }
    for path in paths {
        if path.is_empty() || path.len() > MAX_PATH_SEGMENTS { return Err(()); }
        let mut bytes = 0usize;
        for segment in path {
            if segment.is_empty() { return Err(()); }
            bytes = bytes.saturating_add(segment.len());
        }
        if bytes > MAX_DECODED_PATH_BYTES { return Err(()); }
    }
    Ok(())
}
fn canonicalize_paths(mut paths: Vec<Vec<String>>) -> Vec<Vec<String>> {
    if paths.len() <= 1 {
        return paths;
    }
    // Vec<String> lexicographic UTF-8 byte order; equal paths dedupe; any
    // path covered by an accepted shorter terminal prefix is dropped.
    paths.sort();
    paths.dedup();
    let mut out: Vec<Vec<String>> = Vec::new();
    for path in paths {
        let shadowed = out.iter().any(|kept| kept.len() < path.len() && path[..kept.len()] == kept[..]);
        if !shadowed { out.push(path); }
    }
    out
}
/// Parse one host dotted path. Raw bound is enforced before parsing; decoded
/// segment budget is enforced before trie/canonical storage. Unescaped '.' is
/// separator; '\\.' and '\\\\' are the only escapes. All other chars literal.
#[cfg(feature = "sqlite")]
fn parse_dotted_path(raw: &str) -> Result<Vec<String>, ()> {
    if raw.is_empty() || raw.len() > MAX_RAW_DOTTED_BYTES { return Err(()); }
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('.') => current.push('.'),
                Some('\\') => current.push('\\'),
                _ => return Err(()),
            },
            '.' => {
                if current.is_empty() { return Err(()); }
                segments.push(std::mem::take(&mut current));
                if segments.len() > MAX_PATH_SEGMENTS { return Err(()); }
            }
            other => current.push(other),
        }
    }
    if current.is_empty() { return Err(()); }
    segments.push(current);
    if segments.len() > MAX_PATH_SEGMENTS { return Err(()); }
    let mut decoded_bytes = 0usize;
    for segment in &segments { decoded_bytes = decoded_bytes.saturating_add(segment.len()); }
    if decoded_bytes > MAX_DECODED_PATH_BYTES { return Err(()); }
    Ok(segments)
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;

    #[test]
    fn project_json_moves_allowed_subtrees_and_drops_empty_branches() {
        let access = FieldAccess::from_host_paths(&["user.name", "meta"]).unwrap();
        let raw = r#"{"user":{"name":"alice","secret":1},"other":{"k":2},"meta":[1,2]}"#;
        let out = access.project_json(raw).unwrap().unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed, serde_json::json!({"user":{"name":"alice"},"meta":[1,2]}));
        assert_eq!(access.project_json(r#"{"other":1}"#).unwrap(), None);
    }
}

