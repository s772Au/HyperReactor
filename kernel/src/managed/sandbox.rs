//! D6-0A safety-fact and approval skeleton.
//!
//! This module is deliberately NOT wired to Deployer, IsolatedWorker, a model
//! tool, tg, the wire protocol or a worker line protocol. It defines the
//! private proof vocabulary needed before a future, separately reviewed
//! sandboxed execution path may be considered.
//!
//! * SandboxFacts is an immutable snapshot of measured token/mitigation/job
//!   facts. It has private fields and no public constructor.
//! * SandboxObservation is an opaque host-only OS observation source (facts
//!   plus observation time) with private fields and no public constructor or
//!   serde implementation. Candidates cannot self-report facts into it.
//! * SandboxAttestation (alias Attestation) is a future artifact-bound,
//!   time-bounded statement over an observed snapshot. D6-0A mints none in
//!   production and requires a SandboxObservation for the checked constructor.
//! * ApprovalStamp is an operator-only, revocable approval bound to a
//!   candidate, artifact, toolchain, policy and domain. It has private fields,
//!   no public constructor and no serde implementation, and carries a unique
//!   stamp id plus a monotonic revocation epoch. OperatorAuthority has a
//!   private seal; its host entry is crate-private and test-only here.
//! * SandboxPolicy::evaluate is a pure decision function. The default policy
//!   rejects every untrusted execution regardless of supplied proofs. An
//!   explicitly future-enabled policy returns a future-only decision for
//!   complete, fresh, unrevoked, exactly bound attestation + approval. The
//!   public PolicyDecision is an opaque struct with a private kind field and
//!   NO Clone/Copy; its allow variants are private. External safe Rust cannot
//!   construct, destructure, clone or copy an allow/seal/lease to rebuild a
//!   permit for another domain. is_allowed() is true only for the reviewed
//!   path; the future decision carries a private DecisionLease bound to the
//!   exact approval stamp id, revocation epoch and domain.
//!   PolicyDecision::recheck_future_attested must be called by any future
//!   launch/commit gate; it is a point-in-time helper only, not an atomic
//!   permit or a live closure of revocation TOCTOU. Revocation must cancel
//!   in-flight work and the final launch/commit under the host revocation
//!   lock/epoch must recheck again.
//!
//! Round115 hardening addresses the pure-module portions of review B1-B4:
//! strict parsed/normalized SID checks, opaque host observation, opaque
//! non-clone decisions with reviewed/future distinction, revocation lease
//! recheck and final-gate documentation. B1 TOCTOU and B2 trusted attribution,
//! observation max-age and clock remain future live integration gates, not
//! closed by this skeleton. Nothing in D6-0A enables execution. Existing
//! Deployer::submit still returns Reject::UntrustedSource unconditionally for
//! TrustLevel::Untrusted and no production caller invokes this policy.
//! Existing reviewed/trusted deployment flows are unchanged. TrustLevel/origin
//! attribution and now_us remain explicit caller inputs: a future Host must
//! source them from trusted host attribution, OS measurement and a monotonic
//! trusted clock. A future integration must implement the real compile cell,
//! AppContainer hardening, operator approval command and independent
//! acceptance gates before consuming any future decision.
//!
//! Raw JSON cannot construct proof values: none implements serde
//! Serialize/Deserialize, proof fields are private and no proof type has a
//! public constructor. See docs/MANAGED.md section 11 and the D6 blueprint.
#[cfg(test)]
use crate::isolation::TokenFacts;
use crate::{
    isolation::MitigationFacts,
    managed::{Runtime, TrustLevel},
    native::{hex, sha256},
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Mandatory low integrity RID (SECURITY_MANDATORY_LOW_RID).
pub const LOW_INTEGRITY_RID: u32 = 0x1000;

static NEXT_STAMP_ID: AtomicU64 = AtomicU64::new(1);
const MAX_SID_AUTHORITY: u64 = 0xffff_ffff_ffff;
const MAX_SID_SUBAUTHORITIES: usize = 15;

/// Internal numeric Windows SID. Parsing is deliberately stricter than a
/// prefix check: only ASCII S-1-<authority decimal>-<subauthority decimal>...
/// with bounded numeric fields; leading zeroes are normalized rather than
/// treated as a different authority. Surrounding ASCII whitespace is trimmed
/// and the stored normalized form is always re-parsed by the predicate.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowsSid {
    revision: u8,
    authority: u64,
    subauthorities: Vec<u32>,
}

impl WindowsSid {
    fn parse(raw: &str) -> Result<Self, ()> {
        let text = raw.trim_matches(|c: char| c.is_ascii_whitespace());
        let mut parts = text.split('-');
        if parts.next() != Some("S") {
            return Err(());
        }
        let revision_text = parts.next().ok_or(())?;
        if !is_decimal(revision_text, 3) {
            return Err(());
        }
        let revision: u8 = revision_text.parse().map_err(|_| ())?;
        if revision != 1 {
            return Err(());
        }
        let authority_text = parts.next().ok_or(())?;
        if !is_decimal(authority_text, 20) {
            return Err(());
        }
        let authority: u64 = authority_text.parse().map_err(|_| ())?;
        if authority > MAX_SID_AUTHORITY {
            return Err(());
        }
        let mut subauthorities = Vec::new();
        for sub in parts {
            if subauthorities.len() >= MAX_SID_SUBAUTHORITIES || !is_decimal(sub, 10) {
                return Err(());
            }
            subauthorities.push(sub.parse::<u32>().map_err(|_| ())?);
        }
        if subauthorities.is_empty() {
            return Err(());
        }
        Ok(Self {
            revision,
            authority,
            subauthorities,
        })
    }

    fn normalized(&self) -> String {
        let mut out = format!("S-{}-{}", self.revision, self.authority);
        for sub in &self.subauthorities {
            out.push('-');
            out.push_str(&sub.to_string());
        }
        out
    }

    fn is_app_container(&self) -> bool {
        self.revision == 1
            && self.authority == 15
            && self.subauthorities.len() >= 3
            && self.subauthorities[0] == 2
            && self.subauthorities[1] == 1
    }

    fn is_capability(&self) -> bool {
        self.revision == 1 && self.authority == 15 && self.subauthorities.first() == Some(&3)
    }
}

fn is_decimal(text: &str, max_digits: usize) -> bool {
    !text.is_empty() && text.len() <= max_digits && text.bytes().all(|b| b.is_ascii_digit())
}

/// The governance domain an execution would run under. D6-0A only classifies
/// decisions; it launches neither domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
/// JSON cannot deserialize a domain claim into this type either.
///
/// ```compile_fail
/// let _: hyperreactor_kernel::managed::sandbox::ExecutionDomain = serde_json::from_str("sandboxed").unwrap();
/// ```
pub enum ExecutionDomain {
    /// Existing reviewed/trusted deployment path. The legacy Runtime selection
    /// remains as it was and is not changed by D6-0A.
    ReviewedLowIntegrity,
    /// Future unreviewed candidates: AppContainer plus verified facts and an
    /// operator-approved, artifact-bound attestation. No live path consumes
    /// this variant in D6-0A.
    SandboxedAppContainer,
}

/// Why measured facts do not prove the expected hardened AppContainer launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SandboxFactError {
    NotAppContainer,
    IntegrityNotLow(u32),
    Elevated,
    EnabledPrivileges(u32),
    MissingAppContainerSid,
    InvalidAppContainerSid(String),
    MalformedSid(String),
    CapabilityPresent(String),
    MissingHardening(&'static str),
    SingleProcessJobNotProven,
    KillOnCloseJobNotProven,
}

/// Facts that the host measured for a future sandboxed worker. Every field is
/// private; there is no public constructor and no serde implementation. A
/// future trusted launcher must fill this from real token, mitigation and job
/// observations. D6-0A carries the type and conservative predicate only; it
/// does not query Windows or launch a worker.
#[derive(Clone, Debug, PartialEq, Eq)]
/// ```compile_fail
/// let _: hyperreactor_kernel::managed::sandbox::SandboxFacts = serde_json::from_str("{\"app_container\":true}").unwrap();
/// ```
pub struct SandboxFacts {
    app_container: bool,
    integrity: u32,
    elevated: bool,
    app_container_sid: Option<String>,
    enabled_groups: Vec<String>,
    inactive_groups: Vec<String>,
    privileges: u32,
    mitigations: MitigationFacts,
    capabilities: Vec<String>,
    single_process_job: bool,
    kill_on_close_job: bool,
}

impl SandboxFacts {
    /// Check raw observations before they may back a future attestation. This
    /// is private and test-only in D6-0A: no production caller can turn
    /// caller-supplied booleans or raw token structs into SandboxFacts.
    #[cfg(test)]
    fn checked(
        token: TokenFacts,
        mitigations: MitigationFacts,
        capabilities: Vec<String>,
        single_process_job: bool,
        kill_on_close_job: bool,
    ) -> Result<Self, SandboxFactError> {
        let app_container_sid = token
            .app_container_sid
            .as_deref()
            .ok_or(SandboxFactError::MissingAppContainerSid)?;
        let parsed_app = WindowsSid::parse(app_container_sid)
            .map_err(|_| SandboxFactError::InvalidAppContainerSid(app_container_sid.to_owned()))?;
        if !parsed_app.is_app_container() {
            return Err(SandboxFactError::InvalidAppContainerSid(
                app_container_sid.to_owned(),
            ));
        }
        let mut enabled_groups = Vec::with_capacity(token.groups.len());
        for group in &token.groups {
            let parsed = WindowsSid::parse(group)
                .map_err(|_| SandboxFactError::MalformedSid(group.clone()))?;
            if parsed.is_capability() {
                return Err(SandboxFactError::CapabilityPresent(parsed.normalized()));
            }
            enabled_groups.push(parsed.normalized());
        }
        let mut inactive_groups = Vec::with_capacity(token.inactive_groups.len());
        for group in &token.inactive_groups {
            let parsed = WindowsSid::parse(group)
                .map_err(|_| SandboxFactError::MalformedSid(group.clone()))?;
            inactive_groups.push(parsed.normalized());
        }
        let facts = Self {
            app_container: token.app_container,
            integrity: token.integrity,
            elevated: token.elevated,
            app_container_sid: Some(parsed_app.normalized()),
            enabled_groups,
            inactive_groups,
            privileges: token.privileges,
            mitigations,
            capabilities,
            single_process_job,
            kill_on_close_job,
        };
        facts.expect_hardened()?;
        Ok(facts)
    }

