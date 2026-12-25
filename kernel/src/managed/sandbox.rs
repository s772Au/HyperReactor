//! D6-0A safety-fact and approval skeleton.
//!
//! This module is deliberately NOT wired to Deployer, IsolatedWorker, a model
//! tool, tg, the wire protocol or a worker line protocol. It defines the
//! private proof vocabulary needed before a future, separately reviewed
//! sandboxed execution path may be considered.
//!
//! * SandboxFacts is an immutable snapshot of measured token/mitigation/job
//!   facts. It has private fields and no public constructor.
//! * SandboxAttestation (alias Attestation) is a future artifact-bound,
//!   time-bounded statement over those facts. D6-0A mints none in production.
//! * ApprovalStamp is an operator-only, revocable approval bound to a
//!   candidate, artifact, toolchain, policy and domain. It has private fields,
//!   no public constructor and no serde implementation. OperatorAuthority has
//!   a private seal; its host entry is crate-private and test-only here.
//! * SandboxPolicy::evaluate is a pure decision function. The default policy
//!   rejects every untrusted execution regardless of supplied proofs. An
//!   explicitly future-enabled policy returns AllowFutureAttestedSandbox only
//!   for complete, fresh, unrevoked, exactly bound attestation + approval.
//!
//! Nothing in D6-0A enables execution. Existing Deployer::submit still returns
//! Reject::UntrustedSource unconditionally for TrustLevel::Untrusted and no
//! production caller invokes this policy. Existing reviewed/trusted deployment
//! flows are unchanged. A future integration must implement the real compile
//! cell, AppContainer hardening, operator approval command and independent
//! acceptance gates before consuming AllowFutureAttestedSandbox.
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
use std::sync::atomic::{AtomicBool, Ordering};

