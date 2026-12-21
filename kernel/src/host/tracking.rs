//! Host-published tracking/prediction algorithms (P04 / G-12).
//!
//! Only trusted host code supplies a `Predictor` factory. JSON declares
//! metadata (name, version, kind, enabled) and a default reference; it can
//! never carry code, source, or a factory. The two builtin methods are the
//! only factories the host links by default; a third-party algorithm must be
//! registered by trusted Rust through `Host::register_tracking_algorithm`.
use super::Host;
use crate::{Handle, Rights};
use serde::Serialize;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

/// Stable identity of one published algorithm version.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct TrackAlgorithmId {
    pub name: String,
    pub version: u32,
}
impl TrackAlgorithmId {
    pub fn new(name: impl Into<String>, version: u32) -> Self {
        Self { name: name.into(), version }
    }
    pub fn label(&self) -> String {
        format!("{}@{}", self.name, self.version)
    }
}

/// How a host algorithm is supplied. Never read from model output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackAlgorithmKind {
    Builtin,
    TrustedRust,
}

/// Factory for a reviewed predictor. It is called once per newly bound
/// tracker; an existing binding is never mutated by a later selection.
pub type TrackPredictorFactory = Arc<dyn Fn() -> Box<dyn crate::tracking::Predictor> + Send + Sync + 'static>;

/// Public metadata of a declared algorithm version (no factory exposed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrackAlgorithmDescriptor {
    pub name: String,
    pub version: u32,
    pub kind: TrackAlgorithmKind,
    pub enabled: bool,
    /// True when a trusted factory is actually attached (builtins always are).
    pub available: bool,
}

/// Why a model selection cannot be used. Codes are stable for audit/tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackAlgorithmError {
    /// No declared entry with this exact (case-sensitive) name/version.
    Unknown,
    /// The version exists but its configuration is disabled.
    Disabled,
    /// Declared or registered but no trusted factory is attached.
    Unavailable,
}
impl TrackAlgorithmError {
    pub fn code(self) -> &'static str {
        match self { Self::Unknown => "unknown_algorithm", Self::Disabled => "algorithm_disabled", Self::Unavailable => "algorithm_unavailable" }
    }
}
impl std::fmt::Display for TrackAlgorithmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unknown => "unknown tracking algorithm",
            Self::Disabled => "tracking algorithm is disabled",
            Self::Unavailable => "tracking algorithm has no trusted factory registered",
        })
    }
}

/// Error from the trusted registration API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterAlgorithmError {
    InvalidId,
    BuiltinConflict,
    AlreadyRegistered,
}
impl std::fmt::Display for RegisterAlgorithmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidId => "a tracking algorithm needs a safe name and a positive version",
            Self::BuiltinConflict => "the builtin algorithm id cannot be replaced by a trusted factory",
            Self::AlreadyRegistered => "a trusted factory is already registered for this algorithm id",
        })
    }
}

/// Safe algorithm identifier: ASCII letters/digits, `_` or `-`, starting with
/// a letter or `_`, at most 64 characters. Case is significant.
pub(crate) fn is_safe_algorithm_name(name: &str) -> bool {
    valid_algorithm_name(name)
}