    /// Whether this snapshot meets the D6-0A expected sandbox predicate. It is
    /// intentionally strict: AppContainer, low integrity, not elevated, zero
    /// privileges, AppContainer SID, no enabled capability SID, all six
    /// hardened mitigation bits and proven single-process/kill-on-close Job.
    /// Failure is never downgraded to the legacy runtime.
    pub fn meets_expected_sandbox(&self) -> bool {
        self.expect_hardened().is_ok()
    }

    /// Concrete reason this snapshot does not meet the expected predicate.
    pub fn expected_failure(&self) -> Option<SandboxFactError> {
        self.expect_hardened().err()
    }

    fn expect_hardened(&self) -> Result<(), SandboxFactError> {
        if !self.app_container {
            return Err(SandboxFactError::NotAppContainer);
        }
        if self.integrity != LOW_INTEGRITY_RID {
            return Err(SandboxFactError::IntegrityNotLow(self.integrity));
        }
        if self.elevated {
            return Err(SandboxFactError::Elevated);
        }
        if self.privileges != 0 {
            return Err(SandboxFactError::EnabledPrivileges(self.privileges));
        }
        let Some(sid) = &self.app_container_sid else {
            return Err(SandboxFactError::MissingAppContainerSid);
        };
        let parsed = WindowsSid::parse(sid)
            .map_err(|_| SandboxFactError::InvalidAppContainerSid(sid.clone()))?;
        if !parsed.is_app_container() {
            return Err(SandboxFactError::InvalidAppContainerSid(sid.clone()));
        }
        for group in &self.enabled_groups {
            let parsed = WindowsSid::parse(group)
                .map_err(|_| SandboxFactError::MalformedSid(group.clone()))?;
            if parsed.is_capability() {
                return Err(SandboxFactError::CapabilityPresent(parsed.normalized()));
            }
        }
        // Inactive capability groups grant nothing, but their SID syntax still
        // has to be valid on every predicate recheck (not only checked()).
        for group in &self.inactive_groups {
            WindowsSid::parse(group).map_err(|_| SandboxFactError::MalformedSid(group.clone()))?;
        }
        if let Some(capability) = self.capabilities.first() {
            return Err(SandboxFactError::CapabilityPresent(capability.clone()));
        }
        for (name, value) in [
            ("image_load", self.mitigations.image_load),
            ("strict_handle", self.mitigations.strict_handle),
            ("extension_point", self.mitigations.extension_point),
            ("font", self.mitigations.font),
            ("dynamic_code", self.mitigations.dynamic_code),
            ("dep", self.mitigations.dep),
        ] {
            if value & 0x1 != 0x1 {
                return Err(SandboxFactError::MissingHardening(name));
            }
        }
        if !self.single_process_job {
            return Err(SandboxFactError::SingleProcessJobNotProven);
        }
        if !self.kill_on_close_job {
            return Err(SandboxFactError::KillOnCloseJobNotProven);
        }
        Ok(())
    }

    pub fn app_container(&self) -> bool {
        self.app_container
    }
    pub fn integrity(&self) -> u32 {
        self.integrity
    }
    pub fn elevated(&self) -> bool {
        self.elevated
    }
    pub fn app_container_sid(&self) -> Option<&str> {
        self.app_container_sid.as_deref()
    }
    pub fn enabled_groups(&self) -> &[String] {
        &self.enabled_groups
    }
    pub fn inactive_groups(&self) -> &[String] {
        &self.inactive_groups
    }
    pub fn privileges(&self) -> u32 {
        self.privileges
    }
    pub fn mitigations(&self) -> MitigationFacts {
        self.mitigations
    }
    pub fn capabilities(&self) -> &[String] {
        &self.capabilities
    }
    pub fn single_process_job_proven(&self) -> bool {
        self.single_process_job
    }
    pub fn kill_on_close_job_proven(&self) -> bool {
        self.kill_on_close_job
    }
}

/// Opaque host-only OS observation of sandbox facts and measurement time.
///
/// Private fields, no public constructor and no serde implementation. A
/// candidate/caller cannot self-report facts through this type; future trusted
/// host measurement code must construct it (test fixtures model that seam).
/// The module still does not query the OS or produce one in production.
#[derive(Clone, Debug, PartialEq, Eq)]
/// ```compile_fail
/// let _: hyperreactor_kernel::managed::sandbox::SandboxObservation = serde_json::from_str("{\"facts\":{},\"observed_us\":1}").unwrap();
/// ```
pub struct SandboxObservation {
    facts: SandboxFacts,
    observed_us: u64,
}

impl SandboxObservation {
    /// Test-only trusted-observation fixture. Normal construction is not
    /// available to candidates or outside this module.
    #[cfg(test)]
    fn measured(facts: SandboxFacts, observed_us: u64) -> Self {
        Self { facts, observed_us }
    }

    pub fn facts(&self) -> &SandboxFacts {
        &self.facts
    }

    pub fn observed_us(&self) -> u64 {
        self.observed_us
    }
}
/// Future host-observed facts and artifact/domain binding. No serde impl and
/// no public constructor. Attestation is an alias kept for the blueprint's
/// shorter name. No production function returns this type in D6-0A, so every
/// real untrusted request fails closed.
#[derive(Clone, Debug, PartialEq, Eq)]
/// JSON cannot forge an artifact-bound attestation.
///
/// ```compile_fail
/// let _: hyperreactor_kernel::managed::sandbox::SandboxAttestation = serde_json::from_str("{\"domain\":\"SandboxedAppContainer\"}").unwrap();
/// ```
pub struct SandboxAttestation {
    domain: ExecutionDomain,
    candidate_digest: String,
    candidate_id: String,
    source_sha256: String,
    artifact_sha256: String,
    toolchain_digest: String,
    policy_digest: String,
    facts: SandboxFacts,
    observed_us: u64,
    issued_us: u64,
    expires_us: u64,
}

/// Blueprint name for SandboxAttestation; it is the same private-field type.
pub type Attestation = SandboxAttestation;

/// Why a future attestation could not be sealed from facts/provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttestationError {
    FactsNotExpected(SandboxFactError),
    InvalidCandidate(&'static str),
    InvalidDomain,
    InvalidInterval,
    ObservationAfterIssue,
}

impl SandboxAttestation {
    /// Test-only path modelling a future verified launcher. Production callers
    /// have no constructor in D6-0A.
    #[cfg(test)]
    fn seal_checked(
        domain: ExecutionDomain,
        candidate: &CandidateProvenance,
        observation: SandboxObservation,
        issued_us: u64,
        expires_us: u64,
    ) -> Result<Self, AttestationError> {
        if let Some(field) = invalid_provenance(candidate) {
            return Err(AttestationError::InvalidCandidate(field));
        }
        if domain != ExecutionDomain::SandboxedAppContainer {
            return Err(AttestationError::InvalidDomain);
        }
        let observed_us = observation.observed_us;
        let facts = observation.facts;
        facts
            .expect_hardened()
            .map_err(AttestationError::FactsNotExpected)?;
        if observed_us > issued_us {
            return Err(AttestationError::ObservationAfterIssue);
        }
        if issued_us >= expires_us {
            return Err(AttestationError::InvalidInterval);
        }
        Ok(Self {
            domain,
            candidate_digest: candidate.digest(),
            candidate_id: candidate.candidate_id.clone(),
            source_sha256: candidate.source_sha256.clone(),
            artifact_sha256: candidate.artifact_sha256.clone(),
            toolchain_digest: candidate.toolchain_digest.clone(),
            policy_digest: candidate.policy_digest.clone(),
            facts,
            observed_us,
            issued_us,
            expires_us,
        })
    }

    /// Test-only adversarial construction of an impossible proof; the policy
    /// still rechecks facts and domain before it can return an allow.
    #[cfg(test)]
    fn seal_unchecked(
        domain: ExecutionDomain,
        candidate: &CandidateProvenance,
        facts: SandboxFacts,
        issued_us: u64,
        expires_us: u64,
    ) -> Self {
        Self {
            domain,
            candidate_digest: candidate.digest(),
            candidate_id: candidate.candidate_id.clone(),
            source_sha256: candidate.source_sha256.clone(),
            artifact_sha256: candidate.artifact_sha256.clone(),
            toolchain_digest: candidate.toolchain_digest.clone(),
            policy_digest: candidate.policy_digest.clone(),
            facts,
            observed_us: issued_us,
            issued_us,
            expires_us,
        }
    }

    pub fn domain(&self) -> ExecutionDomain {
        self.domain
    }
    pub fn facts(&self) -> &SandboxFacts {
        &self.facts
    }
    pub fn observation_us(&self) -> u64 {
        self.observed_us
    }
    pub fn candidate_id(&self) -> &str {
        &self.candidate_id
    }
    pub fn artifact_sha256(&self) -> &str {
        &self.artifact_sha256
    }
    pub fn source_sha256(&self) -> &str {
        &self.source_sha256
    }
    pub fn toolchain_digest(&self) -> &str {
        &self.toolchain_digest
    }
    pub fn policy_digest(&self) -> &str {
        &self.policy_digest
    }
    pub fn issued_us(&self) -> u64 {
        self.issued_us
    }
    pub fn expires_us(&self) -> u64 {
        self.expires_us
    }
}

/// Where a candidate claims to come from. Origin is untrusted metadata until
/// the host assigns TrustLevel separately; a model-origin candidate cannot use
/// a trusted claim on this policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateOrigin {
    /// Produced by a model. It may only ever be a candidate, never trusted.
    Model,
    /// Supplied by a host operator/reviewer.
    Operator,
}

/// Artifact and evaluation provenance a proof binds. These are claims until
/// checked against approval, attestation and policy; they are not proof, are
/// never serde-deserialized, and changing any field changes digest().
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateProvenance {
    pub candidate_id: String,
    pub origin: CandidateOrigin,
    pub source_sha256: String,
    pub source_bytes: usize,
    pub language: String,
    pub compiler_id: String,
    pub toolchain_digest: String,
    pub artifact_sha256: String,
    pub policy_digest: String,
    pub created_us: u64,
    pub evaluation_report_digest: Option<String>,
}

