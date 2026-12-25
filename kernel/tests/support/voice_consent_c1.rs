//! PHASE128 R128 D1-C1 PURE SYNTHETIC TEST HARNESS consent state machine.
//!
//! This file is compiled ONLY as a module of a test executable under
//! `kernel/tests/`; it is not part of the kernel library, hr-host, config, CLI,
//! Host, Trigger, Program, Macro or any default product build. It is a bounded
//! in-memory model for S01-S18 negatives, not real user consent and not a
//! microphone/OS-audio/ASR/sidecar/wire/auth implementation.
//!
//! All receipts/terminations/status fields are synthetic_test_only and
//! real_user_consent=false. There is no serialization/JSON/config/CLI entry.
//! No filesystem, network, process, environment, audio, clock or crypto APIs
//! are used; the caller injects monotonic synthetic microseconds. Digests are
//! deterministic non-cryptographic test correlation tags only.
#![allow(dead_code)]

pub const SYNTHETIC_RECEIPT_RECORD_TYPE: &str = "voice_consent.synthetic_receipt.v1";
pub const SYNTHETIC_PROVENANCE: &str = "synthetic_test_only";
pub const SYNTHETIC_PRESENTATION_VERSION: u32 = 1;
/// C1 harness maximum synthetic session TTL (600,000 ms).
pub const MAX_SESSION_WALL_MS: u64 = 600_000;
/// Same bound expressed in the harness' synthetic microsecond clock.
pub const MAX_SESSION_WALL_US: u64 = MAX_SESSION_WALL_MS * 1000;
pub const SYNTHETIC_MAX_UTTERANCE_BYTES: u64 = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SyntheticOpaqueId(u64);
impl SyntheticOpaqueId {
    /// Harness-only opaque label (route digest / synthetic device / sidecar tag).
    pub fn harness(value: u64) -> Self { Self(value) }
    pub fn value(self) -> u64 { self.0 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SyntheticBootTag(u64);
impl SyntheticBootTag {
    /// Harness-only opaque boot identity, freshly chosen per boot/restart.
    pub fn harness(value: u64) -> Self { Self(value) }
    pub fn value(self) -> u64 { self.0 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SyntheticDigest(pub(crate) [u8; 32]);
impl SyntheticDigest {
    pub fn hex(&self) -> String { self.0.iter().map(|b| format!("{b:02x}")).collect() }
}

/// Deterministic non-cryptographic test correlation digest over fixed tags and
/// opaque numeric fields. It is NOT a signature or real authentication token.
fn synthetic_digest(domain: &str, values: &[u64]) -> SyntheticDigest {
    let mut state = [0xcbf29ce484222325u64, 0x84222325cbf29ce4u64, 0x9e3779b97f4a7c15u64, 0x6a09e667f3bcc909u64];
    for (i, b) in domain.bytes().chain([0x1f]).chain(values.iter().flat_map(|v| v.to_le_bytes())).enumerate() {
        for (lane, slot) in state.iter_mut().enumerate() {
            *slot ^= (b as u64).wrapping_add((i as u64).wrapping_mul(0x9e3779b97f4a7c15).wrapping_add((lane as u64) << 7));
            *slot = slot.rotate_left(13).wrapping_mul(0x100000001b3).wrapping_add(0x9e3779b97f4a7c15);
        }
    }
    let mut out = [0u8; 32];
    for (i, chunk) in state.iter().enumerate() {
        for (j, b) in chunk.to_le_bytes().iter().enumerate() { out[i * 8 + j] = *b; }
    }
    SyntheticDigest(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticPurpose { LocalAsrVoiceQuery }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticCaptureMode { PushToTalk, VisibleBoundedSession }

/// Current harness policy snapshot. Enabled is only a necessary precondition
/// for a synthetic gesture, never a grant/receipt/active consent by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntheticPolicy { pub enabled: bool, pub generation: u64 }

/// Test-harness-only synthetic gesture capability. No Clone/Copy/serialization/
/// deserialization/From<JSON>/public field constructor is exposed; only
/// SyntheticConsentCore::harness_synthetic_gesture (inside this test-only
/// module) can mint it. Synthetic/test only; never real user consent.
#[derive(Debug)]
pub struct SyntheticTestGesture {
    gesture_id: u64,
    boot_tag: SyntheticBootTag,
    presentation_version: u32,
    purpose: SyntheticPurpose,
    capture_mode: SyntheticCaptureMode,
    ttl_us: u64,
    provenance: &'static str,
    real_user_consent: bool,
    synthetic_only: bool,
}

/// Immutable synthetic-only receipt record (test-only). It has no mutable
/// status/revoked fields and is never production evidence or a real grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticConsentReceipt {
    pub record_type: &'static str,
    pub synthetic_only: bool,
    pub real_user_consent: bool,
    pub provenance: &'static str,
    pub receipt_id: u64,
    pub session_id: u64,
    pub boot_tag: SyntheticBootTag,
    pub session_epoch: u64,
    pub purpose: SyntheticPurpose,
    pub capture_mode: SyntheticCaptureMode,
    pub device_label: SyntheticOpaqueId,
    pub sidecar_label: SyntheticOpaqueId,
    pub route_digest: SyntheticOpaqueId,
    pub policy_generation: u64,
    pub issued_at_us: u64,
    pub expires_at_us: u64,
    pub bounds: SyntheticConsentBounds,
    pub gesture_id: u64,
    pub receipt_digest: SyntheticDigest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntheticConsentBounds {
    pub max_session_wall_us: u64,
    pub max_utterance_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticTerminationActor { SyntheticUser, SyntheticOperator, SyntheticRuntime }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticTerminationReason {
    SyntheticUserRevoked, UserEnded, OperatorPolicyDisabled, OperatorEmergencyRevoked, Expired,
    PolicyChanged, RouteChanged, DeviceChanged, SidecarChanged, SidecarNotReady, SidecarLost,
    HostRestart, Stop, OtherSynthetic,
}

/// Append-only synthetic termination record (test-only, never persistent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticConsentTermination {
    pub termination_id: u64,
    pub session_id: u64,
    pub receipt_digest: SyntheticDigest,
    pub boot_tag: SyntheticBootTag,
    pub session_epoch: u64,
    pub at_us: u64,
    pub actor: SyntheticTerminationActor,
    pub reason: SyntheticTerminationReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticConsentProjection { NoConsent, GrantPendingReady, Active, Ended(SyntheticTerminationReason) }

/// In-memory derived capability only. It exists only while the core derives a
/// valid pending-ready/current-bindings/non-expired/non-terminated receipt; it
/// is not serializable and is not accepted as a bearer token from JSON/logs.
#[derive(Debug)]
pub struct SyntheticActiveConsent {
    session_id: u64,
    receipt_digest: SyntheticDigest,
    boot_tag: SyntheticBootTag,
    session_epoch: u64,
    policy_generation: u64,
}

/// Per-call read-only derived permit. It cannot be serialized or persisted and
/// authorization always re-checks the live synthetic core state.
#[derive(Debug, PartialEq, Eq)]
pub struct SyntheticWorkPermit {
    pub session_id: u64,
    pub receipt_digest: SyntheticDigest,
    pub boot_tag: SyntheticBootTag,
    pub session_epoch: u64,
    pub policy_generation: u64,
    pub issued_at_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticDenyReason {
    PolicyDisabled, PolicyGenerationMismatch, PolicyGenerationNotAdvanced, InvalidTtl,
    GestureBootMismatch, GestureBindingMismatch, GestureAlreadyUsed, SessionAlreadyActive,
    ReadyRequired, ReadyBindingMismatch, AlreadyReady, UnknownSession, BootMismatch,
    Terminated(SyntheticTerminationReason), TimeRegression, TerminationConflict,
    UnknownWork, InvalidWorkState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticTransition { Unchanged, Terminated { termination_id: u64, replayed: bool } }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticWorkState {
    Pending, StartedOrSent, SealedManagementIntent, PotentiallyApplied, Committed, Unknown, Canceled,
}

/// In-memory synthetic work model for N25/revoke truth only; it does not call
/// a model, device, sidecar or Host and stores no text/audio/content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticWorkRecord {
    pub work_id: u64,
    pub session_id: u64,
    pub session_epoch: u64,
    pub state: SyntheticWorkState,
    pub cancel_requested: bool,
    pub created_at_us: u64,
    pub transitioned_at_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticAuditKind {
    BootStarted, PolicyUpdated, GrantIssued, ReadyAccepted, AuthorizePermitted, AuthorizeDenied,
    TerminationAppended, TerminationReplayed, RouteChanged, DeviceChanged, SidecarChanged,
    SidecarEvent, StopObserved, WorkCreated, WorkCanceled,
}

/// Memory-only synthetic audit entry: only event kind, opaque ids, time and
/// counts. It has no transcript/audio/path/secret/content field by design.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticAuditRecord {
    pub seq: u64,
    pub at_us: u64,
    pub kind: SyntheticAuditKind,
    pub session_id: Option<u64>,
    pub termination_id: Option<u64>,
    pub work_id: Option<u64>,
    pub policy_generation: u64,
    pub count: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntheticStopReceipt {
    pub stop_id: u64,
    pub bypassed_consent: bool,
    pub termination_id: Option<u64>,
    pub session_id: Option<u64>,
    pub at_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntheticWorkCounts {
    pub pending: u64, pub started_or_sent: u64, pub sealed_management_intent: u64,
    pub potentially_applied: u64, pub committed: u64, pub unknown: u64, pub canceled: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticConsentStatus {
    pub synthetic_only: bool,
    pub real_user_consent: bool,
    pub provenance: &'static str,
    pub boot_tag: SyntheticBootTag,
    pub projected: SyntheticConsentProjection,
    pub reason: Option<SyntheticTerminationReason>,
    pub policy_enabled: bool,
    pub policy_generation: u64,
    pub now_us: u64,
    pub current_session_id: Option<u64>,
    pub current_receipt_digest: Option<SyntheticDigest>,
    pub current_expires_at_us: Option<u64>,
    pub receipt_count: u64,
    pub termination_count: u64,
    pub permit_count: u64,
    pub deny_count: u64,
    pub stop_count: u64,
    pub work_counts: SyntheticWorkCounts,
}

struct LiveSession { receipt_index: usize, ready: bool }

/// Pure in-memory test-only synthetic consent state machine. No persistence,
/// no OS audio/mic, no sidecar wire/auth, no model/Host/CLI/config integration.
pub struct SyntheticConsentCore {
    boot_tag: SyntheticBootTag,
    policy: SyntheticPolicy,
    now_us: u64,
    route_digest: SyntheticOpaqueId,
    device_label: SyntheticOpaqueId,
    sidecar_label: SyntheticOpaqueId,
    current: Option<LiveSession>,
    projection: SyntheticConsentProjection,
    receipts: Vec<SyntheticConsentReceipt>,
    terminations: Vec<SyntheticConsentTermination>,
    works: Vec<SyntheticWorkRecord>,
    audit: Vec<SyntheticAuditRecord>,
    used_gestures: Vec<u64>,
    next_gesture_id: u64, next_session_id: u64, next_receipt_id: u64, next_epoch: u64,
    next_termination_id: u64, next_work_id: u64, next_audit_seq: u64, next_stop_id: u64,
    permit_count: u64, deny_count: u64, stop_count: u64,
}

impl SyntheticConsentCore {
    /// Fresh harness boot: default deny/NoConsent, voice-policy disabled. A
    /// harness may inject policy (necessary prerequisite only) and labels;
    /// neither creates consent or an active capability.
    pub fn new_boot(boot_tag: SyntheticBootTag) -> Self {
        let mut core = Self {
            boot_tag, policy: SyntheticPolicy { enabled: false, generation: 0 }, now_us: 0,
            route_digest: SyntheticOpaqueId::harness(0), device_label: SyntheticOpaqueId::harness(0), sidecar_label: SyntheticOpaqueId::harness(0),
            current: None, projection: SyntheticConsentProjection::NoConsent, receipts: Vec::new(), terminations: Vec::new(), works: Vec::new(), audit: Vec::new(), used_gestures: Vec::new(),
            next_gesture_id: 0, next_session_id: 0, next_receipt_id: 0, next_epoch: 0, next_termination_id: 0, next_work_id: 0, next_audit_seq: 0, next_stop_id: 0,
            permit_count: 0, deny_count: 0, stop_count: 0,
        };
        core.audit(SyntheticAuditKind::BootStarted, None, None, None, 0, 0);
        core
    }

    fn audit(&mut self, kind: SyntheticAuditKind, session_id: Option<u64>, termination_id: Option<u64>, work_id: Option<u64>, count: u64, at_us: u64) {
        self.next_audit_seq += 1;
        self.audit.push(SyntheticAuditRecord { seq: self.next_audit_seq, at_us, kind, session_id, termination_id, work_id, policy_generation: self.policy.generation, count });
    }

    pub fn policy_snapshot(&self) -> SyntheticPolicy { self.policy }
    pub fn now_us(&self) -> u64 { self.now_us }
    pub fn receipt(&self, session_id: u64) -> Option<&SyntheticConsentReceipt> { self.receipts.iter().find(|r| r.session_id == session_id) }
    pub fn receipt_count(&self) -> usize { self.receipts.len() }
    pub fn terminations(&self) -> &[SyntheticConsentTermination] { &self.terminations }
    pub fn termination_for_session(&self, session_id: u64) -> Option<&SyntheticConsentTermination> { self.terminations.iter().find(|t| t.session_id == session_id) }
    pub fn synthetic_work_ledger(&self) -> &[SyntheticWorkRecord] { &self.works }
    pub fn synthetic_audit_log(&self) -> &[SyntheticAuditRecord] { &self.audit }
    pub fn active_derived_synthetic_consent(&self) -> Option<SyntheticActiveConsent> {
        if self.current.as_ref().is_none_or(|l| !l.ready) { return None; }
        let live = self.current.as_ref()?;
        let r = &self.receipts[live.receipt_index];
        if self.termination_for_session(r.session_id).is_some() { return None; }
        if !self.policy.enabled || r.policy_generation != self.policy.generation || r.boot_tag != self.boot_tag
            || r.route_digest != self.route_digest || r.device_label != self.device_label || r.sidecar_label != self.sidecar_label
            || self.now_us >= r.expires_at_us { return None; }
        Some(SyntheticActiveConsent { session_id: r.session_id, receipt_digest: r.receipt_digest, boot_tag: r.boot_tag, session_epoch: r.session_epoch, policy_generation: r.policy_generation })
    }

    fn current_receipt_index(&self) -> Option<usize> { self.current.as_ref().map(|l| l.receipt_index) }
    fn current_session_id(&self) -> Option<u64> { self.current_receipt_index().map(|i| self.receipts[i].session_id) }

    /// Harness-only synthetic gesture minting (no JSON/config/CLI/model entry).
    /// The capability is non-Copy and has private fields; synthetic only.
    pub fn harness_synthetic_gesture(&mut self, purpose: SyntheticPurpose, capture_mode: SyntheticCaptureMode, ttl_us: u64) -> SyntheticTestGesture {
        self.next_gesture_id += 1;
        SyntheticTestGesture { gesture_id: self.next_gesture_id, boot_tag: self.boot_tag, presentation_version: SYNTHETIC_PRESENTATION_VERSION, purpose, capture_mode, ttl_us, provenance: SYNTHETIC_PROVENANCE, real_user_consent: false, synthetic_only: true }
    }

    /// Operator/config policy event: enabled is necessary not sufficient; any
    /// policy-generation change or disable ends a live session immediately.
    /// Re-enable/restored values never reactivate an old receipt.
    pub fn set_policy(&mut self, enabled: bool, generation: u64) -> Result<SyntheticTransition, SyntheticDenyReason> {
        if generation <= self.policy.generation { return Err(SyntheticDenyReason::PolicyGenerationNotAdvanced); }
        self.refresh_expiry()?;
        let old = self.policy;
        let transition = if let Some(sid) = self.current_session_id() {
            if old.enabled && !enabled {
                self.terminate_session(sid, SyntheticTerminationActor::SyntheticOperator, SyntheticTerminationReason::OperatorPolicyDisabled, self.now_us)?
            } else {
                self.terminate_session(sid, SyntheticTerminationActor::SyntheticRuntime, SyntheticTerminationReason::PolicyChanged, self.now_us)?
            }
        } else { SyntheticTransition::Unchanged };
        self.policy = SyntheticPolicy { enabled, generation };
        self.audit(SyntheticAuditKind::PolicyUpdated, None, None, None, generation, self.now_us);
        Ok(transition)
    }
    pub fn synthetic_policy_changed(&mut self, enabled: bool, generation: u64) -> Result<SyntheticTransition, SyntheticDenyReason> { self.set_policy(enabled, generation) }
    /// Simulated operator action: only disable (never grant/renew/clear).
    pub fn synthetic_operator_disable(&mut self, new_generation: u64) -> Result<SyntheticTransition, SyntheticDenyReason> { self.set_policy(false, new_generation) }

    /// Grant from a harness-only synthetic gesture. Checks policy prerequisite,
    /// gesture/boot/purpose/mode/TTL binding, single-session limit. Produces an
    /// immutable receipt in GrantPendingReady only (never active before ready).
    pub fn grant_synthetic(&mut self, gesture: SyntheticTestGesture, policy: SyntheticPolicy, route_digest: SyntheticOpaqueId, device_label: SyntheticOpaqueId, sidecar_label: SyntheticOpaqueId, purpose: SyntheticPurpose, capture_mode: SyntheticCaptureMode, ttl_us: u64) -> Result<SyntheticConsentReceipt, SyntheticDenyReason> {
        self.refresh_expiry()?;
        if gesture.synthetic_only != true || gesture.real_user_consent != false || gesture.provenance != SYNTHETIC_PROVENANCE { return Err(SyntheticDenyReason::GestureBindingMismatch); }
        if !self.policy.enabled || !policy.enabled { return Err(SyntheticDenyReason::PolicyDisabled); }
        if policy.generation != self.policy.generation { return Err(SyntheticDenyReason::PolicyGenerationMismatch); }
        if gesture.purpose != purpose { return Err(SyntheticDenyReason::GestureBindingMismatch); }
        if gesture.boot_tag != self.boot_tag { return Err(SyntheticDenyReason::GestureBootMismatch); }
        if gesture.presentation_version != SYNTHETIC_PRESENTATION_VERSION || gesture.capture_mode != capture_mode || gesture.ttl_us != ttl_us { return Err(SyntheticDenyReason::GestureBindingMismatch); }
        if ttl_us == 0 || ttl_us > MAX_SESSION_WALL_US { return Err(SyntheticDenyReason::InvalidTtl); }
        if self.used_gestures.contains(&gesture.gesture_id) { return Err(SyntheticDenyReason::GestureAlreadyUsed); }
        if self.current.is_some() { return Err(SyntheticDenyReason::SessionAlreadyActive); }
        let expires_at_us = self.now_us.checked_add(ttl_us).ok_or(SyntheticDenyReason::InvalidTtl)?;
        self.used_gestures.push(gesture.gesture_id);
        self.route_digest = route_digest; self.device_label = device_label; self.sidecar_label = sidecar_label;
        self.next_session_id += 1; self.next_receipt_id += 1; self.next_epoch += 1;
        let mut receipt = SyntheticConsentReceipt {
            record_type: SYNTHETIC_RECEIPT_RECORD_TYPE, synthetic_only: true, real_user_consent: false, provenance: SYNTHETIC_PROVENANCE,
            receipt_id: self.next_receipt_id, session_id: self.next_session_id, boot_tag: self.boot_tag, session_epoch: self.next_epoch,
            purpose, capture_mode, device_label, sidecar_label, route_digest, policy_generation: self.policy.generation,
            issued_at_us: self.now_us, expires_at_us, bounds: SyntheticConsentBounds { max_session_wall_us: ttl_us, max_utterance_bytes: SYNTHETIC_MAX_UTTERANCE_BYTES },
            gesture_id: gesture.gesture_id, receipt_digest: SyntheticDigest([0; 32]),
        };
        receipt.receipt_digest = synthetic_digest("voice_consent.synthetic_receipt.v1", &[
            receipt.receipt_id, receipt.session_id, receipt.boot_tag.value(), receipt.session_epoch,
            match receipt.purpose { SyntheticPurpose::LocalAsrVoiceQuery => 1 },
            match receipt.capture_mode { SyntheticCaptureMode::PushToTalk => 1, SyntheticCaptureMode::VisibleBoundedSession => 2 },
            receipt.device_label.value(), receipt.sidecar_label.value(), receipt.route_digest.value(), receipt.policy_generation,
            receipt.issued_at_us, receipt.expires_at_us, receipt.bounds.max_session_wall_us, receipt.bounds.max_utterance_bytes, receipt.gesture_id,
        ]);
        let index = self.receipts.len();
        self.receipts.push(receipt.clone());
        self.current = Some(LiveSession { receipt_index: index, ready: false });
        self.projection = SyntheticConsentProjection::GrantPendingReady;
        self.audit(SyntheticAuditKind::GrantIssued, Some(receipt.session_id), None, None, 1, self.now_us);
        Ok(receipt)
    }

    /// Synthetic ready hook only; no wire/nonce/MAC/identity is implemented or
    /// authenticated. Exact current pending receipt/boot/epoch required.
    pub fn mark_synthetic_sidecar_ready(&mut self, session_id: u64, receipt_digest: SyntheticDigest, boot_tag: SyntheticBootTag, session_epoch: u64) -> Result<(), SyntheticDenyReason> {
        self.refresh_expiry()?;
        let idx = self.receipts.iter().position(|r| r.session_id == session_id).ok_or(SyntheticDenyReason::UnknownSession)?;
        let rec = self.receipts[idx].clone();
        if rec.boot_tag != self.boot_tag || boot_tag != self.boot_tag { return Err(SyntheticDenyReason::BootMismatch); }
        if session_epoch != rec.session_epoch { return Err(SyntheticDenyReason::ReadyBindingMismatch); }
        if receipt_digest != rec.receipt_digest { return Err(SyntheticDenyReason::ReadyBindingMismatch); }
        if let Some(t) = self.termination_for_session(session_id) { return Err(SyntheticDenyReason::Terminated(t.reason)); }
        let Some(live) = self.current.as_ref() else { return Err(SyntheticDenyReason::Terminated(self.last_termination_reason().unwrap_or(SyntheticTerminationReason::OtherSynthetic))); };
        if live.receipt_index != idx { return Err(SyntheticDenyReason::ReadyBindingMismatch); }
        if live.ready { return Err(SyntheticDenyReason::AlreadyReady); }
        if !self.policy.enabled || rec.policy_generation != self.policy.generation { return Err(SyntheticDenyReason::PolicyDisabled); }
        if rec.route_digest != self.route_digest || rec.device_label != self.device_label || rec.sidecar_label != self.sidecar_label { return Err(SyntheticDenyReason::ReadyBindingMismatch); }
        if self.now_us >= rec.expires_at_us { return Err(SyntheticDenyReason::Terminated(SyntheticTerminationReason::Expired)); }
        self.current.as_mut().unwrap().ready = true;
        self.projection = SyntheticConsentProjection::Active;
        self.audit(SyntheticAuditKind::ReadyAccepted, Some(session_id), None, None, 1, self.now_us);
        Ok(())
    }
    fn last_termination_reason(&self) -> Option<SyntheticTerminationReason> { self.terminations.last().map(|t| t.reason) }

    fn refresh_expiry(&mut self) -> Result<SyntheticTransition, SyntheticDenyReason> {
        let Some(live) = self.current.as_ref() else { return Ok(SyntheticTransition::Unchanged); };
        let rec = self.receipts[live.receipt_index].clone();
        if self.now_us >= rec.expires_at_us {
            self.terminate_session(rec.session_id, SyntheticTerminationActor::SyntheticRuntime, SyntheticTerminationReason::Expired, self.now_us)
        } else { Ok(SyntheticTransition::Unchanged) }
    }
    fn sync_time(&mut self, now_us: u64) -> Result<SyntheticTransition, SyntheticDenyReason> {
        if now_us < self.now_us { return Err(SyntheticDenyReason::TimeRegression); }
        self.now_us = now_us;
        self.refresh_expiry()
    }
    /// Advance injected monotonic synthetic time; reaching expiry immediately
    /// appends one Expired termination. No rollback and no auto-renewal.
    pub fn advance_time(&mut self, to_us: u64) -> Result<SyntheticTransition, SyntheticDenyReason> { self.sync_time(to_us) }

    fn terminate_session(&mut self, session_id: u64, actor: SyntheticTerminationActor, reason: SyntheticTerminationReason, at_us: u64) -> Result<SyntheticTransition, SyntheticDenyReason> {
        let idx = self.receipts.iter().position(|r| r.session_id == session_id).ok_or(SyntheticDenyReason::UnknownSession)?;
        if let Some((existing_id, existing_actor, existing_reason)) = self.terminations.iter().find(|t| t.session_id == session_id).map(|t| (t.termination_id, t.actor, t.reason)) {
            if existing_actor == actor && existing_reason == reason {
                self.audit(SyntheticAuditKind::TerminationReplayed, Some(session_id), Some(existing_id), None, 0, at_us);
                return Ok(SyntheticTransition::Terminated { termination_id: existing_id, replayed: true });
            }
            return Err(SyntheticDenyReason::TerminationConflict);
        }
        let rec = self.receipts[idx].clone();
        self.next_termination_id += 1;
        let termination_id = self.next_termination_id;
        self.terminations.push(SyntheticConsentTermination { termination_id, session_id, receipt_digest: rec.receipt_digest, boot_tag: rec.boot_tag, session_epoch: rec.session_epoch, at_us, actor, reason });
        let cancel_requested_for_started = self.cancel_session_pending_work(session_id, at_us);
        let was_live = self.current_receipt_index() == Some(idx);
        if was_live { self.current = None; self.projection = SyntheticConsentProjection::Ended(reason); }
        self.audit(SyntheticAuditKind::TerminationAppended, Some(session_id), Some(termination_id), None, cancel_requested_for_started, at_us);
        Ok(SyntheticTransition::Terminated { termination_id, replayed: false })
    }
    fn cancel_session_pending_work(&mut self, session_id: u64, at_us: u64) -> u64 {
        let mut canceled = 0u64;
        let mut canceled_ids = Vec::new();
        for work in self.works.iter_mut().filter(|w| w.session_id == session_id) {
            match work.state {
                SyntheticWorkState::Pending => { work.state = SyntheticWorkState::Canceled; work.cancel_requested = true; work.transitioned_at_us = at_us; canceled += 1; canceled_ids.push(work.work_id); }
                SyntheticWorkState::StartedOrSent => { work.cancel_requested = true; work.transitioned_at_us = at_us; }
                _ => {}
            }
        }
        for id in canceled_ids { self.audit(SyntheticAuditKind::WorkCanceled, Some(session_id), None, Some(id), 1, at_us); }
        canceled
    }

    pub fn synthetic_user_revoke(&mut self, session_id: u64, now_us: u64) -> Result<SyntheticTransition, SyntheticDenyReason> {
        self.sync_time(now_us)?;
        self.terminate_session(session_id, SyntheticTerminationActor::SyntheticUser, SyntheticTerminationReason::SyntheticUserRevoked, self.now_us)
    }
    pub fn synthetic_user_end(&mut self, session_id: u64, now_us: u64) -> Result<SyntheticTransition, SyntheticDenyReason> {
        self.sync_time(now_us)?;
        self.terminate_session(session_id, SyntheticTerminationActor::SyntheticUser, SyntheticTerminationReason::UserEnded, self.now_us)
    }
    pub fn synthetic_operator_emergency_revoke(&mut self, session_id: u64, now_us: u64) -> Result<SyntheticTransition, SyntheticDenyReason> {
        self.sync_time(now_us)?;
        self.terminate_session(session_id, SyntheticTerminationActor::SyntheticOperator, SyntheticTerminationReason::OperatorEmergencyRevoked, self.now_us)
    }

    fn terminate_live_event(&mut self, reason: SyntheticTerminationReason, actor: SyntheticTerminationActor) -> Result<SyntheticTransition, SyntheticDenyReason> {
        self.refresh_expiry()?;
        if let Some(sid) = self.current_session_id() { self.terminate_session(sid, actor, reason, self.now_us) } else { Ok(SyntheticTransition::Unchanged) }
    }
    pub fn synthetic_route_changed(&mut self, new_route_digest: SyntheticOpaqueId) -> Result<SyntheticTransition, SyntheticDenyReason> {
        self.route_digest = new_route_digest; self.audit(SyntheticAuditKind::RouteChanged, self.current_session_id(), None, None, new_route_digest.value(), self.now_us);
        let live_mismatch = self.current_receipt_index().is_some_and(|i| self.receipts[i].route_digest != new_route_digest);
        if live_mismatch { self.terminate_live_event(SyntheticTerminationReason::RouteChanged, SyntheticTerminationActor::SyntheticRuntime) } else { self.refresh_expiry() }
    }
    pub fn synthetic_device_changed(&mut self, new_device_label: SyntheticOpaqueId) -> Result<SyntheticTransition, SyntheticDenyReason> {
        self.device_label = new_device_label; self.audit(SyntheticAuditKind::DeviceChanged, self.current_session_id(), None, None, new_device_label.value(), self.now_us);
        let live_mismatch = self.current_receipt_index().is_some_and(|i| self.receipts[i].device_label != new_device_label);
        if live_mismatch { self.terminate_live_event(SyntheticTerminationReason::DeviceChanged, SyntheticTerminationActor::SyntheticRuntime) } else { self.refresh_expiry() }
    }
    pub fn synthetic_sidecar_changed(&mut self, new_sidecar_label: SyntheticOpaqueId) -> Result<SyntheticTransition, SyntheticDenyReason> {
        self.sidecar_label = new_sidecar_label; self.audit(SyntheticAuditKind::SidecarChanged, self.current_session_id(), None, None, new_sidecar_label.value(), self.now_us);
        let live_mismatch = self.current_receipt_index().is_some_and(|i| self.receipts[i].sidecar_label != new_sidecar_label);
        if live_mismatch { self.terminate_live_event(SyntheticTerminationReason::SidecarChanged, SyntheticTerminationActor::SyntheticRuntime) } else { self.refresh_expiry() }
    }
    fn sidecar_event(&mut self, reason: SyntheticTerminationReason, code: u64) -> Result<SyntheticTransition, SyntheticDenyReason> {
        let sid = self.current_session_id();
        self.audit(SyntheticAuditKind::SidecarEvent, sid, None, None, code, self.now_us);
        match reason { SyntheticTerminationReason::SidecarNotReady => self.terminate_live_event(reason, SyntheticTerminationActor::SyntheticRuntime), _ => self.terminate_live_event(reason, SyntheticTerminationActor::SyntheticRuntime) }
    }
    pub fn synthetic_sidecar_not_ready(&mut self) -> Result<SyntheticTransition, SyntheticDenyReason> { self.sidecar_event(SyntheticTerminationReason::SidecarNotReady, 1) }
    pub fn synthetic_sidecar_lost(&mut self) -> Result<SyntheticTransition, SyntheticDenyReason> { self.sidecar_event(SyntheticTerminationReason::SidecarLost, 2) }
    /// Frozen C1 termination enum has no separate protocol-error value; this
    /// synthetic-only event maps to other_synthetic and never claims wire auth.
    pub fn synthetic_sidecar_protocol_error(&mut self) -> Result<SyntheticTransition, SyntheticDenyReason> { self.sidecar_event(SyntheticTerminationReason::OtherSynthetic, 3) }

    /// Local synthetic Stop/estop bypass: never gated by consent, ready, sidecar
    /// ack, policy or expiry; records immediately in every state, cancels only
    /// still-pending synthetic work and leaves sealed/applied/committed/unknown
    /// truth intact. It does not call or modify real Host voice Stop paths.
    pub fn synthetic_stop_event(&mut self) -> SyntheticStopReceipt {
        self.next_stop_id += 1; self.stop_count += 1;
        let stop_id = self.next_stop_id;
        let session_id = self.current_session_id();
        let mut termination_id = None;
        if let Some(sid) = session_id {
            if let Ok(SyntheticTransition::Terminated { termination_id: id, .. }) = self.terminate_session(sid, SyntheticTerminationActor::SyntheticRuntime, SyntheticTerminationReason::Stop, self.now_us) { termination_id = Some(id); }
        }
        self.audit(SyntheticAuditKind::StopObserved, session_id, termination_id, None, self.stop_count, self.now_us);
        SyntheticStopReceipt { stop_id, bypassed_consent: true, termination_id, session_id, at_us: self.now_us }
    }

    /// Derive/return a synthetic-only work permit. Only Active, ready, current
    /// boot, current policy generation enabled, matching route/device/sidecar
    /// labels, non-expired and unterminated state succeeds. Expiry/binding
    /// changes terminate lazily and return a fixed denial; no auto-renewal.
    pub fn authorize_synthetic_work(&mut self, session_id: u64, now_us: u64) -> Result<SyntheticWorkPermit, SyntheticDenyReason> {
        if let Err(e) = self.sync_time(now_us) { self.deny_count += 1; self.audit(SyntheticAuditKind::AuthorizeDenied, Some(session_id), None, None, 0, self.now_us); return Err(e); }
        let Some(idx) = self.receipts.iter().position(|r| r.session_id == session_id) else { self.deny_count += 1; self.audit(SyntheticAuditKind::AuthorizeDenied, Some(session_id), None, None, 0, self.now_us); return Err(SyntheticDenyReason::UnknownSession); };
        let rec = self.receipts[idx].clone();
        if rec.boot_tag != self.boot_tag { self.deny_count += 1; return Err(SyntheticDenyReason::BootMismatch); }
        if let Some((tid, treason)) = self.terminations.iter().find(|t| t.session_id == session_id).map(|t| (t.termination_id, t.reason)) { self.deny_count += 1; self.audit(SyntheticAuditKind::AuthorizeDenied, Some(session_id), Some(tid), None, 0, self.now_us); return Err(SyntheticDenyReason::Terminated(treason)); }
        let Some(live) = self.current.as_ref() else { self.deny_count += 1; return Err(SyntheticDenyReason::Terminated(SyntheticTerminationReason::OtherSynthetic)); };
        if live.receipt_index != idx || !live.ready { self.deny_count += 1; self.audit(SyntheticAuditKind::AuthorizeDenied, Some(session_id), None, None, 0, self.now_us); return Err(SyntheticDenyReason::ReadyRequired); }
        if !self.policy.enabled || rec.policy_generation != self.policy.generation { self.deny_count += 1; return Err(SyntheticDenyReason::Terminated(SyntheticTerminationReason::PolicyChanged)); }
        if rec.route_digest != self.route_digest { self.deny_count += 1; return Err(SyntheticDenyReason::Terminated(SyntheticTerminationReason::RouteChanged)); }
        if rec.device_label != self.device_label { self.deny_count += 1; return Err(SyntheticDenyReason::Terminated(SyntheticTerminationReason::DeviceChanged)); }
        if rec.sidecar_label != self.sidecar_label { self.deny_count += 1; return Err(SyntheticDenyReason::Terminated(SyntheticTerminationReason::SidecarChanged)); }
        if self.now_us >= rec.expires_at_us { let _ = self.refresh_expiry(); self.deny_count += 1; return Err(SyntheticDenyReason::Terminated(SyntheticTerminationReason::Expired)); }
        self.permit_count += 1;
        self.audit(SyntheticAuditKind::AuthorizePermitted, Some(session_id), None, None, 1, self.now_us);
        Ok(SyntheticWorkPermit { session_id, receipt_digest: rec.receipt_digest, boot_tag: rec.boot_tag, session_epoch: rec.session_epoch, policy_generation: rec.policy_generation, issued_at_us: self.now_us })
    }

    /// Harness-only model of a synthetic utterance/work item. Creation requires
    /// currently valid Active consent; no content is accepted or stored. Tests
    /// may seed already-started/sealed/applied/committed/unknown states to model
    /// N25 truth before a revoke.
    pub fn synthetic_work_create(&mut self, session_id: u64, now_us: u64, initial: SyntheticWorkState) -> Result<u64, SyntheticDenyReason> {
        self.authorize_synthetic_work(session_id, now_us)?;
        if initial == SyntheticWorkState::Canceled { return Err(SyntheticDenyReason::InvalidWorkState); }
        self.next_work_id += 1; let id = self.next_work_id; let rec = self.receipts.iter().find(|r| r.session_id == session_id).unwrap();
        self.works.push(SyntheticWorkRecord { work_id: id, session_id, session_epoch: rec.session_epoch, state: initial, cancel_requested: false, created_at_us: self.now_us, transitioned_at_us: self.now_us });
        self.audit(SyntheticAuditKind::WorkCreated, Some(session_id), None, Some(id), 1, self.now_us);
        Ok(id)
    }
    pub fn synthetic_work_record(&self, work_id: u64) -> Option<&SyntheticWorkRecord> { self.works.iter().find(|w| w.work_id == work_id) }

    /// Restart boundary: append HostRestart termination for a live session if
    /// any, clear current/pending/derived active, retain history only as inert
    /// records, new boot tag must differ; old receipts never revive. Policy is
    /// retained (possibly still enabled) but grants nothing by itself.
    pub fn restart_with_new_boot(&mut self, new_boot_tag: SyntheticBootTag) -> Result<SyntheticTransition, SyntheticDenyReason> {
        if new_boot_tag == self.boot_tag { return Err(SyntheticDenyReason::BootMismatch); }
        let transition = if let Some(sid) = self.current_session_id() { self.terminate_session(sid, SyntheticTerminationActor::SyntheticRuntime, SyntheticTerminationReason::HostRestart, self.now_us)? } else { SyntheticTransition::Unchanged };
        self.boot_tag = new_boot_tag; self.current = None; self.projection = SyntheticConsentProjection::NoConsent;
        self.audit(SyntheticAuditKind::BootStarted, None, None, None, new_boot_tag.value(), self.now_us);
        Ok(transition)
    }

    pub fn status(&self) -> SyntheticConsentStatus {
        let current = self.current_receipt_index().map(|i| self.receipts[i].clone());
        let counts = {
            let mut c = SyntheticWorkCounts { pending: 0, started_or_sent: 0, sealed_management_intent: 0, potentially_applied: 0, committed: 0, unknown: 0, canceled: 0 };
            for w in &self.works { match w.state { SyntheticWorkState::Pending => c.pending += 1, SyntheticWorkState::StartedOrSent => c.started_or_sent += 1, SyntheticWorkState::SealedManagementIntent => c.sealed_management_intent += 1, SyntheticWorkState::PotentiallyApplied => c.potentially_applied += 1, SyntheticWorkState::Committed => c.committed += 1, SyntheticWorkState::Unknown => c.unknown += 1, SyntheticWorkState::Canceled => c.canceled += 1 } }
            c
        };
        SyntheticConsentStatus {
            synthetic_only: true, real_user_consent: false, provenance: SYNTHETIC_PROVENANCE, boot_tag: self.boot_tag,
            projected: self.projection, reason: match self.projection { SyntheticConsentProjection::Ended(r) => Some(r), _ => None },
            policy_enabled: self.policy.enabled, policy_generation: self.policy.generation, now_us: self.now_us,
            current_session_id: current.as_ref().map(|r| r.session_id), current_receipt_digest: current.as_ref().map(|r| r.receipt_digest), current_expires_at_us: current.as_ref().map(|r| r.expires_at_us),
            receipt_count: self.receipts.len() as u64, termination_count: self.terminations.len() as u64, permit_count: self.permit_count, deny_count: self.deny_count, stop_count: self.stop_count,
            work_counts: counts,
        }
    }
}
