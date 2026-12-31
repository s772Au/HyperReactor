//! Host built-in tool programs and the state they need.
//!
//! Two programs live in the host itself, so a model round can express the two
//! intents the kernel only serves to a program round:
//!
//! * `any_click::click` — [`Kernel::program_any_click_dynamic`]: the member is
//!   chosen when the pointer is reserved, deduplicated by task key and
//!   consumed only after the host confirms the effect.
//! * `track_click::click` — [`Kernel::program_track_click`]: the click follows
//!   a tracked target and is refused when the target is gone.
//!
//! Each is bound to a signal-sourced tool Trigger (`any`, `track`). A caller
//! reaches them through [`Host::signal_tool`], which checks the caller's
//! capabilities, grants the call and carries the payload and the reply.
use super::{Body, EntrySpec, HostCall, HostFn, HostResult, ProgramRegistry, ProgramSpec};
use crate::{
    Handle, Rights,
    adapter,
    frames::FramePool,
    host::Host,
    programs::{Limits, Policy},
    roi::Roi,
    targets::{
        self, AnyMatching, Candidate, Disposition, LedgerLimits, Member, Observation,
        QuarantinedMember, Scene, TargetSet, TaskKey,
    },
    tools::{Status, Stream},
    tracking::{Identity, TrackRef},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

/// Revision id of the `any_click` tool program.
pub const ANY_PROGRAM: u64 = 1 << 62;
/// Revision id of the `track_click` tool program.
pub const TRACK_PROGRAM: u64 = 1 << 61;
/// Signal name of the any-click tool Trigger.
pub const ANY_SIGNAL: &str = "any";
/// Signal name of the track-click tool Trigger.
pub const TRACK_SIGNAL: &str = "track";

/// The candidates the device listed, as the dynamic target set reads them.
/// The metadata stays in this same published value as the members: a selector
/// is always matched against one version of both, never against a stale copy.
/// Where one published candidate observation came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateOrigin {
    /// The device adapter's DOM listing (`candidates` request).
    AdapterDom,
    /// A trusted vision program's published observation.
    VisionProgram,
    /// Host/test injection through `ToolState::set_candidates`.
    Injected,
}

impl CandidateOrigin {
    pub const fn name(self) -> &'static str {
        match self {
            Self::AdapterDom => "adapter_dom",
            Self::VisionProgram => "vision_program",
            Self::Injected => "injected",
        }
    }
}

/// Everything one adapter `candidates` reply states about the scene it was
/// read in, already checked against the host's current scene by the caller.
#[derive(Debug, Clone)]
pub struct CandidateObservation {
    pub items: Vec<adapter::Candidate>,
    /// Page/application instance that issued the ids.
    pub namespace: u64,
    pub epoch: u64,
    pub revision: u64,
    /// Host monotonic microseconds of the listing (adapter clock, mapped).
    pub captured_us: u64,
    /// Device pixel ratio that maps the CSS boxes to physical pixels.
    pub dpr: f64,
    /// Viewport at listing time (CSS pixels plus dpr).
    pub viewport: adapter::Viewport,
    /// The rectangle actually listed, in viewport CSS pixels.
    pub roi: Option<adapter::Rect>,
    /// Monotonic request sequence issued by the host.
    pub request: u64,
    /// Host scene generation the request belonged to.
    pub generation: u64,
    /// The Trigger whose VIEW/HID authorized the listing (tool Trigger).
    pub issuer: Option<Handle>,
    /// Rights a reader/issuer must still hold for this observation to be used.
    pub required: Rights,
    pub origin: CandidateOrigin,
}

#[derive(Debug, Clone)]
pub struct CandidateSnapshot {
    pub scene: Scene,
    pub version: u64,
    pub captured_us: u64,
    pub members: Vec<Member>,
    /// Raw adapter candidates of this version, including their kind/label.
    pub items: Vec<adapter::Candidate>,
    /// Scene revision inside the epoch at listing time.
    pub revision: u64,
    /// Device pixel ratio used to convert the CSS items into physical members.
    pub dpr: f64,
    /// Viewport and listed rectangle in CSS pixels.
    pub viewport: Option<adapter::Viewport>,
    pub roi: Option<adapter::Rect>,
    pub origin: CandidateOrigin,
    pub request: u64,
    /// Host scene generation when the listing was requested.
    pub generation: u64,
    /// Trigger whose authorization scoped the listing.
    pub issuer: Option<Handle>,
    pub required: Rights,
}

impl Default for CandidateSnapshot {
    fn default() -> Self {
        Self {
            scene: Scene {
                namespace: 0,
                epoch: 0,
            },
            version: 0,
            captured_us: 0,
            members: Vec::new(),
            items: Vec::new(),
            revision: 0,
            dpr: 1.0,
            viewport: None,
            roi: None,
            origin: CandidateOrigin::Injected,
            request: 0,
            generation: 0,
            issuer: None,
            required: Rights::VIEW | Rights::HID,
        }
    }
}

impl CandidateSnapshot {
    /// Candidates of one adapter reply, converted to physical pixels.
    pub fn from_adapter(
        items: &[adapter::Candidate],
        scene: Scene,
        version: u64,
        captured_us: u64,
        dpr: f64,
    ) -> Self {
        let members = items
            .iter()
            .filter_map(|item| {
                let (x, w) = candidate_span(item.x, item.w, dpr)?;
                let (y, h) = candidate_span(item.y, item.h, dpr)?;
                let bounds = Roi::new(x, y, w, h)?;
                Some(Member {
                    id: Identity {
                        namespace: scene.namespace,
                        object: item.object_id,
                        generation: item.generation,
                    },
                    bounds,
                    visible: true,
                })
            })
            .collect();
        Self {
            scene,
            version,
            captured_us,
            members,
            items: items.to_vec(),
            revision: 0,
            dpr,
            viewport: None,
            roi: None,
            origin: CandidateOrigin::Injected,
            request: 0,
            generation: 0,
            issuer: None,
            required: Rights::VIEW | Rights::HID,
        }
    }

    /// Build one complete version from one validated observation: members,
    /// metadata, source, authorization and version all enter the published
    /// value together. Returns `None` when any item does not scale to a valid
    /// physical rectangle, so a malformed listing cannot split metadata from
    /// membership.
    pub fn from_observation(observation: &CandidateObservation, version: u64) -> Option<Self> {
        let scene = Scene {
            namespace: observation.namespace,
            epoch: observation.epoch,
        };
        let mut snapshot = Self::from_adapter(
            &observation.items,
            scene,
            version,
            observation.captured_us,
            observation.dpr,
        );
        let viewport = observation.viewport;
        let region = Roi::new(
            0, 0, scale_u32(viewport.w, viewport.dpr)?, scale_u32(viewport.h, viewport.dpr)?,
        )?;
        if observation.items.len() != snapshot.members.len() {
            return None;
        }
        // The CSS listing has already been checked against its requested ROI.
        // A viewport that rounds down has one fewer addressable device column
        // or row than the CSS interval alone would allow.
        for member in &mut snapshot.members {
            member.bounds = region.intersection(member.bounds)?;
        }
        snapshot.revision = observation.revision;
        snapshot.viewport = Some(observation.viewport);
        snapshot.roi = observation.roi;
        snapshot.origin = observation.origin;
        snapshot.request = observation.request;
        snapshot.generation = observation.generation;
        snapshot.issuer = observation.issuer;
        snapshot.required = observation.required;
        Some(snapshot)
    }
}