impl CandidateProvenance {
    /// Canonical digest over every provenance field, for equality binding only
    /// (no secret, no signature).
    pub fn digest(&self) -> String {
        let mut text = String::from("hr-d6-0a-candidate-v1\n");
        push_field(&mut text, "candidate_id", &self.candidate_id);
        push_field(
            &mut text,
            "origin",
            match self.origin {
                CandidateOrigin::Model => "model",
                CandidateOrigin::Operator => "operator",
            },
        );
        push_field(&mut text, "source_sha256", &self.source_sha256);
        push_field(&mut text, "source_bytes", &self.source_bytes.to_string());
        push_field(&mut text, "language", &self.language);
        push_field(&mut text, "compiler_id", &self.compiler_id);
        push_field(&mut text, "toolchain_digest", &self.toolchain_digest);
        push_field(&mut text, "artifact_sha256", &self.artifact_sha256);
        push_field(&mut text, "policy_digest", &self.policy_digest);
        push_field(&mut text, "created_us", &self.created_us.to_string());
        match &self.evaluation_report_digest {
            Some(digest) => push_field(&mut text, "evaluation_report_digest", digest),
            None => push_field(&mut text, "evaluation_report_digest", "none"),
        }
        hex(&sha256(text.as_bytes()))
    }
}

fn push_field(out: &mut String, name: &str, value: &str) {
    out.push_str(name);
    out.push('=');
    out.push_str(&value.len().to_string());
    out.push(':');
    out.push_str(value);
    out.push('\n');
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
}

fn invalid_provenance(candidate: &CandidateProvenance) -> Option<&'static str> {
    if !valid_id(&candidate.candidate_id) {
        return Some("candidate_id");
    }
    if candidate.source_bytes == 0 {
        return Some("source_bytes");
    }
    if !matches!(candidate.language.as_str(), "rust" | "cpp") {
        return Some("language");
    }
    if candidate.compiler_id.is_empty() || candidate.compiler_id.len() > 128 {
        return Some("compiler_id");
    }
    if !valid_hash(&candidate.source_sha256) {
        return Some("source_sha256");
    }
    if !valid_hash(&candidate.toolchain_digest) {
        return Some("toolchain_digest");
    }
    if !valid_hash(&candidate.artifact_sha256) {
        return Some("artifact_sha256");
    }
    if !valid_hash(&candidate.policy_digest) {
        return Some("policy_digest");
    }
    if candidate
        .evaluation_report_digest
        .as_deref()
        .is_some_and(|digest| !valid_hash(digest))
    {
        return Some("evaluation_report_digest");
    }
    None
}

/// Limits for a future untrusted sandbox. D6-0A never applies them to a live
/// worker; they exist so policy digests bind the proposed ceiling and a later
/// slice can implement enforcement explicitly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UntrustedLimits {
    pub max_source_bytes: usize,
    pub wall_us: u64,
    pub cpu_us: u64,
    pub memory_bytes: usize,
    pub output_bytes: usize,
    pub total_output_bytes: usize,
    pub max_concurrent: usize,
    pub max_restarts: u32,
}

impl Default for UntrustedLimits {
    fn default() -> Self {
        Self {
            max_source_bytes: 64 * 1024,
            wall_us: 250_000,
            cpu_us: 100_000,
            memory_bytes: 128 * 1024 * 1024,
            output_bytes: 64 * 1024,
            total_output_bytes: 16 * 1024 * 1024,
            max_concurrent: 1,
            max_restarts: 0,
        }
    }
}

impl UntrustedLimits {
    fn valid(&self) -> bool {
        self.max_source_bytes > 0
            && self.wall_us > 0
            && self.cpu_us > 0
            && self.memory_bytes > 0
            && self.output_bytes > 0
            && self.total_output_bytes > 0
            && self.max_concurrent > 0
    }

    fn digest_part(&self) -> String {
        format!(
            "{},{},{},{},{},{},{},{}",
            self.max_source_bytes,
            self.wall_us,
            self.cpu_us,
            self.memory_bytes,
            self.output_bytes,
            self.total_output_bytes,
            self.max_concurrent,
            self.max_restarts
        )
    }
}

/// Why an operator could not mint or revoke an approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalError {
    InvalidOperator,
    InvalidCandidate(&'static str),
    InvalidDomain,
    InvalidInterval,
    NotIssuer,
}

/// Opaque host operator authority. The field is private and there is no public
/// constructor and no serde impl. A model JSON, tool, tg or worker protocol
/// cannot create this value. The future operator control plane is deliberately
/// not added in D6-0A.
#[derive(Debug)]
/// JSON cannot become an operator authority.
///
/// ```compile_fail
/// let _: hyperreactor_kernel::managed::sandbox::OperatorAuthority = serde_json::from_str("{\"operator_id\":\"operator-1\"}").unwrap();
/// ```
pub struct OperatorAuthority {
    operator_id: String,
}

impl OperatorAuthority {
    /// Reserved host entry for the later operator control plane. Compiled only
    /// for tests in D6-0A; no production code can obtain an authority.
    #[cfg(test)]
    fn operator_for_host(operator_id: &str) -> Result<Self, ApprovalError> {
        if !valid_id(operator_id) {
            return Err(ApprovalError::InvalidOperator);
        }
        Ok(Self {
            operator_id: operator_id.to_owned(),
        })
    }

    /// Issue an operator approval for a future sandboxed candidate. This is the
    /// only mint. It requires an existing opaque authority, binds every
    /// provenance field via digest, fixes the future sandbox domain and needs a
    /// non-empty validity interval. It never approves a legacy reviewed path
    /// nor writes a model/tool/worker record.
    pub fn issue_approval(
        &self,
        candidate: &CandidateProvenance,
        domain: ExecutionDomain,
        issued_us: u64,
        expires_us: u64,
    ) -> Result<ApprovalStamp, ApprovalError> {
        if let Some(field) = invalid_provenance(candidate) {
            return Err(ApprovalError::InvalidCandidate(field));
        }
        if candidate.created_us > issued_us {
            return Err(ApprovalError::InvalidCandidate("created_us"));
        }
        if domain != ExecutionDomain::SandboxedAppContainer {
            return Err(ApprovalError::InvalidDomain);
        }
        if issued_us >= expires_us {
            return Err(ApprovalError::InvalidInterval);
        }
        let stamp_id = NEXT_STAMP_ID.fetch_add(1, Ordering::Relaxed);
        Ok(ApprovalStamp {
            stamp_id,
            revocation_epoch: AtomicU64::new(0),
            domain,
            candidate_digest: candidate.digest(),
            candidate_id: candidate.candidate_id.clone(),
            source_sha256: candidate.source_sha256.clone(),
            artifact_sha256: candidate.artifact_sha256.clone(),
            toolchain_digest: candidate.toolchain_digest.clone(),
            policy_digest: candidate.policy_digest.clone(),
            approver: self.operator_id.clone(),
            issued_us,
            expires_us,
            revoked: AtomicBool::new(false),
        })
    }

    /// Revoke an approval issued by this operator. Monotonic and shared with
    /// every checker holding an ApprovalStamp reference; there is no unrevoke.
    pub fn revoke(&self, stamp: &ApprovalStamp) -> Result<bool, ApprovalError> {
        if self.operator_id != stamp.approver {
            return Err(ApprovalError::NotIssuer);
        }
        let changed = !stamp.revoked.swap(true, Ordering::SeqCst);
        if changed {
            stamp.revocation_epoch.fetch_add(1, Ordering::SeqCst);
        }
        Ok(changed)
    }
}

/// Operator-issued, candidate/artifact/domain-bound, expiring, revocable proof.
/// No serde, no public constructor, no Clone/Copy. Only an opaque
/// OperatorAuthority can mint it. Fields bind explicit artifact identifiers and
/// the full candidate digest so source/artifact/toolchain/policy/origin/
/// evaluation changes invalidate reuse.
#[derive(Debug)]
/// JSON cannot forge, clone or deserialize an approval.
///
/// ```compile_fail
/// let _: hyperreactor_kernel::managed::sandbox::ApprovalStamp = serde_json::from_str("{\"domain\":\"SandboxedAppContainer\",\"approved\":true}").unwrap();
/// ```
pub struct ApprovalStamp {
    stamp_id: u64,
    revocation_epoch: AtomicU64,
    domain: ExecutionDomain,
    candidate_digest: String,
    candidate_id: String,
    source_sha256: String,
    artifact_sha256: String,
    toolchain_digest: String,
    policy_digest: String,
    approver: String,
    issued_us: u64,
    expires_us: u64,
    revoked: AtomicBool,
}

impl ApprovalStamp {
    pub fn stamp_id(&self) -> u64 {
        self.stamp_id
    }
    pub fn revocation_epoch(&self) -> u64 {
        self.revocation_epoch.load(Ordering::SeqCst)
    }
    pub fn domain(&self) -> ExecutionDomain {
        self.domain
    }
    pub fn candidate_id(&self) -> &str {
        &self.candidate_id
    }
    pub fn artifact_sha256(&self) -> &str {
        &self.artifact_sha256
    }
    pub fn source_sha256(&self) -> &str {
        &self.source_sha256
    }
    pub fn toolchain_digest(&self) -> &str {
        &self.toolchain_digest
    }
    pub fn policy_digest(&self) -> &str {
        &self.policy_digest
    }
    pub fn approver(&self) -> &str {
        &self.approver
    }
    pub fn issued_us(&self) -> u64 {
        self.issued_us
    }
    pub fn expires_us(&self) -> u64 {
        self.expires_us
    }
    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::SeqCst)
    }
}

/// Pure host-owned policy configuration for the future D6 sandbox path. Default
/// is deny-all for untrusted: no limits, zero slots, zero freshness window. No
/// serde impl. A future-enabled policy does not enable execution; no production
/// caller consumes its allow.
#[derive(Clone, Debug, PartialEq, Eq)]
/// JSON cannot toggle the policy into accepting untrusted candidates.
///
/// ```compile_fail
/// let _: hyperreactor_kernel::managed::sandbox::SandboxPolicy = serde_json::from_str("{\"untrusted\":null,\"max_untrusted_slots\":99}").unwrap();
/// ```
pub struct SandboxPolicy {
    untrusted: Option<UntrustedLimits>,
    max_untrusted_slots: usize,
    attestation_max_age_us: u64,
    approval_max_age_us: u64,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            untrusted: None,
            max_untrusted_slots: 0,
            attestation_max_age_us: 0,
            approval_max_age_us: 0,
        }
    }
}

impl SandboxPolicy {
    /// Explicit opt-in for a future, separately reviewed sandbox slice. Pure
    /// decision data in D6-0A; it creates no slots and starts nothing. Invalid
    /// ceilings/intervals and zero slots fail-closed in evaluate().
    pub fn future_attested_sandbox(
        limits: UntrustedLimits,
        max_untrusted_slots: usize,
        attestation_max_age_us: u64,
        approval_max_age_us: u64,
    ) -> Self {
        Self {
            untrusted: Some(limits),
            max_untrusted_slots,
            attestation_max_age_us,
            approval_max_age_us,
        }
    }