pub(crate) fn valid_algorithm_name(name: &str) -> bool {
    // ASCII-only charset below means chars == bytes; enforce the documented
    // 64-character bound here so config, Host registration and parser agree.
    if name.len() > 64 { return false; }
    let mut chars = name.chars();
    let Some(first) = chars.next() else { return false; };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(crate) fn is_builtin_algorithm(name: &str, version: u32) -> bool {
    version == 1 && matches!(name, "last_position" | "constant_velocity")
}

pub(crate) struct AlgorithmEntry {
    pub(crate) id: TrackAlgorithmId,
    pub(crate) kind: TrackAlgorithmKind,
    pub(crate) enabled: bool,
    pub(crate) factory: Option<TrackPredictorFactory>,
    /// Live invalidation token captured by every TrackRef bound to this entry.
    /// Disabling, removing or re-enabling with a new token permanently fails
    /// old references; only newly created bindings see the new token.
    pub(crate) live: Arc<AtomicBool>,
}

pub(crate) struct ResolvedAlgorithm {
    pub(crate) id: TrackAlgorithmId,
}

/// Host-owned registry. Entries are metadata + factory only; policy thresholds
/// and detector/identity rules remain in the tracker and cannot be touched by
/// an algorithm.
pub(crate) struct AlgorithmRegistry {
    pub(crate) entries: Vec<AlgorithmEntry>,
    pub(crate) default_id: TrackAlgorithmId,
}

impl AlgorithmRegistry {
    pub(crate) fn from_config(config: &super::config::TrackingConfig) -> Self {
        use super::config::TrackingAlgorithmKind as ConfigKind;
        let mut entries: Vec<AlgorithmEntry> = Vec::new();
        for declared in &config.algorithms {
            let kind = match declared.kind { ConfigKind::Builtin => TrackAlgorithmKind::Builtin, ConfigKind::TrustedRust => TrackAlgorithmKind::TrustedRust };
            // Reserved builtin ids cannot be re-declared as trusted_rust (the
            // config checker rejects them; skip defensively for unchecked
            // construction so a builtin factory can never be replaced).
            if kind == TrackAlgorithmKind::TrustedRust && is_builtin_algorithm(&declared.name, declared.version) { continue; }
            let factory: Option<TrackPredictorFactory> = match (kind, is_builtin_algorithm(&declared.name, declared.version)) {
                (TrackAlgorithmKind::Builtin, true) => Some(match declared.name.as_str() {
                    "last_position" => Arc::new(|| Box::new(crate::tracking::Method::LastPosition)),
                    _ => Arc::new(|| Box::new(crate::tracking::Method::ConstantVelocity)),
                }),
                _ => None,
            };
            let live = Arc::new(AtomicBool::new(declared.enabled && factory.is_some()));
            let id = TrackAlgorithmId::new(declared.name.clone(), declared.version);
            if entries.iter().any(|entry| entry.id == id) { continue; }
            entries.push(AlgorithmEntry { id, kind, enabled: declared.enabled, factory, live });
        }
        Self { entries, default_id: TrackAlgorithmId::new(config.default_algorithm.name.clone(), config.default_algorithm.version) }
    }

    pub(crate) fn descriptors(&self) -> Vec<TrackAlgorithmDescriptor> {
        self.entries.iter().map(|entry| TrackAlgorithmDescriptor {
            name: entry.id.name.clone(),
            version: entry.id.version,
            kind: entry.kind,
            enabled: entry.enabled,
            available: entry.factory.is_some(),
        }).collect()
    }

    /// Enabled names with a real factory, in declaration order, unique by name.
    pub(crate) fn visible_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for entry in self.entries.iter().filter(|e| e.enabled && e.factory.is_some()) {
            if !names.contains(&entry.id.name) { names.push(entry.id.name.clone()); }
        }
        names
    }

    pub(crate) fn resolve(&self, name: &str, version: Option<u32>) -> Result<ResolvedAlgorithm, TrackAlgorithmError> {
        let matching: Vec<&AlgorithmEntry> = self.entries.iter().filter(|entry| entry.id.name == name).collect();
        if matching.is_empty() { return Err(TrackAlgorithmError::Unknown); }
        let chosen = match version {
            Some(version) => matching.iter().find(|entry| entry.id.version == version).copied().ok_or(TrackAlgorithmError::Unknown)?,
            None => {
                let usable: Vec<&AlgorithmEntry> = matching.iter().copied().filter(|entry| entry.enabled && entry.factory.is_some()).collect();
                match usable.iter().max_by_key(|entry| entry.id.version) {
                    Some(entry) => *entry,
                    None if matching.iter().any(|entry| entry.enabled) => return Err(TrackAlgorithmError::Unavailable),
                    None => return Err(TrackAlgorithmError::Disabled),
                }
            }
        };
        if !chosen.enabled { return Err(TrackAlgorithmError::Disabled); }
        if chosen.factory.is_none() { return Err(TrackAlgorithmError::Unavailable); }
        Ok(ResolvedAlgorithm { id: chosen.id.clone() })
    }

    pub(crate) fn default_resolved(&self) -> Result<ResolvedAlgorithm, TrackAlgorithmError> {
        self.resolve(&self.default_id.name, Some(self.default_id.version))
    }

    pub(crate) fn instantiate(&self, id: &TrackAlgorithmId) -> Result<(Box<dyn crate::tracking::Predictor>, Arc<AtomicBool>), TrackAlgorithmError> {
        let entry = self.entries.iter().find(|entry| &entry.id == id).ok_or(TrackAlgorithmError::Unknown)?;
        if !entry.enabled { return Err(TrackAlgorithmError::Disabled); }
        let factory = entry.factory.as_ref().ok_or(TrackAlgorithmError::Unavailable)?;
        if !entry.live.load(Ordering::SeqCst) { return Err(TrackAlgorithmError::Disabled); }
        Ok((factory(), entry.live.clone()))
    }

    pub(crate) fn register_trusted(&mut self, id: TrackAlgorithmId, factory: TrackPredictorFactory) -> Result<(), RegisterAlgorithmError> {
        if !valid_algorithm_name(&id.name) || id.version == 0 { return Err(RegisterAlgorithmError::InvalidId); }
        // Reserved builtin ids belong to the host's builtin implementations
        // regardless of what metadata config claimed; trusted Rust cannot
        // attach a replacement factory to last_position@1 / constant_velocity@1.
        if is_builtin_algorithm(&id.name, id.version) { return Err(RegisterAlgorithmError::BuiltinConflict); }
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            if entry.kind == TrackAlgorithmKind::Builtin { return Err(RegisterAlgorithmError::BuiltinConflict); }
            if entry.factory.is_some() { return Err(RegisterAlgorithmError::AlreadyRegistered); }
            entry.factory = Some(factory);
            if entry.enabled { entry.live.store(true, Ordering::SeqCst); }
            return Ok(());
        }
        self.entries.push(AlgorithmEntry { id, kind: TrackAlgorithmKind::TrustedRust, enabled: true, factory: Some(factory), live: Arc::new(AtomicBool::new(true)) });
        Ok(())
    }

    /// Disabling revokes the live token captured by existing bindings; enabling
    /// mints a new token, so an old reference never silently revives.
    pub(crate) fn set_enabled(&mut self, name: &str, version: u32, enabled: bool) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id.name == name && entry.id.version == version) else { return false; };
        if entry.enabled == enabled { return true; }
        if enabled && entry.factory.is_none() { return false; }
        entry.enabled = enabled;
        if enabled { entry.live = Arc::new(AtomicBool::new(true)); } else { entry.live.store(false, Ordering::SeqCst); }
        true
    }

    /// Remove a version. Every existing binding's live token is invalidated;
    /// removal is permanent for existing references even if a new version with
    /// the same id is registered later (that creates a fresh token).
    pub(crate) fn remove(&mut self, name: &str, version: u32) -> bool {
        let Some(index) = self.entries.iter().position(|entry| entry.id.name == name && entry.id.version == version) else { return false; };
        let entry = self.entries.remove(index);
        entry.live.store(false, Ordering::SeqCst);
        true
    }
}