/// Mandatory low integrity RID (SECURITY_MANDATORY_LOW_RID).
pub const LOW_INTEGRITY_RID: u32 = 0x1000;
const APP_CONTAINER_SID_PREFIX: &str = "S-1-15-2-";
const CAPABILITY_SID_PREFIX: &str = "S-1-15-3-";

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
        let facts = Self {
            app_container: token.app_container,
            integrity: token.integrity,
            elevated: token.elevated,
            app_container_sid: token.app_container_sid.clone(),
            enabled_groups: token.groups.clone(),
            inactive_groups: token.inactive_groups.clone(),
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
        if !sid.starts_with(APP_CONTAINER_SID_PREFIX) {
            return Err(SandboxFactError::InvalidAppContainerSid(sid.clone()));
        }
        if let Some(group) = self
            .enabled_groups
            .iter()
            .find(|group| group.starts_with(CAPABILITY_SID_PREFIX))
        {
            return Err(SandboxFactError::CapabilityPresent(group.clone()));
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
}

impl SandboxAttestation {
    /// Test-only path modelling a future verified launcher. Production callers
    /// have no constructor in D6-0A.
    #[cfg(test)]
    fn seal_checked(
        domain: ExecutionDomain,
        candidate: &CandidateProvenance,
        facts: SandboxFacts,
        issued_us: u64,
        expires_us: u64,
    ) -> Result<Self, AttestationError> {
        if let Some(field) = invalid_provenance(candidate) {
            return Err(AttestationError::InvalidCandidate(field));
        }
        if domain != ExecutionDomain::SandboxedAppContainer {
            return Err(AttestationError::InvalidDomain);
        }
        facts
            .expect_hardened()
            .map_err(AttestationError::FactsNotExpected)?;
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
        Ok(ApprovalStamp {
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
        Ok(!stamp.revoked.swap(true, Ordering::SeqCst))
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
            return PolicyDecision::Deny(PolicyDenial::InvalidProvenance { field });
        }
        if trust == TrustLevel::Trusted {
            if candidate.origin != CandidateOrigin::Operator {
                return PolicyDecision::Deny(PolicyDenial::TrustedOriginNotReviewed);
            }
            return PolicyDecision::AllowReviewed {
                domain: ExecutionDomain::ReviewedLowIntegrity,
            };
        }
        if !matches!(runtime, Runtime::AppContainer) {
            return PolicyDecision::Deny(PolicyDenial::SandboxClassUnsupported);
        }
        let policy_digest = self.digest();
        if candidate.policy_digest != policy_digest {
            return PolicyDecision::Deny(PolicyDenial::PolicyDigestMismatch);
        }
        let Some(limits) = &self.untrusted else {
            return PolicyDecision::Deny(PolicyDenial::UntrustedDisabled);
        };
        if !limits.valid() || self.max_untrusted_slots == 0 {
            return PolicyDecision::Deny(PolicyDenial::NoUntrustedSlots);
        }
        if self.attestation_max_age_us == 0 || self.approval_max_age_us == 0 {
            return PolicyDecision::Deny(PolicyDenial::InvalidPolicy);
        }
        if candidate.source_bytes > limits.max_source_bytes {
            return PolicyDecision::Deny(PolicyDenial::SourceLimitExceeded);
        }
        let Some(attestation) = attestation else {
            return PolicyDecision::Deny(PolicyDenial::MissingAttestation);
        };
        let Some(approval) = approval else {
            return PolicyDecision::Deny(PolicyDenial::MissingApproval);
        };
        if attestation.domain != ExecutionDomain::SandboxedAppContainer {
            return PolicyDecision::Deny(PolicyDenial::AttestationDomainMismatch {
                expected: ExecutionDomain::SandboxedAppContainer,
                actual: attestation.domain,
            });
        }
        if approval.domain != ExecutionDomain::SandboxedAppContainer {
            return PolicyDecision::Deny(PolicyDenial::ApprovalDomainMismatch {
                expected: ExecutionDomain::SandboxedAppContainer,
                actual: approval.domain,
            });
        }
        if attestation.policy_digest != policy_digest || approval.policy_digest != policy_digest {
            return PolicyDecision::Deny(PolicyDenial::PolicyDigestMismatch);
        }
        let candidate_digest = candidate.digest();
        if attestation.candidate_digest != candidate_digest {
            return PolicyDecision::Deny(PolicyDenial::AttestationBindingMismatch {
                field: "candidate",
            });
        }
        if approval.candidate_digest != candidate_digest {
            return PolicyDecision::Deny(PolicyDenial::ApprovalBindingMismatch {
                field: "candidate",
            });
        }
        if attestation.candidate_id != candidate.candidate_id
            || attestation.source_sha256 != candidate.source_sha256
            || attestation.artifact_sha256 != candidate.artifact_sha256
            || attestation.toolchain_digest != candidate.toolchain_digest
        {
            return PolicyDecision::Deny(PolicyDenial::AttestationBindingMismatch {
                field: "artifact",
            });
        }
        if approval.candidate_id != candidate.candidate_id
            || approval.source_sha256 != candidate.source_sha256
            || approval.artifact_sha256 != candidate.artifact_sha256
            || approval.toolchain_digest != candidate.toolchain_digest
        {
            return PolicyDecision::Deny(PolicyDenial::ApprovalBindingMismatch {
                field: "artifact",
            });
        }
        if let Err(error) = attestation.facts.expect_hardened() {
            return PolicyDecision::Deny(PolicyDenial::AttestationFactsNotExpected(error));
        }
        if let Err(denial) = check_fresh(
            attestation.issued_us,
            attestation.expires_us,
            now_us,
            self.attestation_max_age_us,
            FreshnessKind::Attestation,
        ) {
            return PolicyDecision::Deny(denial);
        }
        if approval.is_revoked() {
            return PolicyDecision::Deny(PolicyDenial::ApprovalRevoked);
        }
        if let Err(denial) = check_fresh(
            approval.issued_us,
            approval.expires_us,
            now_us,
            self.approval_max_age_us,
            FreshnessKind::Approval,
        ) {
            return PolicyDecision::Deny(denial);
        }
        PolicyDecision::AllowFutureAttestedSandbox {
            domain: ExecutionDomain::SandboxedAppContainer,
        }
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

/// Result of the pure D6 policy gate. Only AllowReviewed is reachable from any
/// existing production path. AllowFutureAttestedSandbox is a future-only
/// decision value; D6-0A has no consumer that executes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyDecision {
    AllowReviewed { domain: ExecutionDomain },
    AllowFutureAttestedSandbox { domain: ExecutionDomain },
    Deny(PolicyDenial),
}

impl PolicyDecision {
    /// True for either policy allow variant. This is only a pure decision;
    /// callers must still use is_reviewed_live_allow() to distinguish the only
    /// existing reviewed path from the future-only sandbox variant.
    pub fn is_allowed(&self) -> bool {
        matches!(
            self,
            Self::AllowReviewed { .. } | Self::AllowFutureAttestedSandbox { .. }
        )
    }
    pub fn is_reviewed_live_allow(&self) -> bool {
        matches!(self, Self::AllowReviewed { .. })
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
    AttestationInvalidInterval,
    AttestationNotYetValid,
    AttestationExpired,
    AttestationTooOld,
    ApprovalRevoked,
    ApprovalInvalidInterval,
    ApprovalNotYetValid,
    ApprovalExpired,
    ApprovalTooOld,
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

    fn attestation(_policy: &SandboxPolicy, candidate: &CandidateProvenance) -> SandboxAttestation {
        SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            candidate,
            facts(),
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
            PolicyDecision::Deny(PolicyDenial::UntrustedDisabled)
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
            PolicyDecision::Deny(PolicyDenial::UntrustedDisabled)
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
                PolicyDecision::AllowReviewed {
                    domain: ExecutionDomain::ReviewedLowIntegrity
                },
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
            PolicyDecision::Deny(PolicyDenial::TrustedOriginNotReviewed)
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
            PolicyDecision::Deny(PolicyDenial::TrustedOriginNotReviewed)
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
        assert_eq!(
            decision,
            PolicyDecision::AllowFutureAttestedSandbox {
                domain: ExecutionDomain::SandboxedAppContainer
            }
        );
        assert!(decision.is_allowed());
        assert!(
            !decision.is_reviewed_live_allow(),
            "future allow is not a reviewed live allow"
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
            PolicyDecision::Deny(PolicyDenial::SandboxClassUnsupported)
        );
        assert_eq!(
            decide(Runtime::AppContainer, None, None),
            PolicyDecision::Deny(PolicyDenial::MissingAttestation)
        );
        assert_eq!(
            decide(Runtime::AppContainer, Some(&att), None),
            PolicyDecision::Deny(PolicyDenial::MissingApproval)
        );
        assert_eq!(
            decide(Runtime::AppContainer, None, Some(&stamp)),
            PolicyDecision::Deny(PolicyDenial::MissingAttestation)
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
            PolicyDecision::Deny(PolicyDenial::NoUntrustedSlots)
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
            PolicyDecision::Deny(PolicyDenial::InvalidPolicy)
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
            PolicyDecision::Deny(PolicyDenial::NoUntrustedSlots)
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
    fn attestation_mint_rejects_bad_facts_domain_provenance_interval_and_policy_rechecks_forged_facts()
     {
        let enabled = enabled_policy();
        let candidate = provenance(&enabled);
        assert_eq!(
            SandboxAttestation::seal_checked(
                ExecutionDomain::ReviewedLowIntegrity,
                &candidate,
                facts(),
                1_000,
                5_000
            ),
            Err(AttestationError::InvalidDomain)
        );
        assert_eq!(
            SandboxAttestation::seal_checked(
                ExecutionDomain::SandboxedAppContainer,
                &candidate,
                facts(),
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
                raw_bad.clone(),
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
            PolicyDecision::Deny(PolicyDenial::AttestationFactsNotExpected(
                SandboxFactError::NotAppContainer
            ))
        );
        let mut bad_candidate = candidate.clone();
        bad_candidate.artifact_sha256 = "not-a-hash".to_owned();
        assert_eq!(
            SandboxAttestation::seal_checked(
                ExecutionDomain::SandboxedAppContainer,
                &bad_candidate,
                facts(),
                1_000,
                5_000
            ),
            Err(AttestationError::InvalidCandidate("artifact_sha256"))
        );
        assert_eq!(
            SandboxAttestation::seal_checked(
                ExecutionDomain::SandboxedAppContainer,
                &candidate,
                facts(),
                5_000,
                1_000
            ),
            Err(AttestationError::InvalidInterval)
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
        let allow = PolicyDecision::AllowFutureAttestedSandbox {
            domain: ExecutionDomain::SandboxedAppContainer,
        };
        assert_eq!(
            decide(999),
            PolicyDecision::Deny(PolicyDenial::AttestationNotYetValid)
        );
        assert_eq!(
            decide(1_000),
            PolicyDecision::Deny(PolicyDenial::ApprovalNotYetValid)
        );
        assert_eq!(
            decide(1_099),
            PolicyDecision::Deny(PolicyDenial::ApprovalNotYetValid)
        );
        assert_eq!(decide(1_100), allow);
        assert_eq!(decide(4_999), allow);
        assert_eq!(
            decide(5_000),
            PolicyDecision::Deny(PolicyDenial::AttestationExpired)
        );
        let long_att = SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            &candidate,
            facts(),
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
            PolicyDecision::Deny(PolicyDenial::ApprovalExpired)
        );
        let long_att = SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            &candidate,
            facts(),
            1_000,
            500_000,
        )
        .unwrap();
        let long_stamp = operator_issue_for_test(&candidate, 1_000, 500_000);
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&long_att),
                Some(&long_stamp),
                11_000
            ),
            allow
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
            PolicyDecision::Deny(PolicyDenial::AttestationTooOld)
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
            PolicyDecision::Deny(PolicyDenial::AttestationTooOld)
        );
        let mut aged = candidate.clone();
        aged.created_us = 0;
        let fresh_att = SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            &aged,
            facts(),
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
            PolicyDecision::Deny(PolicyDenial::ApprovalTooOld)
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
        let allow = PolicyDecision::AllowFutureAttestedSandbox {
            domain: ExecutionDomain::SandboxedAppContainer,
        };
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&att),
                Some(&stamp),
                1_200
            ),
            allow
        );
        assert_eq!(operator.revoke(&stamp), Ok(true));
        assert!(stamp.is_revoked());
        assert_eq!(operator.revoke(&stamp), Ok(false));
        assert_eq!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&att),
                Some(&stamp),
                1_200
            ),
            PolicyDecision::Deny(PolicyDenial::ApprovalRevoked)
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
        assert!(matches!(
            enabled.evaluate(
                TrustLevel::Untrusted,
                Runtime::AppContainer,
                &candidate,
                Some(&att),
                Some(&stamp),
                1_200
            ),
            PolicyDecision::AllowFutureAttestedSandbox { .. }
        ));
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
                PolicyDecision::Deny(PolicyDenial::AttestationBindingMismatch {
                    field: "candidate"
                }),
                "changed provenance field {field} must invalidate both old proofs"
            );
            let att_changed = SandboxAttestation::seal_checked(
                ExecutionDomain::SandboxedAppContainer,
                &changed,
                facts(),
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
                PolicyDecision::Deny(PolicyDenial::ApprovalBindingMismatch { field: "candidate" }),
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
            PolicyDecision::Deny(PolicyDenial::PolicyDigestMismatch)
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
            PolicyDecision::Deny(PolicyDenial::PolicyDigestMismatch)
        );
        let mut source_too_large = provenance(&enabled);
        source_too_large.source_bytes = UntrustedLimits::default().max_source_bytes + 1;
        let att_large = SandboxAttestation::seal_checked(
            ExecutionDomain::SandboxedAppContainer,
            &source_too_large,
            facts(),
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
            PolicyDecision::Deny(PolicyDenial::SourceLimitExceeded)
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
            PolicyDecision::Deny(PolicyDenial::AttestationDomainMismatch {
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
            PolicyDecision::Deny(PolicyDenial::ApprovalDomainMismatch {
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
            PolicyDecision::Deny(PolicyDenial::SandboxClassUnsupported)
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
            PolicyDecision::AllowReviewed {
                domain: ExecutionDomain::ReviewedLowIntegrity
            }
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