    pub fn max_untrusted_slots(&self) -> usize {
        self.max_untrusted_slots
    }
    pub fn attestation_max_age_us(&self) -> u64 {
        self.attestation_max_age_us
    }
    pub fn approval_max_age_us(&self) -> u64 {
        self.approval_max_age_us
    }
    pub fn untrusted_limits(&self) -> Option<&UntrustedLimits> {
        self.untrusted.as_ref()
    }

    /// Stable digest of this exact policy configuration. Changing limits,
    /// slots or freshness windows invalidates prior proofs.
    pub fn digest(&self) -> String {
        let limits = self.untrusted.as_ref().map_or_else(
            || "none".to_owned(),
            |l| format!("some:{}", l.digest_part()),
        );
        let text = format!(
            "hr-d6-0a-sandbox-policy-v1\nuntrusted={limits}\nmax_untrusted_slots={}\nattestation_max_age_us={}\napproval_max_age_us={}\n",
            self.max_untrusted_slots, self.attestation_max_age_us, self.approval_max_age_us
        );
        hex(&sha256(text.as_bytes()))
    }

    /// Decide whether an execution may be considered by the D6 policy.
    ///
    /// Trusted reviewed operator-origin sources retain the legacy allow.
    /// Model-origin claims cannot self-claim trusted. Every untrusted request is
    /// denied by default. A future-enabled policy allows only
    /// AllowFutureAttestedSandbox after facts, domain, policy, artifact
    /// bindings, freshness and revocation checks all pass. No live Deployer
    /// path calls this function or consumes an allow.
    pub fn evaluate(
        &self,
        trust: TrustLevel,
        runtime: Runtime,
        candidate: &CandidateProvenance,
        attestation: Option<&SandboxAttestation>,
        approval: Option<&ApprovalStamp>,
        now_us: u64,
    ) -> PolicyDecision {
        if let Some(field) = invalid_provenance(candidate) {
            return PolicyDecision::deny(PolicyDenial::InvalidProvenance { field });
        }
        if trust == TrustLevel::Trusted {
            if candidate.origin != CandidateOrigin::Operator {
                return PolicyDecision::deny(PolicyDenial::TrustedOriginNotReviewed);
            }
            return PolicyDecision::reviewed();
        }
        if !matches!(runtime, Runtime::AppContainer) {
            return PolicyDecision::deny(PolicyDenial::SandboxClassUnsupported);
        }
        let policy_digest = self.digest();
        if candidate.policy_digest != policy_digest {
            return PolicyDecision::deny(PolicyDenial::PolicyDigestMismatch);
        }
        let Some(limits) = &self.untrusted else {
            return PolicyDecision::deny(PolicyDenial::UntrustedDisabled);
        };
        if !limits.valid() || self.max_untrusted_slots == 0 {
            return PolicyDecision::deny(PolicyDenial::NoUntrustedSlots);
        }
        if self.attestation_max_age_us == 0 || self.approval_max_age_us == 0 {
            return PolicyDecision::deny(PolicyDenial::InvalidPolicy);
        }
        if candidate.source_bytes > limits.max_source_bytes {
            return PolicyDecision::deny(PolicyDenial::SourceLimitExceeded);
        }
        let Some(attestation) = attestation else {
            return PolicyDecision::deny(PolicyDenial::MissingAttestation);
        };
        let Some(approval) = approval else {
            return PolicyDecision::deny(PolicyDenial::MissingApproval);
        };
        if attestation.domain != ExecutionDomain::SandboxedAppContainer {
            return PolicyDecision::deny(PolicyDenial::AttestationDomainMismatch {
                expected: ExecutionDomain::SandboxedAppContainer,
                actual: attestation.domain,
            });
        }
        if approval.domain != ExecutionDomain::SandboxedAppContainer {
            return PolicyDecision::deny(PolicyDenial::ApprovalDomainMismatch {
                expected: ExecutionDomain::SandboxedAppContainer,
                actual: approval.domain,
            });
        }
        if attestation.policy_digest != policy_digest || approval.policy_digest != policy_digest {
            return PolicyDecision::deny(PolicyDenial::PolicyDigestMismatch);
        }
        let candidate_digest = candidate.digest();
        if attestation.candidate_digest != candidate_digest {
            return PolicyDecision::deny(PolicyDenial::AttestationBindingMismatch {
                field: "candidate",
            });
        }
        if approval.candidate_digest != candidate_digest {
            return PolicyDecision::deny(PolicyDenial::ApprovalBindingMismatch {
                field: "candidate",
            });
        }
        if attestation.candidate_id != candidate.candidate_id
            || attestation.source_sha256 != candidate.source_sha256
            || attestation.artifact_sha256 != candidate.artifact_sha256
            || attestation.toolchain_digest != candidate.toolchain_digest
        {
            return PolicyDecision::deny(PolicyDenial::AttestationBindingMismatch {
                field: "artifact",
            });
        }
        if approval.candidate_id != candidate.candidate_id
            || approval.source_sha256 != candidate.source_sha256
            || approval.artifact_sha256 != candidate.artifact_sha256
            || approval.toolchain_digest != candidate.toolchain_digest
        {
            return PolicyDecision::deny(PolicyDenial::ApprovalBindingMismatch {
                field: "artifact",
            });
        }
        if let Err(error) = attestation.facts.expect_hardened() {
            return PolicyDecision::deny(PolicyDenial::AttestationFactsNotExpected(error));
        }
        if attestation.observed_us > attestation.issued_us {
            return PolicyDecision::deny(PolicyDenial::AttestationObservationAfterIssue);
        }
        if let Err(denial) = check_fresh(
            attestation.issued_us,
            attestation.expires_us,
            now_us,
            self.attestation_max_age_us,
            FreshnessKind::Attestation,
        ) {
            return PolicyDecision::deny(denial);
        }
        if approval.is_revoked() {
            return PolicyDecision::deny(PolicyDenial::ApprovalRevoked);
        }
        if let Err(denial) = check_fresh(
            approval.issued_us,
            approval.expires_us,
            now_us,
            self.approval_max_age_us,
            FreshnessKind::Approval,
        ) {
            return PolicyDecision::deny(denial);
        }
        PolicyDecision::future(DecisionLease {
            domain: ExecutionDomain::SandboxedAppContainer,
            stamp_id: approval.stamp_id,
            approval_epoch: approval.revocation_epoch(),
        })
    }
}

#[derive(Clone, Copy)]
enum FreshnessKind {
    Attestation,
    Approval,
}

fn check_fresh(
    issued_us: u64,
    expires_us: u64,
    now_us: u64,
    max_age_us: u64,
    kind: FreshnessKind,
) -> Result<(), PolicyDenial> {
    if issued_us >= expires_us {
        return Err(match kind {
            FreshnessKind::Attestation => PolicyDenial::AttestationInvalidInterval,
            FreshnessKind::Approval => PolicyDenial::ApprovalInvalidInterval,
        });
    }
    if now_us < issued_us {
        return Err(match kind {
            FreshnessKind::Attestation => PolicyDenial::AttestationNotYetValid,
            FreshnessKind::Approval => PolicyDenial::ApprovalNotYetValid,
        });
    }
    if now_us >= expires_us {
        return Err(match kind {
            FreshnessKind::Attestation => PolicyDenial::AttestationExpired,
            FreshnessKind::Approval => PolicyDenial::ApprovalExpired,
        });
    }
    if now_us - issued_us > max_age_us {
        return Err(match kind {
            FreshnessKind::Attestation => PolicyDenial::AttestationTooOld,
            FreshnessKind::Approval => PolicyDenial::ApprovalTooOld,
        });
    }
    Ok(())
}

/// Private sealed reviewed allow token. No Clone/Copy/PartialEq is needed:
/// the opaque PolicyDecision owns it and external code cannot name or build it.
#[derive(Debug, PartialEq, Eq)]
struct PolicySeal;

/// Opaque snapshot binding a future-only policy decision to one exact
/// ApprovalStamp identity, revocation epoch and governance domain. Private
/// fields, no public constructor, and NO Clone/Copy: a decision cannot be
/// copied or destructured into a seal/lease to rebuild another allow domain.
/// It is not a credential. Any launch/commit gate must recheck current state.
#[derive(Debug, PartialEq, Eq)]
pub struct DecisionLease {
    domain: ExecutionDomain,
    stamp_id: u64,
    approval_epoch: u64,
}

impl DecisionLease {
    pub fn approval_epoch(&self) -> u64 {
        self.approval_epoch
    }

    pub fn domain(&self) -> ExecutionDomain {
        self.domain
    }

    fn same_binding(&self, other: &Self) -> bool {
        self.domain == other.domain
            && self.stamp_id == other.stamp_id
            && self.approval_epoch == other.approval_epoch
    }