impl Host {
    /// Trusted host-code registration of a reviewed Predictor factory.
    /// JSON configuration can declare the metadata entry (kind=trusted_rust)
    /// but cannot supply this factory. Registering an id absent from JSON
    /// publishes a new enabled trusted_rust entry; registering an id declared
    /// trusted_rust attaches its factory. Builtin ids cannot be replaced.
    pub fn register_tracking_algorithm<F>(&mut self, name: &str, version: u32, factory: F) -> Result<(), RegisterAlgorithmError>
    where F: Fn() -> Box<dyn crate::tracking::Predictor> + Send + Sync + 'static {
        self.tracking.register_trusted(TrackAlgorithmId::new(name, version), Arc::new(factory))
    }

    /// Enable or disable one declared algorithm version. Returns false for an
    /// unknown id or when enabling a trusted entry without a factory.
    pub fn set_tracking_algorithm_enabled(&mut self, name: &str, version: u32, enabled: bool) -> bool {
        self.tracking.set_enabled(name, version, enabled)
    }

    /// Remove one algorithm version from the live registry. New calls can no
    /// longer select it and old TrackRefs fail their commit-time live check.
    pub fn remove_tracking_algorithm(&mut self, name: &str, version: u32) -> bool {
        self.tracking.remove(name, version)
    }

    /// Metadata of every declared algorithm version (no factory contents).
    pub fn tracking_algorithms(&self) -> Vec<TrackAlgorithmDescriptor> { self.tracking.descriptors() }

    /// Names currently visible to a model caller in the dynamic track schema:
    /// enabled, with a trusted factory, and only while the caller Trigger and
    /// the track tool Trigger hold VIEW|HID|RUN.
    pub(crate) fn tracking_visible_names_for(&self, source: Handle) -> Vec<String> {
        let kernel = self.harness.kernel();
        let caller_ok = kernel.permits(source, Rights::VIEW | Rights::HID | Rights::RUN);
        let tool_ok = self.tool_handle(super::program::tools::TRACK_SIGNAL).is_some_and(|tool| kernel.permits(tool, Rights::VIEW | Rights::HID | Rights::RUN));
        if !caller_ok || !tool_ok { return Vec::new(); }
        self.tracking.visible_names()
    }

    /// All enabled, host-attached names (metadata view; no caller filter).
    pub fn tracking_algorithm_names(&self) -> Vec<String> { self.tracking.visible_names() }
}