/// Why a candidate observation was not published. None of these replace an
/// existing newer snapshot with an older one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateReject {
    StaleRequest { seen: u64, got: u64 },
    StaleCapture { seen: u64, got: u64 },
    VersionMoved { seen: u64, got: u64 },
    GenerationMoved { seen: u64, got: u64 },
    BadEpoch { epoch: u64, expected: u64 },
    BadGeometry(String),
    Malformed(String),
    Unauthorized,
}

impl CandidateReject {
    pub fn code(&self) -> &'static str {
        match self {
            Self::StaleRequest { .. } => "stale_request",
            Self::StaleCapture { .. } => "stale_capture",
            Self::VersionMoved { .. } => "version_moved",
            Self::GenerationMoved { .. } => "generation_moved",
            Self::BadEpoch { .. } => "bad_epoch",
            Self::BadGeometry(_) => "bad_geometry",
            Self::Malformed(_) => "malformed",
            Self::Unauthorized => "unauthorized",
        }
    }
    pub fn detail(&self) -> String {
        match self {
            Self::StaleRequest { seen, got } => format!("candidate request {got} is older than accepted request {seen}"),
            Self::StaleCapture { seen, got } => format!("candidate capture {got} is older than published capture {seen}"),
            Self::VersionMoved { seen, got } => format!("candidate version {got} is already invalidated (current {seen})"),
            Self::GenerationMoved { seen, got } => format!("candidate generation {got} is older than scene generation {seen}"),
            Self::BadEpoch { epoch, expected } => format!("candidate epoch {epoch} does not match the current scene epoch {expected}"),
            Self::BadGeometry(detail) => format!("candidate geometry is unusable: {detail}"),
            Self::Malformed(detail) => detail.clone(),
            Self::Unauthorized => "the candidate issuer lacks view or hid".to_owned(),
        }
    }
}

/// Longest selector allowlist accepted by one call.
const MAX_SELECTOR_IDS: usize = 256;

/// One validated selector. Missing means the whole current visible set;
/// present means a non-empty intersection of every field the caller gave.
/// Unknown fields, empty objects, empty collections, duplicates and wrong
/// types are refused instead of degrading to no restriction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    ids: Option<Vec<u64>>,
    kind: Option<String>,
    label: Option<String>,
}

impl Selector {
    /// Parse the optional selector value from the tool payload.
    pub fn parse(value: Option<&Value>) -> Result<Self, String> {
        let Some(value) = value else {
            return Ok(Self {
                ids: None,
                kind: None,
                label: None,
            });
        };
        let Some(object) = value.as_object() else {
            return Err("selector must be an object".to_owned());
        };
        if object.is_empty() {
            return Err("selector is empty; omit it to use the whole set".to_owned());
        }
        let mut selector = Self {
            ids: None,
            kind: None,
            label: None,
        };
        for (key, value) in object {
            match key.as_str() {
                "ids" => {
                    let Some(array) = value.as_array() else {
                        return Err("selector.ids must be an array of positive integers".to_owned());
                    };
                    if array.is_empty() {
                        return Err("selector.ids must not be empty".to_owned());
                    }
                    if array.len() > MAX_SELECTOR_IDS {
                        return Err(format!(
                            "selector.ids holds at most {MAX_SELECTOR_IDS} entries"
                        ));
                    }
                    let mut ids = Vec::with_capacity(array.len());
                    let mut seen = (array.len() > 8)
                        .then(|| std::collections::HashSet::with_capacity(array.len()));
                    for id in array {
                        let Some(id) = id.as_u64().filter(|id| *id > 0) else {
                            return Err(
                                "selector.ids must hold positive integers".to_owned()
                            );
                        };
                        let dup = match seen.as_mut() {
                            Some(set) => !set.insert(id),
                            None => ids.contains(&id),
                        };
                        if dup {
                            return Err(format!("selector.ids repeats object {id}"));
                        }
                        ids.push(id);
                    }
                    selector.ids = Some(ids);
                }
                "kind" => {
                    let Some(kind) = value.as_str().filter(|kind| !kind.is_empty()) else {
                        return Err("selector.kind must be a non-empty string".to_owned());
                    };
                    selector.kind = Some(kind.to_owned());
                }
                "label" => {
                    let Some(label) = value.as_str().filter(|label| !label.is_empty()) else {
                        return Err("selector.label must be a non-empty string".to_owned());
                    };
                    selector.label = Some(label.to_owned());
                }
                other => {
                    return Err(format!("selector field `{other}` is not supported"));
                }
            }
        }
        Ok(selector)
    }

    pub(in crate::host) fn from_parts(
        ids: Option<Vec<u64>>,
        kind: Option<String>,
        label: Option<String>,
    ) -> Result<Self, String> {
        let mut map = serde_json::Map::new();
        if let Some(ids) = ids {
            map.insert("ids".to_owned(), json!(ids));
        }
        if let Some(kind) = kind {
            map.insert("kind".to_owned(), json!(kind));
        }
        if let Some(label) = label {
            map.insert("label".to_owned(), json!(label));
        }
        if map.is_empty() {
            Self::parse(None)
        } else {
            Self::parse(Some(&Value::Object(map)))
        }
    }

    pub fn is_unrestricted(&self) -> bool {
        self.ids.is_none() && self.kind.is_none() && self.label.is_none()
    }

    /// Whether one metadata record meets every condition of the selector.
    pub fn matches(&self, item: &adapter::Candidate) -> bool {
        self.ids
            .as_ref()
            .is_none_or(|ids| ids.contains(&item.object_id))
            && self
                .kind
                .as_ref()
                .is_none_or(|kind| item.kind == *kind)
            && self
                .label
                .as_ref()
                .is_none_or(|label| item.label.contains(label))
    }
}

/// All integer device points that the bridge maps into [start, start + len).
fn candidate_span(start: i32, len: u32, dpr: f64) -> Option<(i32, u32)> {
    if !dpr.is_finite() || dpr <= 0.0 {
        return None;
    }
    // Find the first device point at or beyond each CSS edge. Compare using
    // the bridge's division: e.g. 33 / 1.1 is slightly below 30.
    let edge = |css: f64| {
        let nearest = (css * dpr).round();
        let first = if nearest / dpr < css { nearest + 1.0 } else { nearest };
        (first >= f64::from(i32::MIN) && first <= f64::from(i32::MAX) + 1.0)
            .then_some(first as i64)
    };
    let lo = edge(f64::from(start))?;
    let hi = edge(f64::from(start) + f64::from(len))?;
    (hi > lo).then_some((i32::try_from(lo).ok()?, u32::try_from(hi - lo).ok()?))
}

fn scale_u32(value: u32, dpr: f64) -> Option<u32> {
    let scaled = (f64::from(value) * dpr).round();
    (scaled >= 1.0 && scaled <= f64::from(u32::MAX)).then_some(scaled as u32)
}