    /// Point-in-time check only. A concurrent revoke after this check still
    /// requires the caller's final atomic launch/commit gate and cancellation
    /// of in-flight work; this helper does not make a TOCTOU window disappear.
    pub fn is_current_for(&self, approval: &ApprovalStamp) -> bool {
        self.domain == ExecutionDomain::SandboxedAppContainer
            && !approval.is_revoked()
            && self.stamp_id == approval.stamp_id
            && self.approval_epoch == approval.revocation_epoch()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DecisionKind {
    AllowReviewed {
        domain: ExecutionDomain,
        _seal: PolicySeal,
    },
    AllowFutureAttestedSandbox {
        domain: ExecutionDomain,
        lease: DecisionLease,
    },
    Deny(PolicyDenial),
}

/// Opaque result of the pure D6 policy gate.
///
/// The decision has one private field and no public allow constructors. It is
/// deliberately NOT Clone/Copy, and its reviewed/future allow variants are
/// private: external Rust cannot destructure a seal or lease to reconstruct
/// an allow for another domain. Only crate-internal evaluate() mints values.
/// Only is_allowed()/is_reviewed_live_allow() for AllowReviewed is an existing
/// reviewed live allow; AllowFutureAttestedSandbox is future-only,
/// is_allowed() is false for it, and its lease must be rechecked at final
/// launch/commit. D6-0A has no consumer.
#[derive(Debug, PartialEq, Eq)]
/// ```compile_fail
/// let _ = hyperreactor_kernel::managed::sandbox::PolicyDecision { kind: todo!() };
/// ```
///
/// ```compile_fail
/// fn needs_clone<T: Clone>() {}
/// needs_clone::<hyperreactor_kernel::managed::sandbox::PolicyDecision>();
/// ```
///
/// ```compile_fail
/// fn needs_copy<T: Copy>() {}
/// needs_copy::<hyperreactor_kernel::managed::sandbox::DecisionLease>();
/// ```
///
/// ```compile_fail
/// fn needs_clone<T: Clone>() {}
/// needs_clone::<hyperreactor_kernel::managed::sandbox::DecisionLease>();
/// ```
///
/// ```compile_fail
/// fn needs_copy<T: Copy>() {}
/// needs_copy::<hyperreactor_kernel::managed::sandbox::PolicyDecision>();
/// ```
pub struct PolicyDecision {
    kind: DecisionKind,
}

impl PolicyDecision {
    fn deny(reason: PolicyDenial) -> Self {
        Self {
            kind: DecisionKind::Deny(reason),
        }
    }

    fn reviewed() -> Self {
        Self {
            kind: DecisionKind::AllowReviewed {
                domain: ExecutionDomain::ReviewedLowIntegrity,
                _seal: PolicySeal,
            },
        }
    }

    fn future(lease: DecisionLease) -> Self {
        Self {
            kind: DecisionKind::AllowFutureAttestedSandbox {
                domain: lease.domain,
                lease,
            },
        }
    }

    /// True ONLY for the existing reviewed trusted path. A future attested
    /// sandbox decision is deliberately not a live allow in D6-0A.
    pub fn is_allowed(&self) -> bool {
        matches!(self.kind, DecisionKind::AllowReviewed { .. })
    }
    pub fn is_reviewed_live_allow(&self) -> bool {
        matches!(self.kind, DecisionKind::AllowReviewed { .. })
    }
    pub fn is_future_attested_only(&self) -> bool {
        matches!(self.kind, DecisionKind::AllowFutureAttestedSandbox { .. })
    }
    pub fn is_denied(&self) -> bool {
        matches!(self.kind, DecisionKind::Deny(_))
    }
    pub fn denial(&self) -> Option<&PolicyDenial> {
        match &self.kind {
            DecisionKind::Deny(reason) => Some(reason),
            _ => None,
        }
    }
    pub fn domain(&self) -> Option<ExecutionDomain> {
        match &self.kind {
            DecisionKind::AllowReviewed { domain, .. }
            | DecisionKind::AllowFutureAttestedSandbox { domain, .. } => Some(*domain),
            DecisionKind::Deny(_) => None,
        }
    }
    pub fn future_lease(&self) -> Option<&DecisionLease> {
        match &self.kind {
            DecisionKind::AllowFutureAttestedSandbox { lease, .. } => Some(lease),
            _ => None,
        }
    }

    /// Mandatory point-in-time recheck helper for any future launch/commit
    /// gate that might consume a future decision. It checks the original
    /// decision domain and lease, re-runs the full pure policy against the same
    /// approval identity/revocation epoch and current now_us. An evaluated
    /// allow is not reusable after revocation, reapproval, policy/artifact
    /// change, or freshness expiry. This is NOT an atomic commit primitive:
    /// the future host must perform the final check under its revocation
    /// lock/epoch at launch/commit and cancel in-flight work when approval is
    /// revoked. D6-0A has no such consumer.
    pub fn recheck_future_attested(
        &self,
        policy: &SandboxPolicy,
        candidate: &CandidateProvenance,
        attestation: Option<&SandboxAttestation>,
        approval: Option<&ApprovalStamp>,
        now_us: u64,
    ) -> Result<(), PolicyDenial> {
        let DecisionKind::AllowFutureAttestedSandbox { domain, lease } = &self.kind else {
            return Err(PolicyDenial::NotFutureAttestedDecision);
        };
        if *domain != ExecutionDomain::SandboxedAppContainer || lease.domain != *domain {
            return Err(PolicyDenial::DecisionStale);
        }
        let Some(approval) = approval else {
            return Err(PolicyDenial::MissingApproval);
        };
        if approval.is_revoked() {
            return Err(PolicyDenial::ApprovalRevoked);
        }
        if !lease.is_current_for(approval) {
            return Err(PolicyDenial::DecisionStale);
        }
        let fresh = policy.evaluate(
            TrustLevel::Untrusted,
            Runtime::AppContainer,
            candidate,
            attestation,
            Some(approval),
            now_us,
        );
        if fresh.is_future_attested_only()
            && fresh.future_lease().is_some_and(|fresh_lease| {
                fresh_lease.same_binding(lease) && fresh_lease.domain == *domain
            })
        {
            Ok(())
        } else if let Some(reason) = fresh.denial() {
            Err(reason.clone())
        } else {
            Err(PolicyDenial::DecisionStale)
        }
    }
}

/// Concrete fail-closed policy denial reasons.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyDenial {
    InvalidProvenance {
        field: &'static str,
    },
    TrustedOriginNotReviewed,
    PolicyDigestMismatch,
    UntrustedDisabled,
    NoUntrustedSlots,
    InvalidPolicy,
    SourceLimitExceeded,
    SandboxClassUnsupported,
    MissingAttestation,
    MissingApproval,
    AttestationDomainMismatch {
        expected: ExecutionDomain,
        actual: ExecutionDomain,
    },
    ApprovalDomainMismatch {
        expected: ExecutionDomain,
        actual: ExecutionDomain,
    },
    AttestationBindingMismatch {
        field: &'static str,
    },
    ApprovalBindingMismatch {
        field: &'static str,
    },
    AttestationFactsNotExpected(SandboxFactError),
    AttestationObservationAfterIssue,
    AttestationInvalidInterval,
    AttestationNotYetValid,
    AttestationExpired,
    AttestationTooOld,
    ApprovalRevoked,
    ApprovalInvalidInterval,
    ApprovalNotYetValid,
    ApprovalExpired,
    ApprovalTooOld,
    NotFutureAttestedDecision,
    DecisionStale,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(n: u64) -> String {
        format!("{n:064x}")
    }

    fn provenance(policy: &SandboxPolicy) -> CandidateProvenance {
        CandidateProvenance {
            candidate_id: "candidate-7".to_owned(),
            origin: CandidateOrigin::Model,
            source_sha256: hash(1),
            source_bytes: 2048,
            language: "rust".to_owned(),
            compiler_id: "reviewed-rustc-fixture".to_owned(),
            toolchain_digest: hash(2),
            artifact_sha256: hash(3),
            policy_digest: policy.digest(),
            created_us: 50,
            evaluation_report_digest: Some(hash(4)),
        }
    }

    fn enabled_policy() -> SandboxPolicy {
        SandboxPolicy::future_attested_sandbox(UntrustedLimits::default(), 2, 10_000, 20_000)
    }

    fn token() -> TokenFacts {
        TokenFacts {
            integrity: LOW_INTEGRITY_RID,
            app_container: true,
            app_container_sid: Some("S-1-15-2-1-123456-789".to_owned()),
            elevated: false,
            groups: vec!["S-1-1-0".to_owned()],
            inactive_groups: vec!["S-1-5-32-544".to_owned()],
            privileges: 0,
            privilege_details: Vec::new(),
            capabilities: Vec::new(),
        }
    }

    fn mitigations() -> MitigationFacts {
        MitigationFacts {
            image_load: 1,
            strict_handle: 1,
            extension_point: 1,
            font: 1,
            dynamic_code: 1,
            system_call_disable: 0,
            child_process: 0,
            dep: 1,
        }
    }

    fn facts() -> SandboxFacts {
        SandboxFacts::checked(token(), mitigations(), Vec::new(), true, true).unwrap()
    }

    fn observation() -> SandboxObservation {
        SandboxObservation::measured(facts(), 900)
    }

    fn attestation(_policy: &SandboxPolicy, candidate: &CandidateProvenance) -> SandboxAttestation {
        SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            candidate,
            observation(),
            1_000,
            5_000,
        )
        .unwrap()
    }

    fn approval(candidate: &CandidateProvenance) -> ApprovalStamp {
        let operator = OperatorAuthority::operator_for_host("operator-1").unwrap();
        operator
            .issue_approval(
                candidate,
                ExecutionDomain::SandboxedAppContainer,
                1_100,
                6_000,
            )
            .unwrap()
    }