/// Everything the tool programs need from the host.
#[derive(Default)]
pub struct ToolState {
    /// Tool Trigger handles by signal name.
    pub(crate) handles: BTreeMap<String, Handle>,
    /// The single dynamic target set and ledger every any-click arbitrates
    /// against. Selectors restrict one grant; they never create another
    /// ledger, so different selectors and rounds still share one task.
    any_set: Option<Arc<TargetSet>>,
    candidates: Arc<Mutex<Option<CandidateSnapshot>>>,
    /// Primary/default tracked targets by name, owned by the track tool Trigger.
    tracks: BTreeMap<String, TrackRef>,
    /// Additional on-demand algorithm variants for the same configured track
    /// name, keyed by (binding name, algorithm name, algorithm version). The
    /// primary binding stays addressable via track() for legacy callers; a
    /// selected algorithm never mutates or replaces another binding.
    algorithm_tracks: BTreeMap<String, Vec<(String, u32, TrackRef)>>,
    /// The view pool a tracked click validates against.
    view: Option<Arc<Mutex<FramePool>>>,
    /// Viewport bounds (CSS/viewport coordinates) the current view pool was
    /// created for. A resize, DPR-driven ROI change or different ROI replaces
    /// the pool (new pool id, no old frames) instead of silently reusing it.
    view_bounds: Option<Roi>,
    /// Any-click streams waiting for the host's receipt. Each entry remembers
    /// the exact set that issued the lease, its task and the stream.
    pending_any: Vec<PendingAny>,
    /// Monotonic version of the candidate observations.
    version: u64,
    /// Highest candidate request sequence whose reply was published.
    accepted_request: u64,
    /// Highest capture instant published or invalidated, so a late reply from
    /// an earlier capture can never become the current observation.
    captured_watermark: u64,
    /// Newest host scene generation published or invalidated.
    last_generation: u64,
    /// Number of times a published snapshot was withdrawn.
    invalidations: u64,
    /// Why the last snapshot was withdrawn.
    last_invalidation: Option<String>,
}

struct PendingAny {
    stream: Stream,
    set: Arc<TargetSet>,
    task: TaskKey,
}

impl std::fmt::Debug for ToolState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolState")
            .field("handles", &self.handles)
            .field("tracks", &self.tracks.keys().collect::<Vec<_>>())
            .field("pending_any", &self.pending_any.len())
            .finish()
    }
}

impl ToolState {
    pub fn new() -> Self {
        Self::default()
    }

    /// The any-click set, created on first use over the whole viewport.
    /// Later calls return the same set and its one ledger, updating the
    /// region and snapshot age in place when either parameter changed.
    fn build_any_set(&self, region: Roi, max_age_us: u64) -> Arc<TargetSet> {
        let candidates = self.candidates.clone();
        let source = move |_now: u64| -> Option<Observation> {
            let guard = candidates.lock().unwrap_or_else(PoisonError::into_inner);
            let snapshot = guard.as_ref()?;
            Some(Observation {
                scene: snapshot.scene,
                version: snapshot.version,
                captured_us: snapshot.captured_us,
                members: snapshot.members.clone(),
            })
        };
        let set = TargetSet::with_source(
            region,
            max_age_us,
            source,
            LedgerLimits::new(2_000_000, 60_000_000),
        )
        .unwrap_or_else(|| TargetSet::new(region, max_age_us));
        Arc::new(set)
    }

    pub fn any_set(&mut self, region: Roi, max_age_us: u64) -> Arc<TargetSet> {
        if let Some(set) = &self.any_set {
            set.reconfigure(region, max_age_us);
            return set.clone();
        }
        let set = self.build_any_set(region, max_age_us);
        self.any_set = Some(set.clone());
        set
    }

    /// Export the bounded recovery-fence snapshot for this host's one dynamic
    /// AnyMatching ledger. `None` means no Any set exists or it holds nothing.
    pub(crate) fn export_any_fences(
        &self,
        captured_us: u64,
    ) -> Result<Option<crate::checkpoint::AnyFenceCheckpoint>, String> {
        self.any_set
            .as_ref()
            .map_or(Ok(None), |set| set.checkpoint_export(captured_us))
    }

    /// Restore recovered AnyMatching fences into a fresh set before the first
    /// scene/candidate observation. Until that first scene sync reconfigures the
    /// real viewport/age, the set uses the full coordinate range; no observation
    /// exists yet, so the placeholder cannot select a member.
    pub(crate) fn restore_any_fences(
        &mut self,
        snapshot: Option<&crate::checkpoint::AnyFenceCheckpoint>,
        max_age_us: u64,
    ) -> Result<(), String> {
        let Some(snapshot) = snapshot else {
            return Ok(());
        };
        snapshot.validate()?;
        if snapshot.tasks.is_empty() && snapshot.pending.is_empty() {
            return Ok(());
        }
        if self.any_set.is_some() {
            return Err("AnyMatching checkpoint fences cannot replace an existing ledger".to_owned());
        }
        let set = self.build_any_set(crate::targets::unrestricted_region(), max_age_us);
        set.checkpoint_restore(snapshot)?;
        self.any_set = Some(set);
        Ok(())
    }

    /// Sync an already-created any-click set with the host's current viewport
    /// and age after a scene identity change, without creating one early.
    pub(crate) fn sync_any_set(&mut self, region: Roi, max_age_us: u64) {
        if let Some(set) = &self.any_set {
            set.reconfigure(region, max_age_us);
        }
    }

    /// The one host-owned dynamic set, if an any-click has created it. Lifecycle
    /// housekeeping uses this clone and never creates or replaces the ledger.
    pub(crate) fn any_lifecycle_set(&self) -> Option<Arc<TargetSet>> {
        self.any_set.clone()
    }

    /// Current quarantine entries across the shared lifecycle set only.
    pub(crate) fn any_quarantine_entries(&self) -> Vec<(TaskKey, QuarantinedMember)> {
        self.any_set
            .as_ref()
            .map_or_else(Vec::new, |set| set.quarantine_entries())
    }

    /// New quarantine transitions since the previous drain, in transition order.
    pub(crate) fn take_any_quarantine_notices(&self) -> Vec<(TaskKey, QuarantinedMember)> {
        self.any_set
            .as_ref()
            .map_or_else(Vec::new, |set| set.take_quarantine_notices())
    }

    /// Close the active dynamic scene after the Host observed an epoch change.
    pub(crate) fn seal_any_scene(&mut self, now: u64) {
        if let Some(set) = &self.any_set {
            let _ = set.seal_scene(now);
        }
    }

    /// Next future expiry/task-TTL deadline for the host wake-up computation.
    pub(crate) fn next_any_wake_us(&self, now: u64) -> Option<u64> {
        self.any_set
            .as_ref()
            .and_then(|set| set.next_deadline_us(now))
    }

    /// The one shared any-click set and ledger, for reading stats or issuing
    /// grants directly. Selectors are applied by the tool entry per call via
    /// `TargetSet::grant_where`; they are not properties of the set itself.
    pub fn shared_any_set(&mut self, region: Roi, max_age_us: u64) -> Arc<TargetSet> {
        self.any_set(region, max_age_us)
    }

    /// Backwards-compatible name used by the original audit probes to read
    /// statistics for a selector call. It deliberately returns the shared,
    /// unrestricted set: it does NOT restrict members by `selector`, because
    /// a selector is a per-grant filter on the single task ledger and cannot
    /// be represented by a separate set without splitting consumption. Use
    /// `shared_any_set` (or `any_set`) for stats and reach the filtered path
    /// through the `any` tool entry / `TargetSet::grant_where`.
    #[deprecated(
        note = "any_set_for ignores its selector argument; use shared_any_set for ledger statistics"
    )]
    pub fn any_set_for(
        &mut self,
        _selector: Option<&Value>,
        region: Roi,
        max_age_us: u64,
    ) -> Arc<TargetSet> {
        self.shared_any_set(region, max_age_us)
    }

    /// Replace the candidate observation directly (host/test injection path).
    /// The version never rewinds. Production adapter replies go through
    /// `publish_candidates`, which additionally validates request order,
    /// capture age, epoch, geometry and authorization before publishing.
    pub fn set_candidates(
        &mut self,
        items: &[adapter::Candidate],
        scene: Scene,
        captured_us: u64,
        dpr: f64,
    ) {
        self.version = self.version.saturating_add(1);
        let snapshot =
            CandidateSnapshot::from_adapter(items, scene, self.version, captured_us, dpr);
        self.captured_watermark = self.captured_watermark.max(captured_us);
        *self.candidates.lock().unwrap_or_else(PoisonError::into_inner) = Some(snapshot);
    }

    /// Atomically validate and publish one candidate observation. The whole
    /// snapshot (metadata, members, source, scope, generation and version) is
    /// built before the lock is taken and swapped in as one value, so a reader
    /// never sees metadata from one version with members from another.
    ///
    /// Monotonicity is enforced here as a second line behind the host: an old
    /// request sequence, an old capture time, a moved generation or a
    /// malformed/out-of-ROI/wrong-epoch item is refused and leaves the current
    /// snapshot untouched. The version only advances on an accepted publish or
    /// an explicit invalidation.
    pub fn publish_candidates(
        &mut self,
        observation: &CandidateObservation,
    ) -> Result<u64, CandidateReject> {
        if observation.request == 0 {
            return Err(CandidateReject::Malformed(
                "a published candidate observation needs a non-zero request sequence".to_owned(),
            ));
        }
        if observation.request <= self.accepted_request {
            return Err(CandidateReject::StaleRequest {
                seen: self.accepted_request,
                got: observation.request,
            });
        }
        if observation.captured_us < self.captured_watermark {
            return Err(CandidateReject::StaleCapture {
                seen: self.captured_watermark,
                got: observation.captured_us,
            });
        }
        if observation.generation < self.last_generation {
            return Err(CandidateReject::GenerationMoved {
                seen: self.last_generation,
                got: observation.generation,
            });
        }
        if !observation.dpr.is_finite() || observation.dpr <= 0.0 || observation.dpr != observation.viewport.dpr {
            return Err(CandidateReject::BadGeometry(format!(
                "dpr {} must be positive, finite and match the listing viewport",
                observation.dpr
            )));
        }
        let viewport = observation.viewport;
        if viewport.w == 0 || viewport.h == 0 {
            return Err(CandidateReject::BadGeometry(
                "viewport has a zero dimension".to_owned(),
            ));
        }
        if observation.items.len() > 128 {
            return Err(CandidateReject::Malformed(format!(
                "{} candidates exceed the listing limit of 128",
                observation.items.len()
            )));
        }
        let clip = observation.roi.unwrap_or(adapter::Rect {
            x: 0,
            y: 0,
            width: viewport.w,
            height: viewport.h,
        });
        if clip.x < 0
            || clip.y < 0
            || clip.width == 0
            || clip.height == 0
            || i64::from(clip.x) + i64::from(clip.width) > i64::from(viewport.w)
            || i64::from(clip.y) + i64::from(clip.height) > i64::from(viewport.h)
        {
            return Err(CandidateReject::BadGeometry(format!(
                "listing rectangle {}x{} at {},{} lies outside the {}x{} viewport",
                clip.width, clip.height, clip.x, clip.y, viewport.w, viewport.h
            )));
        }
        let mut ids =
            (observation.items.len() > 8).then(|| std::collections::HashSet::with_capacity(observation.items.len()));
        for (idx, item) in observation.items.iter().enumerate() {
            let duplicate = match ids.as_mut() {
                Some(set) => !set.insert(item.object_id),
                None => observation.items[..idx]
                    .iter()
                    .any(|prev| prev.object_id == item.object_id),
            };
            if item.object_id == 0 || duplicate {
                return Err(CandidateReject::Malformed(format!(
                    "candidate object id {} is zero or repeated",
                    item.object_id
                )));
            }
            if item.generation != observation.epoch {
                return Err(CandidateReject::BadEpoch {
                    epoch: item.generation,
                    expected: observation.epoch,
                });
            }
            if item.w == 0
                || item.h == 0
                || item.x < clip.x
                || item.y < clip.y
                || i64::from(item.x) + i64::from(item.w) > i64::from(clip.x) + i64::from(clip.width)
                || i64::from(item.y) + i64::from(item.h) > i64::from(clip.y) + i64::from(clip.height)
            {
                return Err(CandidateReject::BadGeometry(format!(
                    "candidate {} box {},{} {}x{} is outside the listed rectangle {},{} {}x{}",
                    item.object_id, item.x, item.y, item.w, item.h, clip.x, clip.y, clip.width, clip.height
                )));
            }
        }
        let version = self.version.saturating_add(1);
        let Some(snapshot) = CandidateSnapshot::from_observation(observation, version) else {
            return Err(CandidateReject::BadGeometry(
                "an item does not scale to a valid physical rectangle".to_owned(),
            ));
        };
        // All checks passed: one swap publishes the complete new version.
        *self.candidates.lock().unwrap_or_else(PoisonError::into_inner) = Some(snapshot);
        self.version = version;
        self.accepted_request = observation.request;
        self.captured_watermark = observation.captured_us;
        self.last_generation = self.last_generation.max(observation.generation);
        Ok(version)
    }

    /// Withdraw the published snapshot because its scene, revision, authority
    /// or device connection is no longer valid. Every reservation still
    /// holding a lease observes `None` at final validation and is refused.
    /// Returns true when a snapshot was present.
    pub fn invalidate_candidates(&mut self, reason: &str, generation: u64) -> bool {
        let removed = self
            .candidates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .is_some();
        if removed {
            // A newer version number means no old lease or selector check can
            // match anything again until a fresh observation is published.
            self.version = self.version.saturating_add(1);
        }
        self.last_generation = self.last_generation.max(generation);
        self.invalidations = self.invalidations.saturating_add(1);
        self.last_invalidation = Some(reason.to_owned());
        removed
    }

    /// Number of snapshot withdrawals and the last reason.
    pub fn candidate_invalidations(&self) -> (u64, Option<&str>) {
        (self.invalidations, self.last_invalidation.as_deref())
    }


    pub fn candidates(&self) -> Option<CandidateSnapshot> {
        self.candidates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The shared cell the any-click check reads.
    pub fn candidate_cell(&self) -> Arc<Mutex<Option<CandidateSnapshot>>> {
        self.candidates.clone()
    }

    /// Bind a tracked target to a name. The reference must be owned by the
    /// track tool Trigger: the kernel refuses a reference of another owner.
    pub fn bind_track(&mut self, name: impl Into<String>, track: TrackRef) {
        self.tracks.insert(name.into(), track);
    }

    pub fn track(&self, name: &str) -> Option<TrackRef> {
        self.tracks.get(name).cloned()
    }

    /// Publish an algorithm-specific binding for a configured track name.
    pub fn bind_track_algorithm(&mut self, name: &str, algorithm: &crate::host::tracking::TrackAlgorithmId, track: TrackRef) {
        if let Some(entries) = self.algorithm_tracks.get_mut(name) {
            if let Some((_, _, slot)) = entries
                .iter_mut()
                .find(|(algo, ver, _)| algo == &algorithm.name && *ver == algorithm.version)
            {
                *slot = track;
            } else {
                entries.push((algorithm.name.clone(), algorithm.version, track));
            }
        } else {
            self.algorithm_tracks.insert(
                name.to_owned(),
                vec![(algorithm.name.clone(), algorithm.version, track)],
            );
        }
    }

    /// The binding for exactly this chosen algorithm. A primary binding whose
    /// metadata says it uses this algorithm is also returned; a different or
    /// legacy (metadata-free) primary is never silently substituted.
    pub fn track_for_algorithm(&self, name: &str, algorithm: &crate::host::tracking::TrackAlgorithmId) -> Option<TrackRef> {
        if let Some(track) = self
            .algorithm_tracks
            .get(name)
            .and_then(|entries| {
                entries.iter().find_map(|(algo, ver, track)| {
                    (algo == &algorithm.name && *ver == algorithm.version && track.algorithm_is_live())
                        .then_some(track)
                })
            })
        {
            return Some(track.clone());
        }
        self.tracks.get(name).filter(|track| track.algorithm().as_ref() == Some(algorithm) && track.algorithm_is_live()).cloned()
    }

    /// The metadata-free primary binding created by old manual bind_track
    /// callers. Used only for the default algorithm compatibility path.
    pub fn legacy_track(&self, name: &str) -> Option<TrackRef> {
        self.tracks.get(name).filter(|track| track.algorithm().is_none()).cloned()
    }

    /// Remove every binding for a configured name (all algorithms). Used by
    /// scene resets and explicit unbind_track compatibility calls.
    pub fn unbind_track(&mut self, name: &str) {
        self.tracks.remove(name);
        self.algorithm_tracks.remove(name);
    }

    /// Revocation cleanup: remove only bindings for this algorithm id whose
    /// own live token is already dead. A newer live binding for the same
    /// (name, algorithm) that replaced the revoked one (for example after a
    /// fast disable→re-enable before the next vision frame) is never removed
    /// by cleanup of the older tracker.
    pub fn unbind_track_revoked(&mut self, name: &str, algorithm: &crate::host::tracking::TrackAlgorithmId) {
        if let Some(entries) = self.algorithm_tracks.get_mut(name) {
            entries.retain(|(algo, ver, track)| {
                !(algo == &algorithm.name && *ver == algorithm.version && !track.algorithm_is_live())
            });
            if entries.is_empty() {
                self.algorithm_tracks.remove(name);
            }
        }
        if self.tracks.get(name).is_some_and(|track| track.algorithm().as_ref() == Some(algorithm) && !track.algorithm_is_live()) {
            self.tracks.remove(name);
        }
    }

    /// Remove only one chosen algorithm's binding (or the primary legacy slot
    /// when algorithm is None); other algorithm variants stay untouched.
    pub fn unbind_track_exact(&mut self, name: &str, algorithm: Option<&crate::host::tracking::TrackAlgorithmId>) {
        match algorithm {
            Some(algorithm) => {
                if let Some(entries) = self.algorithm_tracks.get_mut(name) {
                    entries.retain(|(algo, ver, _)| !(algo == &algorithm.name && *ver == algorithm.version));
                    if entries.is_empty() {
                        self.algorithm_tracks.remove(name);
                    }
                }
                if self.tracks.get(name).and_then(TrackRef::algorithm).as_ref() == Some(algorithm) {
                    self.tracks.remove(name);
                }
            }
            None => { self.tracks.remove(name); }
        }
    }

    /// The view pool for exact bounds, created on first use. When the
    /// requested bounds differ from the pool currently held (viewport/DPR/ROI
    /// change), the old pool is replaced by a fresh pool with a new pool id
    /// and every bound track is removed: an old TrackRef never validates
    /// against a frame from a differently shaped view. Returns `None` when a
    /// pool cannot be allocated.
    pub fn view(&mut self, bounds: Roi) -> Option<Arc<Mutex<FramePool>>> {
        if self.view.is_none() || self.view_bounds != Some(bounds) {
            let pool = FramePool::new(bounds, 3).ok()?;
            self.view = Some(Arc::new(Mutex::new(pool)));
            self.view_bounds = Some(bounds);
            self.tracks.clear();
            self.algorithm_tracks.clear();
        }
        self.view.clone()
    }

    pub fn view_pool(&self) -> Option<Arc<Mutex<FramePool>>> {
        self.view.clone()
    }

    /// The CSS/viewport bounds the current view pool was created for, if any.
    /// A different bounds on the next view(bounds) call replaces the pool.
    pub fn view_pool_bounds(&self) -> Option<Roi> {
        self.view_bounds
    }

    /// Publish a frame into the pool created by `view(bounds)`. The copy is
    /// short and bounded by the view size. It never waits for the pool lock:
    /// if a reader holds it, the frame is dropped (returns false) and the
    /// latest published version stays. Callers publish after decoding outside
    /// any lock.
    pub fn publish_view(&self, captured_us: u64, pixels: &[u8]) -> bool {
        self.publish_view_frame(captured_us, pixels).is_some()
    }

    /// Take the reference while still holding the publication lock. A later
    /// writer cannot substitute another frame between publication and tracking.
    pub(in crate::host) fn publish_view_frame(
        &self, captured_us: u64, pixels: &[u8],
    ) -> Option<crate::frames::Frame> {
        let mut pool = self.view.as_ref()?.try_lock().ok()?;
        pool.try_publish(captured_us, |dst| {
            if dst.len() == pixels.len() {
                dst.copy_from_slice(pixels);
                Ok(())
            } else {
                Err(std::io::ErrorKind::InvalidInput.into())
            }
        }).ok()??;
        pool.latest()
    }

    /// Whether this stream is an any-click stream whose terminal receipt is
    /// still waiting to be mapped to its ledger. Other host streams (track,
    /// kernel builtins) never register here and must not be passed to
    /// `settle_any` or reported as unsettled any receipts.
    pub fn has_pending_any(&self, stream: Stream) -> bool {
        self.pending_any.iter().any(|pending| pending.stream == stream)
    }

    /// Remember which any-click stream and task belong to the exact set that
    /// issued its lease.
    pub fn track_any(&mut self, stream: Stream, set: Arc<TargetSet>, task: TaskKey) {
        debug_assert!(
            self.pending_any.iter().all(|pending| pending.stream != stream),
            "one stream has one lease"
        );
        self.pending_any.push(PendingAny { stream, set, task });
    }

    /// The host's decision on a settled any-click stream. `uncertain` says the
    /// device left the effect unknown; without it a clear failure releases the
    /// member for the policy's next attempt instead of quarantining it.
    ///
    /// Returns the ledger's actual disposition. `None` means this stream had
    /// no pending receipt (a duplicate or unknown stream); `Some(Disposition::Unknown)`
    /// or `Some(Disposition::Stale)` means the reservation was not settled in
    /// the current ledger. Neither is reported as a successful settlement.
    pub fn settle_any(
        &mut self,
        stream: Stream,
        status: Status,
        uncertain: bool,
        now: u64,
    ) -> Option<Disposition> {
        let index = self.pending_any.iter().position(|pending| pending.stream == stream)?;
        let pending = self.pending_any.remove(index);
        // The lease carries the task it was reserved under. A mismatch would
        // mean the binding was corrupted; do not settle another task's ledger.
        if pending
            .set
            .reservation(stream)
            .is_some_and(|reservation| reservation.task != pending.task)
        {
            return Some(Disposition::Unknown);
        }
        let receipt = match status {
            Status::Success => targets::Receipt::Success,
            _ if uncertain => targets::Receipt::Uncertain,
            Status::Cancelled
            | Status::Denied
            | Status::Stale
            | Status::Skipped
            | Status::ConditionFailed
            | Status::Failed => targets::Receipt::Failure,
            _ => targets::Receipt::Uncertain,
        };
        Some(pending.set.receipt(stream, receipt, now))
    }
}