    #[test]
    fn default_policy_denies_untrusted_even_with_valid_future_proofs() {
        let deny_all = SandboxPolicy::default();
        let candidate = provenance(&deny_all);
        let att = attestation(&deny_all, &candidate);
        let stamp = approval(&candidate);
        let decision = deny_all.evaluate(
            TrustLevel::Untrusted,
            Runtime::AppContainer,
            &candidate,
            Some(&att),
            Some(&stamp),
            1_200,
        );
        assert_eq!(
            decision,
            PolicyDecision::deny(PolicyDenial::UntrustedDisabled)
        );
        assert!(!decision.is_allowed());
        assert_eq!(
            SandboxPolicy::default().evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                None,
                None,
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::UntrustedDisabled)
        );
    }

    #[test]
    fn existing_reviewed_trusted_path_is_allowed_but_model_origin_cannot_claim_trusted() {
        let deny_all = SandboxPolicy::default();
        let reviewed = CandidateProvenance {
            origin: CandidateOrigin::Operator,
            ..provenance(&deny_all)
        };
        for runtime in [Runtime::TrustedLowIntegrity, Runtime::AppContainer] {
            assert_eq!(
                deny_all.evaluate(TrustLevel::Trusted, runtime, &reviewed, None, None, 1_200),
                PolicyDecision::reviewed(),
                "legacy trusted runtime choice stays allowed; policy is not wired to Deployer"
            );
        }
        let model_claims_trust = provenance(&deny_all);
        assert_eq!(
            deny_all.evaluate(
                TrustLevel::Trusted,
                Runtime::TrustedLowIntegrity,
                &model_claims_trust,
                None,
                None,
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::TrustedOriginNotReviewed)
        );
        // Even valid future proofs cannot convert a model-origin claim into reviewed trust.
        let enabled = enabled_policy();
        let candidate = provenance(&enabled);
        let att = attestation(&enabled, &candidate);
        let stamp = approval(&candidate);
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Trusted,
                Runtime::AppContainer,
                &candidate,
                Some(&att),
                Some(&stamp),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::TrustedOriginNotReviewed)
        );
    }

    #[test]
    fn explicit_future_policy_allows_only_complete_fresh_unrevoked_proofs() {
        let enabled = enabled_policy();
        let candidate = provenance(&enabled);
        let att = attestation(&enabled, &candidate);
        let stamp = approval(&candidate);
        let decision = enabled.evaluate(
            TrustLevel::Untrusted,
            Runtime::AppContainer,
            &candidate,
            Some(&att),
            Some(&stamp),
            1_200,
        );
        assert!(decision.is_future_attested_only());
        assert!(
            !decision.is_allowed(),
            "future decision is not a live allow"
        );
        assert!(
            !decision.is_reviewed_live_allow(),
            "future allow is not a reviewed live allow"
        );
        let lease = decision.future_lease().expect("future decision is leased");
        assert_eq!(lease.approval_epoch(), 0);
        assert!(lease.is_current_for(&stamp));
        assert_eq!(
            decision
                .recheck_future_attested(&enabled, &candidate, Some(&att), Some(&stamp), 1_200,),
            Ok(()),
            "a current decision revalidates before the future launch/commit gate"
        );
    }

    #[test]
    fn untrusted_rejects_missing_proofs_unsupported_runtime_and_invalid_policy() {
        let enabled = enabled_policy();
        let candidate = provenance(&enabled);
        let att = attestation(&enabled, &candidate);
        let stamp = approval(&candidate);
        let decide = |runtime, a: Option<&SandboxAttestation>, s: Option<&ApprovalStamp>| {
            enabled.evaluate(TrustLevel::Untrusted, runtime, &candidate, a, s, 1_200)
        };
        assert_eq!(
            decide(Runtime::TrustedLowIntegrity, Some(&att), Some(&stamp)),
            PolicyDecision::deny(PolicyDenial::SandboxClassUnsupported)
        );
        assert_eq!(
            decide(Runtime::AppContainer, None, None),
            PolicyDecision::deny(PolicyDenial::MissingAttestation)
        );
        assert_eq!(
            decide(Runtime::AppContainer, Some(&att), None),
            PolicyDecision::deny(PolicyDenial::MissingApproval)
        );
        assert_eq!(
            decide(Runtime::AppContainer, None, Some(&stamp)),
            PolicyDecision::deny(PolicyDenial::MissingAttestation)
        );

        let no_slots =
            SandboxPolicy::future_attested_sandbox(UntrustedLimits::default(), 0, 10_000, 20_000);
        let c = provenance(&no_slots);
        let a = attestation(&no_slots, &c);
        let s = approval(&c);
        assert_eq!(
            no_slots.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &c,
                Some(&a),
                Some(&s),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::NoUntrustedSlots)
        );
        let no_age =
            SandboxPolicy::future_attested_sandbox(UntrustedLimits::default(), 1, 0, 20_000);
        let c = provenance(&no_age);
        let a = attestation(&no_age, &c);
        let s = approval(&c);
        assert_eq!(
            no_age.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &c,
                Some(&a),
                Some(&s),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::InvalidPolicy)
        );
        let mut limits = UntrustedLimits::default();
        limits.wall_us = 0;
        let invalid = SandboxPolicy::future_attested_sandbox(limits, 1, 10_000, 20_000);
        let c = provenance(&invalid);
        let a = attestation(&invalid, &c);
        let s = approval(&c);
        assert_eq!(
            invalid.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &c,
                Some(&a),
                Some(&s),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::NoUntrustedSlots)
        );
    }

    #[test]
    fn sandbox_facts_fail_closed_for_each_missing_or_wrong_fact() {
        assert!(facts().meets_expected_sandbox());
        let expect = |token: TokenFacts,
                      mitigations: MitigationFacts,
                      capabilities: Vec<String>,
                      single: bool,
                      kill: bool,
                      wanted: SandboxFactError| {
            assert_eq!(
                SandboxFacts::checked(token, mitigations, capabilities, single, kill),
                Err(wanted)
            );
        };
        let mut t = token();
        t.app_container = false;
        expect(
            t,
            mitigations(),
            vec![],
            true,
            true,
            SandboxFactError::NotAppContainer,
        );
        let mut t = token();
        t.integrity = 0x2000;
        expect(
            t,
            mitigations(),
            vec![],
            true,
            true,
            SandboxFactError::IntegrityNotLow(0x2000),
        );
        let mut t = token();
        t.elevated = true;
        expect(
            t,
            mitigations(),
            vec![],
            true,
            true,
            SandboxFactError::Elevated,
        );
        let mut t = token();
        t.privileges = 1;
        expect(
            t,
            mitigations(),
            vec![],
            true,
            true,
            SandboxFactError::EnabledPrivileges(1),
        );
        let mut t = token();
        t.app_container_sid = None;
        expect(
            t,
            mitigations(),
            vec![],
            true,
            true,
            SandboxFactError::MissingAppContainerSid,
        );
        let mut t = token();
        t.app_container_sid = Some("S-1-5-21-ordinary-user".to_owned());
        expect(
            t,
            mitigations(),
            vec![],
            true,
            true,
            SandboxFactError::InvalidAppContainerSid("S-1-5-21-ordinary-user".to_owned()),
        );
        let mut t = token();
        t.groups.push("S-1-15-3-1".to_owned());
        expect(
            t,
            mitigations(),
            vec![],
            true,
            true,
            SandboxFactError::CapabilityPresent("S-1-15-3-1".to_owned()),
        );
        expect(
            token(),
            mitigations(),
            vec!["internetClient".to_owned()],
            true,
            true,
            SandboxFactError::CapabilityPresent("internetClient".to_owned()),
        );
        for name in [
            "image_load",
            "strict_handle",
            "extension_point",
            "font",
            "dynamic_code",
            "dep",
        ] {
            let mut m = mitigations();
            match name {
                "image_load" => m.image_load = 0,
                "strict_handle" => m.strict_handle = 0,
                "extension_point" => m.extension_point = 0,
                "font" => m.font = 0,
                "dynamic_code" => m.dynamic_code = 0,
                "dep" => m.dep = 0,
                _ => unreachable!(),
            }
            expect(
                token(),
                m,
                vec![],
                true,
                true,
                SandboxFactError::MissingHardening(name),
            );
        }
        expect(
            token(),
            mitigations(),
            vec![],
            false,
            true,
            SandboxFactError::SingleProcessJobNotProven,
        );
        expect(
            token(),
            mitigations(),
            vec![],
            true,
            false,
            SandboxFactError::KillOnCloseJobNotProven,
        );
    }

    #[test]
    fn strict_sid_parser_normalizes_and_rejects_malformed_or_wrong_authority_sids() {
        let parsed = WindowsSid::parse("  S-1-15-2-1-000123456-0789  ").unwrap();
        assert_eq!(parsed.normalized(), "S-1-15-2-1-123456-789");
        assert!(parsed.is_app_container());
        let max = WindowsSid::parse("S-1-15-2-1-4294967295").unwrap();
        assert!(max.is_app_container());
        assert_eq!(max.subauthorities.last(), Some(&u32::MAX));
        assert_eq!(
            WindowsSid::parse("S-1-15-02-1-123456-789")
                .unwrap()
                .normalized(),
            "S-1-15-2-1-123456-789"
        );
        let max = WindowsSid::parse("S-1-281474976710655-4294967295").unwrap();
        assert_eq!(max.authority, MAX_SID_AUTHORITY);
        assert!(!max.is_app_container());
        assert!(WindowsSid::parse(&format!("S-1-15-{}", ["2"; 16].join("-"))).is_err());

        let malformed = [
            "",
            "S",
            "S-1",
            "s-1-15-2-1-123",
            "1-15-2-1-123",
            "S-2-15-2-1-123",
            "S-0-15-2-1-123",
            "S-1-15-2-1-123-",
            "S-1-15-2-1--123",
            "S-1-15-2--2-1-123",
            "S-1-15-2-1- 123",
            "S-1-15-2-1-12 3",
            "S-1-15-2-1-+123",
            "S-1-15-2-1--1",
            "S-1-15-2-1-0x10",
            "S-1-15-2-1-123-abc",
            "S-1-15-2-1-4294967296",
            "S-1-281474976710656-1",
        ];
        for raw in malformed {
            assert!(
                WindowsSid::parse(raw).is_err(),
                "malformed SID accepted: {raw:?}"
            );
            let mut t = token();
            t.app_container_sid = Some(raw.to_owned());
            assert_eq!(
                SandboxFacts::checked(t, mitigations(), Vec::new(), true, true),
                Err(SandboxFactError::InvalidAppContainerSid(raw.to_owned())),
                "facts must reject malformed SID without accepting its prefix: {raw:?}"
            );
        }
        let wrong_authority = [
            "S-1-15-3-1-123456-789",
            "S-1-15-2-2-123456-789",
            "S-1-15-2-0-123456-789",
            "S-1-16-2-1-123456-789",
        ];
        for raw in wrong_authority {
            assert!(
                WindowsSid::parse(raw).is_ok(),
                "grammar valid but wrong authority/RID: {raw}"
            );
            let mut t = token();
            t.app_container_sid = Some(raw.to_owned());
            assert_eq!(
                SandboxFacts::checked(t, mitigations(), Vec::new(), true, true),
                Err(SandboxFactError::InvalidAppContainerSid(raw.to_owned())),
                "wrong authority/subauthority must not pass AppContainer predicate: {raw}"
            );
        }

        // Surrounding whitespace and decimal leading zeroes normalize; the
        // stored facts use canonical strings.
        let mut padded = token();
        padded.app_container_sid = Some("  S-1-15-2-1-000123456-0789  ".to_owned());
        padded.groups = vec!["S-1-1-0000".to_owned()];
        padded.inactive_groups = vec!["S-1-5-32-0544".to_owned()];
        let normalized =
            SandboxFacts::checked(padded, mitigations(), Vec::new(), true, true).unwrap();
        assert_eq!(
            normalized.app_container_sid(),
            Some("S-1-15-2-1-123456-789")
        );
        assert_eq!(normalized.enabled_groups(), &["S-1-1-0".to_owned()]);
        assert_eq!(normalized.inactive_groups(), &["S-1-5-32-544".to_owned()]);

        // Capability classification is by parsed authority/RID, not substring.
        let mut t = token();
        t.groups = vec!["S-1-15-3-0001".to_owned()];
        assert_eq!(
            SandboxFacts::checked(t, mitigations(), Vec::new(), true, true),
            Err(SandboxFactError::CapabilityPresent("S-1-15-3-1".to_owned()))
        );
        let mut t = token();
        t.groups = vec!["S-1-15-3-bad".to_owned()];
        assert_eq!(
            SandboxFacts::checked(t, mitigations(), Vec::new(), true, true),
            Err(SandboxFactError::MalformedSid("S-1-15-3-bad".to_owned()))
        );
        let mut t = token();
        t.inactive_groups = vec!["S-1-15-2-bad".to_owned()];
        assert_eq!(
            SandboxFacts::checked(t, mitigations(), Vec::new(), true, true),
            Err(SandboxFactError::MalformedSid("S-1-15-2-bad".to_owned()))
        );
        let mut unchecked_bad_inactive = facts();
        unchecked_bad_inactive.inactive_groups = vec!["S-1-15-2-bad".to_owned()];
        assert_eq!(
            unchecked_bad_inactive.expected_failure(),
            Some(SandboxFactError::MalformedSid("S-1-15-2-bad".to_owned())),
            "expect_hardened rechecks inactive-group syntax too"
        );
        let mut t = token();
        t.app_container_sid = Some("S-1-15-2-1".to_owned());
        assert_eq!(
            SandboxFacts::checked(t, mitigations(), Vec::new(), true, true),
            Err(SandboxFactError::InvalidAppContainerSid(
                "S-1-15-2-1".to_owned()
            ))
        );
    }

    #[test]
    fn attestation_mint_rejects_bad_facts_domain_provenance_interval_and_policy_rechecks_forged_facts()
     {
        let enabled = enabled_policy();
        let candidate = provenance(&enabled);
        assert_eq!(
            SandboxAttestation::seal_checked(
                ExecutionDomain::ReviewedLowIntegrity,
                &candidate,
                observation(),
                1_000,
                5_000
            ),
            Err(AttestationError::InvalidDomain)
        );
        assert_eq!(
            SandboxAttestation::seal_checked(
                ExecutionDomain::SandboxedAppContainer,
                &candidate,
                observation(),
                5_000,
                5_000
            ),
            Err(AttestationError::InvalidInterval)
        );
        let raw_bad = SandboxFacts {
            app_container: false,
            ..facts()
        };
        assert_eq!(
            raw_bad.expected_failure(),
            Some(SandboxFactError::NotAppContainer)
        );
        assert_eq!(
            SandboxAttestation::seal_checked(
                ExecutionDomain::SandboxedAppContainer,
                &candidate,
                SandboxObservation::measured(raw_bad.clone(), 900),
                1_000,
                5_000
            ),
            Err(AttestationError::FactsNotExpected(
                SandboxFactError::NotAppContainer
            ))
        );
        let forged = SandboxAttestation::seal_unchecked(
            ExecutionDomain::SandboxedAppContainer,
            &candidate,
            raw_bad,
            1_000,
            5_000,
        );
        let stamp = approval(&candidate);
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&forged),
                Some(&stamp),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::AttestationFactsNotExpected(
                SandboxFactError::NotAppContainer
            ))
        );
        let mut bad_candidate = candidate.clone();
        bad_candidate.artifact_sha256 = "not-a-hash".to_owned();
        assert_eq!(
            SandboxAttestation::seal_checked(
                ExecutionDomain::SandboxedAppContainer,
                &bad_candidate,
                observation(),
                1_000,
                5_000
            ),
            Err(AttestationError::InvalidCandidate("artifact_sha256"))
        );
        assert_eq!(
            SandboxAttestation::seal_checked(
                ExecutionDomain::SandboxedAppContainer,
                &candidate,
                observation(),
                5_000,
                1_000
            ),
            Err(AttestationError::InvalidInterval)
        );
        let late_observation = SandboxObservation::measured(facts(), 1_001);
        assert_eq!(late_observation.observed_us(), 1_001);
        assert_eq!(
            SandboxAttestation::seal_checked(
                ExecutionDomain::SandboxedAppContainer,
                &candidate,
                late_observation,
                1_000,
                5_000
            ),
            Err(AttestationError::ObservationAfterIssue),
            "a host observation newer than the attestation issue time cannot be claimed"
        );
        let mut forged_time = SandboxAttestation::seal_unchecked(
            ExecutionDomain::SandboxedAppContainer,
            &candidate,
            facts(),
            1_000,
            5_000,
        );
        forged_time.observed_us = 1_001;
        let stamp = approval(&candidate);
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&forged_time),
                Some(&stamp),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::AttestationObservationAfterIssue),
            "policy also rechecks the observation timestamp on an internally forged proof"
        );
    }

    #[test]
    fn proof_freshness_has_exact_issue_expiry_and_max_age_boundaries() {
        let enabled = enabled_policy(); // attestation age 10_000, approval age 20_000
        let candidate = provenance(&enabled);
        let att = attestation(&enabled, &candidate); // [1000,5000)
        let stamp = approval(&candidate); // [1100,6000)
        let decide = |now| {
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&att),
                Some(&stamp),
                now,
            )
        };
        assert_eq!(
            decide(999),
            PolicyDecision::deny(PolicyDenial::AttestationNotYetValid)
        );
        assert_eq!(
            decide(1_000),
            PolicyDecision::deny(PolicyDenial::ApprovalNotYetValid)
        );
        assert_eq!(
            decide(1_099),
            PolicyDecision::deny(PolicyDenial::ApprovalNotYetValid)
        );
        assert!(decide(1_100).is_future_attested_only());
        assert!(decide(4_999).is_future_attested_only());
        assert_eq!(
            decide(5_000),
            PolicyDecision::deny(PolicyDenial::AttestationExpired)
        );
        let long_att = SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            &candidate,
            observation(),
            1_000,
            100_000,
        )
        .unwrap();
        let early_stamp = approval(&candidate);
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&long_att),
                Some(&early_stamp),
                6_000
            ),
            PolicyDecision::deny(PolicyDenial::ApprovalExpired)
        );
        let long_att = SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            &candidate,
            observation(),
            1_000,
            500_000,
        )
        .unwrap();
        let long_stamp = operator_issue_for_test(&candidate, 1_000, 500_000);
        assert!(
            enabled
                .evaluate(
                    TrustLevel::Untrusted,
                    Runtime::AppContainer,
                    &candidate,
                    Some(&long_att),
                    Some(&long_stamp),
                    11_000
                )
                .is_future_attested_only()
        );
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&long_att),
                Some(&long_stamp),
                11_001
            ),
            PolicyDecision::deny(PolicyDenial::AttestationTooOld)
        );
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&long_att),
                Some(&long_stamp),
                21_000
            ),
            PolicyDecision::deny(PolicyDenial::AttestationTooOld)
        );
        let mut aged = candidate.clone();
        aged.created_us = 0;
        let fresh_att = SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            &aged,
            observation(),
            500_000,
            600_000,
        )
        .unwrap();
        let old_approval = operator_issue_for_test(&aged, 0, 600_000);
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &aged,
                Some(&fresh_att),
                Some(&old_approval),
                500_000
            ),
            PolicyDecision::deny(PolicyDenial::ApprovalTooOld)
        );
    }

    fn operator_issue_for_test(
        candidate: &CandidateProvenance,
        issued: u64,
        expires: u64,
    ) -> ApprovalStamp {
        OperatorAuthority::operator_for_host("operator-1")
            .unwrap()
            .issue_approval(
                candidate,
                ExecutionDomain::SandboxedAppContainer,
                issued,
                expires,
            )
            .unwrap()
    }

    #[test]
    fn revoked_approval_is_revoked_for_all_checkers_and_cannot_revive() {
        let enabled = enabled_policy();
        let candidate = provenance(&enabled);
        let att = attestation(&enabled, &candidate);
        let stamp = approval(&candidate);
        let operator = OperatorAuthority::operator_for_host("operator-1").unwrap();
        let decision = enabled.evaluate(
            TrustLevel::Untrusted,
            Runtime::AppContainer,
            &candidate,
            Some(&att),
            Some(&stamp),
            1_200,
        );
        assert!(decision.is_future_attested_only());
        assert!(!decision.is_allowed());
        assert_eq!(stamp.revocation_epoch(), 0);
        assert!(decision.future_lease().unwrap().is_current_for(&stamp));
        assert_eq!(
            decision.recheck_future_attested(&enabled, &candidate, Some(&att), Some(&stamp), 1_200),
            Ok(()),
            "recheck succeeds before revocation"
        );
        assert_eq!(operator.revoke(&stamp), Ok(true));
        assert!(stamp.is_revoked());
        assert_eq!(stamp.revocation_epoch(), 1);
        assert!(!decision.future_lease().unwrap().is_current_for(&stamp));
        assert_eq!(
            decision.recheck_future_attested(&enabled, &candidate, Some(&att), Some(&stamp), 1_200),
            Err(PolicyDenial::ApprovalRevoked),
            "evaluate-then-revoke invalidates the previously returned future decision"
        );
        assert_eq!(operator.revoke(&stamp), Ok(false));
        assert_eq!(
            stamp.revocation_epoch(),
            1,
            "idempotent revoke does not move epoch again"
        );
        let replacement = approval(&candidate);
        assert_ne!(replacement.stamp_id(), stamp.stamp_id());
        assert_eq!(
            decision.recheck_future_attested(
                &enabled,
                &candidate,
                Some(&att),
                Some(&replacement),
                1_200
            ),
            Err(PolicyDenial::DecisionStale),
            "old decision is bound to the exact revoked approval identity, not a replacement"
        );
        let replacement_decision = enabled.evaluate(
            TrustLevel::Untrusted,
            Runtime::AppContainer,
            &candidate,
            Some(&att),
            Some(&replacement),
            1_200,
        );
        assert_eq!(
            replacement_decision.recheck_future_attested(
                &enabled,
                &candidate,
                Some(&att),
                Some(&replacement),
                1_200
            ),
            Ok(()),
            "a fresh evaluation for the replacement approval has its own lease"
        );
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&att),
                Some(&stamp),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::ApprovalRevoked)
        );
        let other = OperatorAuthority::operator_for_host("operator-2").unwrap();
        assert_eq!(other.revoke(&stamp), Err(ApprovalError::NotIssuer));
    }

    #[test]
    fn cross_artifact_source_candidate_and_policy_bindings_are_rejected() {
        let enabled = enabled_policy();
        let candidate = provenance(&enabled);
        let att = attestation(&enabled, &candidate);
        let stamp = approval(&candidate);
        assert!(
            enabled
                .evaluate(
                    TrustLevel::Untrusted,
                    Runtime::AppContainer,
                    &candidate,
                    Some(&att),
                    Some(&stamp),
                    1_200
                )
                .is_future_attested_only()
        );
        let mutations: [(&str, CandidateProvenance); 7] = [
            (
                "candidate_id",
                CandidateProvenance {
                    candidate_id: "another-candidate".to_owned(),
                    ..candidate.clone()
                },
            ),
            (
                "source_sha256",
                CandidateProvenance {
                    source_sha256: hash(21),
                    ..candidate.clone()
                },
            ),
            (
                "artifact_sha256",
                CandidateProvenance {
                    artifact_sha256: hash(22),
                    ..candidate.clone()
                },
            ),
            (
                "toolchain_digest",
                CandidateProvenance {
                    toolchain_digest: hash(23),
                    ..candidate.clone()
                },
            ),
            (
                "language",
                CandidateProvenance {
                    language: "cpp".to_owned(),
                    ..candidate.clone()
                },
            ),
            (
                "origin",
                CandidateProvenance {
                    origin: CandidateOrigin::Operator,
                    ..candidate.clone()
                },
            ),
            (
                "evaluation_report_digest",
                CandidateProvenance {
                    evaluation_report_digest: Some(hash(24)),
                    ..candidate.clone()
                },
            ),
        ];
        for (field, changed) in mutations {
            assert_eq!(
                enabled.evaluate(
                    TrustLevel::Untrusted,
                    Runtime::AppContainer,
                    &changed,
                    Some(&att),
                    Some(&stamp),
                    1_200
                ),
                PolicyDecision::deny(PolicyDenial::AttestationBindingMismatch {
                    field: "candidate"
                }),
                "changed provenance field {field} must invalidate both old proofs"
            );
            let att_changed = SandboxAttestation::seal_checked(
                ExecutionDomain::SandboxedAppContainer,
                &changed,
                observation(),
                1_000,
                5_000,
            )
            .unwrap();
            assert_eq!(
                enabled.evaluate(
                    TrustLevel::Untrusted,
                    Runtime::AppContainer,
                    &changed,
                    Some(&att_changed),
                    Some(&stamp),
                    1_200
                ),
                PolicyDecision::deny(PolicyDenial::ApprovalBindingMismatch { field: "candidate" }),
                "old approval for {field} change must not approve new candidate"
            );
        }
        let changed_policy = SandboxPolicy::future_attested_sandbox(
            UntrustedLimits {
                wall_us: 250_001,
                ..UntrustedLimits::default()
            },
            2,
            10_000,
            20_000,
        );
        assert_ne!(enabled.digest(), changed_policy.digest());
        assert_eq!(
            changed_policy.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&att),
                Some(&stamp),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::PolicyDigestMismatch)
        );
        let mut provenance_policy_changed = candidate.clone();
        provenance_policy_changed.policy_digest = changed_policy.digest();
        assert_eq!(
            changed_policy.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &provenance_policy_changed,
                Some(&att),
                Some(&stamp),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::PolicyDigestMismatch)
        );
        let mut source_too_large = provenance(&enabled);
        source_too_large.source_bytes = UntrustedLimits::default().max_source_bytes + 1;
        let att_large = SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            &source_too_large,
            observation(),
            1_000,
            5_000,
        )
        .unwrap();
        let stamp_large = approval(&source_too_large);
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &source_too_large,
                Some(&att_large),
                Some(&stamp_large),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::SourceLimitExceeded)
        );
    }

    #[test]
    fn cross_domain_proofs_are_rejected() {
        let enabled = enabled_policy();
        let candidate = provenance(&enabled);
        let att_sandbox = attestation(&enabled, &candidate);
        let stamp_sandbox = approval(&candidate);
        let att_reviewed = SandboxAttestation::seal_unchecked(
            ExecutionDomain::ReviewedLowIntegrity,
            &candidate,
            facts(),
            1_000,
            5_000,
        );
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&att_reviewed),
                Some(&stamp_sandbox),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::AttestationDomainMismatch {
                expected: ExecutionDomain::SandboxedAppContainer,
                actual: ExecutionDomain::ReviewedLowIntegrity
            })
        );
        let operator = OperatorAuthority::operator_for_host("operator-1").unwrap();
        assert_eq!(
            operator
                .issue_approval(
                    &candidate,
                    ExecutionDomain::ReviewedLowIntegrity,
                    1_100,
                    6_000
                )
                .unwrap_err(),
            ApprovalError::InvalidDomain
        );
        let reviewed_stamp = ApprovalStamp {
            stamp_id: 999_999,
            revocation_epoch: AtomicU64::new(0),
            domain: ExecutionDomain::ReviewedLowIntegrity,
            candidate_digest: candidate.digest(),
            candidate_id: candidate.candidate_id.clone(),
            source_sha256: candidate.source_sha256.clone(),
            artifact_sha256: candidate.artifact_sha256.clone(),
            toolchain_digest: candidate.toolchain_digest.clone(),
            policy_digest: candidate.policy_digest.clone(),
            approver: "forged-domain-test".to_owned(),
            issued_us: 1_100,
            expires_us: 6_000,
            revoked: AtomicBool::new(false),
        };
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&att_sandbox),
                Some(&reviewed_stamp),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::ApprovalDomainMismatch {
                expected: ExecutionDomain::SandboxedAppContainer,
                actual: ExecutionDomain::ReviewedLowIntegrity
            })
        );
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::TrustedLowIntegrity,
                &candidate,
                Some(&att_sandbox),
                Some(&stamp_sandbox),
                1_200
            ),
            PolicyDecision::deny(PolicyDenial::SandboxClassUnsupported)
        );
        let reviewed_candidate = CandidateProvenance {
            origin: CandidateOrigin::Operator,
            ..candidate.clone()
        };
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Trusted,
                Runtime::TrustedLowIntegrity,
                &reviewed_candidate,
                None,
                None,
                1_200
            ),
            PolicyDecision::reviewed()
        );
    }

    #[test]
    fn future_decision_recheck_rejects_expiry_policy_binding_changes_and_nonfuture_decisions() {
        let enabled = enabled_policy();
        let candidate = provenance(&enabled);
        let att = attestation(&enabled, &candidate);
        let stamp = approval(&candidate);
        let decision = enabled.evaluate(
            TrustLevel::Untrusted,
            Runtime::AppContainer,
            &candidate,
            Some(&att),
            Some(&stamp),
            1_200,
        );
        assert!(decision.is_future_attested_only());
        assert!(
            !decision.is_allowed(),
            "future decision is not live approval"
        );
        assert!(decision.is_reviewed_live_allow() == false);
        assert_eq!(
            decision.recheck_future_attested(&enabled, &candidate, Some(&att), Some(&stamp), 1_200),
            Ok(())
        );
        assert_eq!(
            decision.recheck_future_attested(&enabled, &candidate, Some(&att), Some(&stamp), 5_000),
            Err(PolicyDenial::AttestationExpired),
            "long-lived cached allow expires at absolute attestation expiry"
        );
        let changed_policy = SandboxPolicy::future_attested_sandbox(
            UntrustedLimits {
                wall_us: 250_001,
                ..UntrustedLimits::default()
            },
            2,
            10_000,
            20_000,
        );
        assert_eq!(
            decision.recheck_future_attested(
                &changed_policy,
                &candidate,
                Some(&att),
                Some(&stamp),
                1_200
            ),
            Err(PolicyDenial::PolicyDigestMismatch)
        );
        let mut changed_artifact = candidate.clone();
        let att_changed = SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            &changed_artifact,
            observation(),
            1_000,
            5_000,
        )
        .unwrap();
        changed_artifact.artifact_sha256 = hash(55);
        assert_eq!(
            decision.recheck_future_attested(
                &enabled,
                &changed_artifact,
                Some(&att_changed),
                Some(&stamp),
                1_200
            ),
            Err(PolicyDenial::AttestationBindingMismatch { field: "candidate" })
        );
        let deny = enabled.evaluate(
            TrustLevel::Untrusted,
            Runtime::AppContainer,
            &candidate,
            None,
            None,
            1_200,
        );
        assert!(deny.is_denied());
        assert!(deny.denial().is_some());
        assert_eq!(
            deny.recheck_future_attested(&enabled, &candidate, Some(&att), Some(&stamp), 1_200),
            Err(PolicyDenial::NotFutureAttestedDecision)
        );
        let reviewed_candidate = CandidateProvenance {
            origin: CandidateOrigin::Operator,
            ..candidate.clone()
        };
        let reviewed = enabled.evaluate(
            TrustLevel::Trusted,
            Runtime::TrustedLowIntegrity,
            &reviewed_candidate,
            None,
            None,
            1_200,
        );
        assert!(reviewed.is_allowed());
        assert!(reviewed.is_reviewed_live_allow());
        assert!(!reviewed.is_future_attested_only());
        assert!(reviewed.future_lease().is_none());
        assert_eq!(
            reviewed.domain(),
            Some(ExecutionDomain::ReviewedLowIntegrity)
        );
        assert_eq!(
            reviewed.recheck_future_attested(&enabled, &candidate, Some(&att), Some(&stamp), 1_200),
            Err(PolicyDenial::NotFutureAttestedDecision)
        );
    }

    #[test]
    fn operator_mint_rejects_invalid_candidates_and_intervals() {
        let operator = OperatorAuthority::operator_for_host("operator-1").unwrap();
        let enabled = enabled_policy();
        let candidate = provenance(&enabled);
        assert_eq!(
            OperatorAuthority::operator_for_host("").unwrap_err(),
            ApprovalError::InvalidOperator
        );
        assert_eq!(
            operator
                .issue_approval(
                    &candidate,
                    ExecutionDomain::SandboxedAppContainer,
                    1_100,
                    1_100
                )
                .unwrap_err(),
            ApprovalError::InvalidInterval
        );
        let mut before_created = candidate.clone();
        before_created.created_us = 2_000;
        assert_eq!(
            operator
                .issue_approval(
                    &before_created,
                    ExecutionDomain::SandboxedAppContainer,
                    1_100,
                    6_000
                )
                .unwrap_err(),
            ApprovalError::InvalidCandidate("created_us")
        );
        let mut bad = candidate;
        bad.source_sha256 = "ABCDEF".to_owned();
        assert_eq!(
            operator
                .issue_approval(&bad, ExecutionDomain::SandboxedAppContainer, 1_100, 6_000)
                .unwrap_err(),
            ApprovalError::InvalidCandidate("source_sha256")
        );
        let candidate = provenance(&enabled);
        let stamp = operator
            .issue_approval(
                &candidate,
                ExecutionDomain::SandboxedAppContainer,
                1_100,
                6_000,
            )
            .unwrap();
        assert_eq!(stamp.candidate_id(), "candidate-7");
        assert_eq!(stamp.approver(), "operator-1");
    }
}