/// FNV-1a of a task key string. Task keys are host-owned strings; the ledger
/// compares numbers.
pub fn task_hash(task: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in task.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The two tool programs, ready to install.
pub fn registry() -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    let limits = Limits {
        concurrency: std::num::NonZeroUsize::new(4).expect("four is not zero"),
        pending_per_trigger: std::num::NonZeroUsize::new(16).expect("sixteen is not zero"),
        default: Policy::Ordered,
        rights: Rights::ALL,
    };
    registry.install(
        ProgramSpec::new(ANY_PROGRAM, limits).entry(EntrySpec {
            name: "click".to_owned(),
            access: crate::entries::Access::Concurrent(std::num::NonZeroUsize::new(2).expect("two")),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Host(any_body()),
        }),
    );
    registry.install(
        ProgramSpec::new(TRACK_PROGRAM, limits).entry(EntrySpec {
            name: "click".to_owned(),
            access: crate::entries::Access::Concurrent(std::num::NonZeroUsize::new(2).expect("two")),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Host(track_body()),
        }),
    );
    registry
}

/// `any_click::click`: one member of the dynamic set, chosen at reservation.
pub fn any_body() -> HostFn {
    Arc::new(|host: &mut Host, call: HostCall| {
        // The caller is the kernel-authenticated sender of the call that
        // started this round. An identity named in the payload is never
        // trusted, and a round without a sender has no caller to authorize.
        let Some(caller) = call.turn.sender() else {
            return HostResult::Failed {
                turn: call.turn,
                reason: "the tool round has no authenticated caller".to_owned(),
            };
        };
        if !host.kernel().permits(caller, Rights::VIEW | Rights::HID) {
            return HostResult::Failed {
                turn: call.turn,
                reason: "the caller lacks view or hid".to_owned(),
            };
        }
        // A tool serves the model round: a program or a builtin has no reason
        // to click through the dynamic set or a tracked target.
        if host.kernel().target(caller) != Some(crate::triggers::Target::Llm) {
            return HostResult::Failed {
                turn: call.turn,
                reason: "the caller is not a model round".to_owned(),
            };
        }
        let Some(args) = call.args.clone() else {
            return HostResult::Failed {
                turn: call.turn,
                reason: "the any signal carries no payload".to_owned(),
            };
        };
        let extra_resources = match payload_extra_resources(&args) {
            Ok(classes) => classes,
            Err(reason) => {
                return HostResult::Failed {
                    turn: call.turn,
                    reason,
                };
            }
        };
        let Some(task) = args.get("task").and_then(Value::as_str) else {
            return HostResult::Failed {
                turn: call.turn,
                reason: "`task` is missing or is not a string".to_owned(),
            };
        };
        if task.is_empty() {
            return HostResult::Failed {
                turn: call.turn,
                reason: "`task` must not be empty".to_owned(),
            };
        }
        // The model-facing schema, the parser and this executor all promise
        // the same contract: exactly one member per invocation.
        if args.get("count").and_then(Value::as_u64) != Some(1) {
            return HostResult::Failed {
                turn: call.turn,
                reason: "`count` must be 1: one invocation clicks one member (multi-select is not supported)"
                    .to_owned(),
            };
        }
        let scope = match args.get("scope") {
            None => 0,
            Some(Value::Number(number)) => match number.as_u64() {
                Some(scope) => scope,
                None => {
                    return HostResult::Failed {
                        turn: call.turn,
                        reason: "`scope` must be an unsigned integer".to_owned(),
                    };
                }
            },
            Some(_) => {
                return HostResult::Failed {
                    turn: call.turn,
                    reason: "`scope` must be an unsigned integer".to_owned(),
                };
            }
        };
        let selector = match Selector::parse(args.get("selector")) {
            Ok(selector) => selector,
            Err(reason) => {
                return HostResult::Failed {
                    turn: call.turn,
                    reason: format!("invalid selector: {reason}"),
                };
            }
        };
        let source = call.turn.source();
        if !host.kernel().permits(source, Rights::VIEW | Rights::HID | Rights::RUN) {
            return HostResult::Failed {
                turn: call.turn,
                reason: "the tool Trigger lacks view, hid or run".to_owned(),
            };
        }
        let Some(region) = host.scene().viewport_roi() else {
            return HostResult::Failed {
                turn: call.turn,
                reason: "the scene has no viewport to choose from".to_owned(),
            };
        };
        // One shared set and ledger for every selector, task and round. The
        // selector only restricts the grant of this call and is evaluated on
        // the same candidate version that supplies the reserved member.
        let max_age = host.candidate_max_age_us();
        let set = host.tools_mut().any_set(region, max_age);
        let candidates = host.tools().candidate_cell();
        let grant: AnyMatching = if selector.is_unrestricted() {
            set.grant(source)
        } else {
            let candidates = candidates.clone();
            let selector = selector.clone();
            set.grant_where(source, move |candidate, version| {
                snapshot_accepts(&candidates, &selector, candidate, version)
            })
        };
        let key = TaskKey {
            scope,
            id: task_hash(task),
        };
        let check_candidates = candidates.clone();
        let check_selector = selector.clone();
        let check = move |candidate: Candidate, version: u64| -> bool {
            snapshot_accepts(&check_candidates, &check_selector, candidate, version)
        };
        let task_text = task.to_owned();
        match host
            .kernel_mut()
            .program_any_click_dynamic_leased(call.turn, &grant, key, call.now, extra_resources, check)
        {
            Ok(stream) => {
                host.tools_mut().track_any(stream, set, key);
                HostResult::Stream {
                    stream,
                    reply: Some(json!({"task": task_text, "count": 1})),
                }
            }
            Err(turn) => HostResult::Failed {
                turn,
                reason: "the any-click set refused the request".to_owned(),
            },
        }
    })
}

/// The metadata and member visibility of one candidate observation version.
/// A selector match requires both the member and its metadata to be from the
/// exact version the ledger chose (or is about to validate).
pub(in crate::host) fn snapshot_accepts(
    candidates: &Arc<Mutex<Option<CandidateSnapshot>>>,
    selector: &Selector,
    candidate: Candidate,
    version: u64,
) -> bool {
    let guard = candidates.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(snapshot) = guard.as_ref() else {
        return false;
    };
    if snapshot.version != version || snapshot.scene.namespace != candidate.id.namespace {
        return false;
    }
    let Some(item) = snapshot.items.iter().find(|item| {
        item.object_id == candidate.id.object && item.generation == candidate.id.generation
    }) else {
        return false;
    };
    selector.matches(item)
        && snapshot
            .members
            .iter()
            .any(|member| member.id == candidate.id && member.bounds == candidate.bounds && member.visible)
}

/// `track_click::click`: a click on a tracked target, validated at commit.
pub fn track_body() -> HostFn {
    Arc::new(|host: &mut Host, call: HostCall| {
        // The caller is the kernel-authenticated sender of the call that
        // started this round. An identity named in the payload is never
        // trusted, and a round without a sender has no caller to authorize.
        let Some(caller) = call.turn.sender() else {
            return HostResult::Failed {
                turn: call.turn,
                reason: "the tool round has no authenticated caller".to_owned(),
            };
        };
        if !host.kernel().permits(caller, Rights::VIEW | Rights::HID | Rights::RUN) {
            return HostResult::Failed {
                turn: call.turn,
                // Legacy reason text kept for existing callers/tests; the
                // permission check now also requires RUN for P04 selection.
                reason: "the caller lacks view or hid".to_owned(),
            };
        }
        // A tool serves the model round: a program or a builtin has no reason
        // to click through the dynamic set or a tracked target.
        if host.kernel().target(caller) != Some(crate::triggers::Target::Llm) {
            return HostResult::Failed {
                turn: call.turn,
                reason: "the caller is not a model round".to_owned(),
            };
        }
        let Some(args) = call.args.clone() else {
            return HostResult::Failed {
                turn: call.turn,
                reason: "the track signal carries no payload".to_owned(),
            };
        };
        let extra_resources = match payload_extra_resources(&args) {
            Ok(classes) => classes,
            Err(reason) => {
                return HostResult::Failed {
                    turn: call.turn,
                    reason,
                };
            }
        };
        let Some(name) = args.get("track").and_then(Value::as_str) else {
            return HostResult::Failed {
                turn: call.turn,
                reason: "`track` is missing or is not a string".to_owned(),
            };
        };
        let source = call.turn.source();
        if !host.kernel().permits(source, Rights::VIEW | Rights::HID | Rights::RUN) {
            return HostResult::Failed {
                turn: call.turn,
                reason: "the tool Trigger lacks view, hid or run".to_owned(),
            };
        }
        // P04: resolve the selected host-published algorithm from the live
        // registry BEFORE any binding/candidate lookup or device effect.
        // Unknown, wrong-case, forged-version, disabled, unavailable or
        // malformed selections are refused here and emit an audit event.
        let audit_reject = |host: &mut Host, code: &'static str, reason: String, turn: crate::Turn| {
            host.bus().emit(
                call.now,
                crate::obs::EventKind::Other("track.algorithm.rejected".to_owned()),
                Some(source),
                None,
                json!({"track": name, "code": code, "reason": reason, "caller": format!("{:?}", caller)}),
            );
            HostResult::Failed { turn, reason }
        };
        let algorithm_arg = match args.get("algorithm") {
            None => None,
            Some(value) => match value.as_str() {
                Some(name) if !name.is_empty() => Some(name),
                _ => return audit_reject(host, "malformed_algorithm", "`algorithm` must be a non-empty string".to_owned(), call.turn),
            },
        };
        let version_arg = match args.get("version") {
            None => None,
            Some(value) => match value.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n >= 1) {
                Some(version) if algorithm_arg.is_some() => Some(version),
                Some(_) => return audit_reject(host, "malformed_version", "`version` requires an explicit algorithm and must be a positive integer".to_owned(), call.turn),
                None => return audit_reject(host, "malformed_version", "`version` must be a positive integer no larger than 4294967295".to_owned(), call.turn),
            },
        };
        let resolved = match algorithm_arg {
            Some(algorithm_name) => match host.tracking.resolve(algorithm_name, version_arg) {
                Ok(resolved) => resolved,
                Err(error) => {
                    let reason = format!("tracking algorithm `{algorithm_name}`{} is not usable: {error}", version_arg.map(|v| format!("@{v}")).unwrap_or_default());
                    return audit_reject(host, error.code(), reason, call.turn);
                }
            },
            None => match host.tracking.default_resolved() {
                Ok(resolved) => resolved,
                Err(error) => return audit_reject(host, error.code(), format!("the default tracking algorithm is not usable: {error}"), call.turn),
            },
        };
        let chosen = resolved.id.clone();
        // Existing exact binding first. A metadata-free manual binding remains
        // compatible only for the configured default algorithm (old tests and
        // legacy callers); an explicit non-default algorithm never silently
        // falls back to it.
        let mut materialized = false;
        let track = if let Some(existing) = host.tools().track_for_algorithm(name, &chosen) {
            existing
        } else if chosen == host.tracking.default_id {
            // Compatibility: an explicit selection of the configured default
            // (including the payload's algorithm=last_position from legacy id
            // references) may use a metadata-free manual bind_track primary.

            match host.tools().legacy_track(name) {
                Some(legacy) => legacy,
                None => match host.materialize_track_binding(name, &chosen, call.now) {
                    Ok((track, true)) => { materialized = true; track }
                    Ok((track, false)) => track,
                    Err(code) => return audit_reject(host, code, format!("no tracked target is bound to `{name}` for selected algorithm {}@{} ({code})", chosen.name, chosen.version), call.turn),
                },
            }
        } else {
            match host.materialize_track_binding(name, &chosen, call.now) {
                Ok((track, true)) => { materialized = true; track }
                Ok((track, false)) => track,
                Err("no_track_template") => {
                    let code = if host.tools().track(name).is_some() { "binding_algorithm_mismatch" } else { "no_track_binding" };
                    return audit_reject(host, code, format!("no tracked target is bound to `{name}` for selected algorithm {}@{}", chosen.name, chosen.version), call.turn);
                }
                Err(code) => return audit_reject(host, code, format!("cannot bind selected algorithm {}@{} for `{name}`: {code}", chosen.name, chosen.version), call.turn),
            }
        };
        if !track.algorithm_is_live() {
            return audit_reject(host, "algorithm_disabled", format!("the selected algorithm {}@{} is no longer live for `{name}`", chosen.name, chosen.version), call.turn);
        }
        let Some(view) = host.tools().view_pool() else {
            return audit_reject(host, "no_view_pool", "the host has no view pool to validate the target against".to_owned(), call.turn);
        };
        let latest = move || {
            let pool = view.lock().unwrap_or_else(PoisonError::into_inner);
            pool.latest()
        };
        let name = name.to_owned();
        match host
            .kernel_mut()
            .program_track_click_leased(call.turn, &track, call.now, extra_resources, latest)
        {
            Ok(stream) => {
                // selected means the resolved algorithm choice was accepted
                // AND the kernel actually started the tracked-click stream.
                // Failures before this point are rejected events only, never a
                // misleading selected audit record.
                host.bus().emit(
                    call.now,
                    crate::obs::EventKind::Other("track.algorithm.selected".to_owned()),
                    Some(source),
                    None,
                    json!({"track": name, "algorithm": {"name": chosen.name, "version": chosen.version}, "requested_version": version_arg, "materialized": materialized, "caller": format!("{:?}", caller)}),
                );
                HostResult::Stream {
                    stream,
                    reply: Some(json!({"track": name, "algorithm": {"name": chosen.name, "version": chosen.version}})),
                }
            }
            Err(turn) => {
                let reason = format!("the tracked target `{name}` is not visible");
                audit_reject(host, "target_not_visible", reason, turn)
            }
        }
    })
}

/// Closed-set extra resource classes carried by a selector tool payload. The
/// host only adds the field for an explicit declaration; an absent field means
/// no extra lease. Anything else than the closed class names is refused.
fn payload_extra_resources(
    args: &Value,
) -> Result<Vec<crate::host::intent::Resource>, String> {
    match args.get("extra_resources") {
        None => Ok(Vec::new()),
        Some(value) => serde_json::from_value::<Vec<crate::host::intent::Resource>>(value.clone())
            .map_err(|_| "`extra_resources` must list kernel resource classes".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_and_candidate_duplicate_checks_cover_large_batches() {
        let ok_ids: Vec<u64> = (1..=12).collect();
        let parsed = Selector::parse(Some(&json!({"ids": ok_ids}))).unwrap();
        assert_eq!(parsed.ids.as_ref().map(Vec::len), Some(12));

        let dup = Selector::parse(Some(&json!({"ids": [1, 2, 3, 4, 5, 6, 7, 8, 9, 3]}))).unwrap_err();
        assert!(dup.contains("repeats object 3"));

        let mut state = ToolState::new();
        let dup_candidates: Vec<adapter::Candidate> = (1..=10)
            .map(|idx| adapter::Candidate {
                object_id: if idx == 10 { 2 } else { idx },
                kind: "button".into(),
                label: "ok".into(),
                x: 0,
                y: 0,
                w: 10,
                h: 10,
                selected: false,
                generation: 1,
            })
            .collect();
        let err = state
            .publish_candidates(&CandidateObservation {
                items: dup_candidates,
                namespace: 1,
                epoch: 1,
                revision: 1,
                captured_us: 100,
                dpr: 1.0,
                viewport: adapter::Viewport { w: 100, h: 100, dpr: 1.0 },
                roi: None,
                request: 1,
                generation: 1,
                issuer: None,
                required: Rights::VIEW | Rights::HID,
                origin: CandidateOrigin::Injected,
            })
            .unwrap_err();
        assert!(matches!(err, CandidateReject::Malformed(_)));
    }

    #[test]
    fn settle_any_quarantines_uncertain_non_success_statuses_and_releases_certain_failures() {
        use crate::{
            Kernel, Ring,
            contract::{
                TriggerConfig,
                config::{ExternalSpec, RenewMode, SourceKind, TargetKind},
            },
            triggers::Event,
        };

        let mut cfg = TriggerConfig::default();
        cfg.source.kind = SourceKind::External;
        cfg.source.external = Some(ExternalSpec {
            channel: "ch".to_owned(),
        });
        cfg.target.kind = TargetKind::Llm;
        cfg.lifecycle.renew_mode = RenewMode::Auto;
        cfg.limits.expires_at_us = Some(u64::MAX / 2);
        cfg.limits.max_fires = Some(100);
        cfg.schedule.max_inflight = Some(4);
        let cfg = std::sync::Arc::new(cfg);

        let make_stream = |kernel: &mut Kernel, now: u64| -> Stream {
            let turns = kernel.deliver(
                Event::ExternalChannel {
                    channel: "ch".to_owned(),
                },
                now,
                |_| true,
            );
            let turn = turns.into_iter().next().expect("turn available");
            kernel.open_stream(turn, now).expect("stream opens")
        };

        let cases = [
            (Status::Failed, true, Disposition::Quarantined, Some(targets::QuarantineReason::Uncertain)),
            (Status::Cancelled, true, Disposition::Quarantined, Some(targets::QuarantineReason::Uncertain)),
            (Status::Denied, true, Disposition::Quarantined, Some(targets::QuarantineReason::Uncertain)),
            (Status::Stale, true, Disposition::Quarantined, Some(targets::QuarantineReason::Uncertain)),
            (Status::Cancelled, false, Disposition::Released, None),
            (Status::Denied, false, Disposition::Released, None),
            (Status::Stale, false, Disposition::Released, None),
            (Status::Failed, false, Disposition::Released, None),
        ];

        for (idx, (status, uncertain, want_disp, want_reason)) in cases.into_iter().enumerate() {
            let now = 10_000 + (idx as u64) * 100;
            let mut kernel = Kernel::new(1);
            let handle = kernel
                .register_config(0, Ring::Reactor, Rights::ALL, cfg.clone(), 1_000)
                .unwrap();
            let mut state = ToolState::new();
            state
                .publish_candidates(&CandidateObservation {
                    items: vec![adapter::Candidate {
                        object_id: 42,
                        kind: "button".into(),
                        label: "pay".into(),
                        x: 0,
                        y: 0,
                        w: 10,
                        h: 10,
                        selected: false,
                        generation: 1,
                    }],
                    namespace: 1,
                    epoch: 1,
                    revision: 1,
                    captured_us: now,
                    dpr: 1.0,
                    viewport: adapter::Viewport { w: 100, h: 100, dpr: 1.0 },
                    roi: None,
                    request: 1,
                    generation: 1,
                    issuer: None,
                    required: Rights::VIEW | Rights::HID,
                    origin: CandidateOrigin::Injected,
                })
                .expect("publish candidates");

            let set = state.any_set(Roi::new(0, 0, 100, 100).unwrap(), 1_000_000);
            let task = TaskKey {
                scope: 1,
                id: task_hash(&format!("case-{idx}")),
            };
            let stream = make_stream(&mut kernel, now);
            let grant = set.grant_where(handle, |_, _| true).scoped(task).unwrap();
            grant.bind(stream);
            let lease = grant
                .request(handle, |_, _| true)
                .unwrap()
                .reserve(now)
                .expect("reserve member 42");
            assert_eq!(lease.candidate.id.object, 42);
            state.track_any(stream, set.clone(), task);

            let got = state.settle_any(stream, status, uncertain, now + 1);
            assert_eq!(got, Some(want_disp), "status={status:?} uncertain={uncertain}");
            let quarantined = set.quarantined(task);
            match want_reason {
                Some(reason) => {
                    assert_eq!(quarantined.len(), 1);
                    assert_eq!(quarantined[0].id.object, 42);
                    assert_eq!(quarantined[0].reason, reason);
                    // Must not be re-selected while quarantined.
                    let s2 = make_stream(&mut kernel, now + 2);
                    let g2 = set.grant_where(handle, |_, _| true).scoped(task).unwrap();
                    g2.bind(s2);
                    assert!(g2.request(handle, |_, _| true).unwrap().reserve(now + 2).is_none());
                    let _ = kernel.abort_stream(s2, now + 2);
                }
                None => {
                    assert!(quarantined.is_empty());
                    // Certain failure releases member 42 for the next attempt.
                    let s2 = make_stream(&mut kernel, now + 2);
                    let g2 = set.grant_where(handle, |_, _| true).scoped(task).unwrap();
                    g2.bind(s2);
                    let next = g2
                        .request(handle, |_, _| true)
                        .unwrap()
                        .reserve(now + 2)
                        .expect("released member 42");
                    assert_eq!(next.candidate.id.object, 42);
                    std::mem::forget(next);
                    let _ = kernel.abort_stream(s2, now + 2);
                }
            }
            std::mem::forget(lease);
            let _ = kernel.abort_stream(stream, now + 3);
        }
    }
}

