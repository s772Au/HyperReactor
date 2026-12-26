//! Pure final-fact verification for a suspended worker launch.
//!
//! The operating-system facts are observed from the real suspended process and
//! from the job that owns it by `observe_launch_facts` in the parent module.
//! This module only compares those observations with the requested launch
//! options. The synthetic unit tests below construct facts directly; they
//! prove the predicate, not that Windows returns those facts.
use std::{fmt, time::Duration};

use windows_sys::Win32::System::JobObjects::{
    JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_JOB_MEMORY,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_TIME,
};

use super::{LaunchOptions, MitigationFacts, Mitigations, Profile, TokenFacts};

/// `SECURITY_MANDATORY_LOW_RID`. Only this exact RID is accepted; a lower or
/// higher mandatory label is a mismatch, not a synonym.
pub const LOW_INTEGRITY_RID: u32 = 0x1000;

/// Well-known SID of BUILTIN\Administrators. An AppContainer worker launched
/// from an elevated administrator token carries this group enabled (measured
/// alongside `TokenElevation=1`, `TokenElevationType=Full`); the launch
/// predicate rejects that in addition to the elevation flag.
const ADMINISTRATORS_SID: &str = "S-1-5-32-544";

/// Known high-privilege BUILTIN groups (RID under S-1-5-32). Together with
/// the domain groups below this is a targeted denylist of well-known
/// administrative/operator groups, not a complete group whitelist.
const PRIVILEGED_BUILTIN_GROUP_RIDS: &[u32] = &[
    544, // Administrators
    548, // Account Operators
    549, // Server Operators
    550, // Print Operators
    551, // Backup Operators
    552, // Replicator
];

/// Known high-privilege domain groups (RID after the three domain
/// subauthorities of S-1-5-21-...). Applies to any domain, not one hard-coded
/// domain SID; ordinary Domain Users (513) is deliberately absent.
const PRIVILEGED_DOMAIN_GROUP_RIDS: &[u32] = &[
    498, // Enterprise Read-only Domain Controllers
    512, // Domain Admins
    516, // Domain Controllers
    518, // Schema Admins
    519, // Enterprise Admins
    520, // Group Policy Creator Owners
    521, // Read-only Domain Controllers
    522, // Cloneable Domain Controllers
    526, // Key Admins
    527, // Enterprise Key Admins
];

/// Privileges an empty-capability AppContainer token is allowed to carry, and
/// whether each one must be enabled. This is the measured baseline documented
/// by `isolation_untrusted::app_container_denies_every_escape` (Windows 11
/// build 26300, ARM64): SeChangeNotifyPrivilege enabled and
/// SeIncreaseWorkingSetPrivilege disabled. Any other privilege, or a changed
/// enabled state for these two, is rejected.
pub const CONTAINER_ALLOWED_PRIVILEGES: &'static [(&'static str, bool)] = &[
    ("SeChangeNotifyPrivilege", true),
    ("SeIncreaseWorkingSetPrivilege", false),
];

/// One privilege of the worker's primary token, resolved to a readable name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivilegeFact {
    /// Name returned by `LookupPrivilegeNameW`, for example
    /// `SeChangeNotifyPrivilege`.
    pub name: String,
    /// Whether `SE_PRIVILEGE_ENABLED` was set in the token's privilege entry.
    pub enabled: bool,
}

/// Job facts read back from the kernel before the worker is resumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobFacts {
    /// `IsProcessInJob` reports that the worker is a member of this job.
    pub member: bool,
    /// `LimitFlags` from `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
    pub limit_flags: u32,
    /// `ActiveProcessLimit` from `JOBOBJECT_BASIC_LIMIT_INFORMATION`.
    pub active_process_limit: u32,
    /// `JobMemoryLimit` from `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
    pub job_memory_limit: usize,
    /// `PerProcessUserTimeLimit`, in 100 ns units.
    pub per_process_user_time_limit: i64,
    /// `ActiveProcesses` from `JOBOBJECT_BASIC_ACCOUNTING_INFORMATION`.
    pub active_processes: u32,
}

/// Everything measured for the suspended worker immediately before resume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchFacts {
    pub token: TokenFacts,
    pub mitigations: MitigationFacts,
    pub job: JobFacts,
}

/// The first fact that did not match the requested launch.
///
/// The variants are ordered by the order in which the verifier checks them;
/// for one mismatching field the first applicable variant is returned. This is
/// a policy/observation mismatch, not a Win32 failure: `step()` maps it to the
/// `LaunchError.step` name and the launcher terminates the suspended process
/// before returning that error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchFactMismatch {
    /// The AppContainer profile was requested but the token is not one.
    NotAppContainer,
    /// A trusted low integrity launch unexpectedly received an AppContainer
    /// token. That is not the requested profile.
    UnexpectedAppContainerToken,
    /// The token's mandatory integrity RID is not exactly 4096.
    IntegrityNotLow { expected: u32, actual: u32 },
    /// The caller did not provide the container SID that was requested at
    /// process creation, so the observed SID cannot be compared.
    MissingExpectedContainerSid,
    /// The token has no AppContainer SID (or it could not be formatted).
    MissingAppContainerSid,
    /// The token's AppContainer SID is not exactly the SID of the container
    /// that was requested in `SECURITY_CAPABILITIES`.
    WrongAppContainerSid { expected: String, actual: String },
    /// `TokenElevation` reports an elevated token.
    Elevated,
    /// The enabled groups contain BUILTIN\Administrators. This is separate
    /// from `TokenElevation` so an unelevated flag cannot hide an enabled
    /// administrator group.
    AdministratorsGroupEnabled,
    /// An enabled group is one of the other known high-privilege builtin or
    /// domain groups. This is a targeted denylist, not a complete whitelist.
    PrivilegedGroupEnabled { sid: String },
    /// A capability SID is present. For `TokenCapabilities` any entry is
    /// rejected; for `TokenGroups` an enabled capability group is rejected.
    CapabilityPresent { source: &'static str, sid: String },
    /// The reported privilege count and the number of resolved privileges
    /// disagree, so the whitelist check would be incomplete.
    PrivilegeCountMismatch { reported: u32, resolved: usize },
    /// A privilege outside the measured capability-less baseline is present.
    PrivilegeNotAllowed { name: String, enabled: bool },
    /// A baseline privilege has the wrong enabled state.
    PrivilegeStateMismatch {
        name: String,
        expected_enabled: bool,
        actual_enabled: bool,
    },
    /// The kernel-reported mitigation flags are not exactly the flags expected
    /// for the requested policy.
    MitigationMismatch {
        field: &'static str,
        expected: u32,
        actual: u32,
    },
    /// The worker is not a member of the job that was created for it.
    WorkerNotInJob,
    /// The job's limit flags are not exactly the requested flags (kill on
    /// close, single active process, and an optional memory / CPU limit).
    JobLimitFlagsMismatch { expected: u32, actual: u32 },
    /// `ActiveProcessLimit` is not exactly one.
    JobActiveProcessLimit { actual: u32 },
    /// The requested committed-memory limit is not the job memory limit.
    JobMemoryLimit { expected: usize, actual: usize },
    /// The requested per-process CPU limit is not the job CPU limit.
    JobCpuLimit { expected: i64, actual: i64 },
    /// The job currently accounts for something other than the one suspended
    /// worker.
    JobActiveProcesses { actual: u32 },
}

impl LaunchFactMismatch {
    /// `LaunchError.step` value for this mismatch.
    pub fn step(&self) -> &'static str {
        match self {
            Self::NotAppContainer => "verify-app-container-token",
            Self::UnexpectedAppContainerToken => "verify-low-integrity-token",
            Self::IntegrityNotLow { .. } => "verify-integrity-level",
            Self::MissingExpectedContainerSid
            | Self::MissingAppContainerSid
            | Self::WrongAppContainerSid { .. } => "verify-app-container-sid",
            Self::Elevated => "verify-elevation",
            Self::AdministratorsGroupEnabled | Self::PrivilegedGroupEnabled { .. } => {
                "verify-admin-group"
            }
            Self::CapabilityPresent { .. } => "verify-capabilities",
            Self::PrivilegeCountMismatch { .. }
            | Self::PrivilegeNotAllowed { .. }
            | Self::PrivilegeStateMismatch { .. } => "verify-privileges",
            Self::MitigationMismatch { .. } => "verify-mitigations",
            Self::WorkerNotInJob
            | Self::JobLimitFlagsMismatch { .. }
            | Self::JobActiveProcessLimit { .. }
            | Self::JobMemoryLimit { .. }
            | Self::JobCpuLimit { .. }
            | Self::JobActiveProcesses { .. } => "verify-job",
        }
    }
}

impl fmt::Display for LaunchFactMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAppContainer => write!(f, "the worker token is not an AppContainer token"),
            Self::UnexpectedAppContainerToken => {
                write!(
                    f,
                    "the low integrity worker token is unexpectedly an AppContainer token"
                )
            }
            Self::IntegrityNotLow { expected, actual } => {
                write!(
                    f,
                    "the worker token integrity is {actual}, expected exactly {expected}"
                )
            }
            Self::MissingExpectedContainerSid => {
                write!(
                    f,
                    "the expected AppContainer SID was not supplied for verification"
                )
            }
            Self::MissingAppContainerSid => write!(f, "the worker token has no AppContainer SID"),
            Self::WrongAppContainerSid { expected, actual } => write!(
                f,
                "the worker token AppContainer SID is {actual}, expected {expected}"
            ),
            Self::Elevated => write!(f, "the worker token reports that it is elevated"),
            Self::AdministratorsGroupEnabled => {
                write!(f, "the worker token has the Administrators group enabled")
            }
            Self::PrivilegedGroupEnabled { sid } => {
                write!(f, "the worker token has the privileged group {sid} enabled")
            }
            Self::CapabilityPresent { source, sid } => {
                write!(f, "the worker token has a capability SID {sid} in {source}")
            }
            Self::PrivilegeCountMismatch { reported, resolved } => write!(
                f,
                "the worker token reports {reported} privileges but only {resolved} were resolved"
            ),
            Self::PrivilegeNotAllowed { name, enabled } => write!(
                f,
                "the worker token has privilege {name} (enabled={enabled}) outside the measured AppContainer baseline"
            ),
            Self::PrivilegeStateMismatch {
                name,
                expected_enabled,
                actual_enabled,
            } => write!(
                f,
                "the worker token privilege {name} is enabled={actual_enabled}, expected enabled={expected_enabled}"
            ),
            Self::MitigationMismatch {
                field,
                expected,
                actual,
            } => write!(
                f,
                "the worker mitigation {field} is {actual:#x}, expected exactly {expected:#x}"
            ),
            Self::WorkerNotInJob => {
                write!(f, "the worker is not a member of its dedicated job")
            }
            Self::JobLimitFlagsMismatch { expected, actual } => write!(
                f,
                "the worker job limit flags are {actual:#x}, expected exactly {expected:#x}"
            ),
            Self::JobActiveProcessLimit { actual } => write!(
                f,
                "the worker job ActiveProcessLimit is {actual}, expected exactly 1"
            ),
            Self::JobMemoryLimit { expected, actual } => write!(
                f,
                "the worker job memory limit is {actual} bytes, expected exactly {expected} bytes"
            ),
            Self::JobCpuLimit { expected, actual } => write!(
                f,
                "the worker job per-process CPU limit is {actual}, expected exactly {expected} (100 ns units)"
            ),
            Self::JobActiveProcesses { actual } => write!(
                f,
                "the worker job accounts for {actual} active processes, expected exactly 1"
            ),
        }
    }
}

impl std::error::Error for LaunchFactMismatch {}

/// Per-process user-mode CPU limit in the 100 ns units used by the job object.
pub(super) fn cpu_limit_ticks(cpu: Duration) -> i64 {
    i64::try_from(cpu.as_nanos() / 100).unwrap_or(i64::MAX)
}

/// Parse the numeric fields of a canonical SID string. `None` means the
/// string is not `S-<revision>-<authority>-<subauthority>...` with numeric
/// revision 1 and at least one subauthority; OS facts use the canonical form
/// produced by `ConvertSidToStringSidW`.
fn sid_numeric_parts(sid: &str) -> Option<(u64, Vec<u32>)> {
    let mut parts = sid.split('-');
    if parts.next()? != "S" {
        return None;
    }
    if parts.next()?.parse::<u32>().ok()? != 1 {
        return None;
    }
    let authority = parts.next()?.parse::<u64>().ok()?;
    let subs = parts
        .map(|part| part.parse::<u32>().ok())
        .collect::<Option<Vec<_>>>()?;
    if subs.is_empty() {
        return None;
    }
    Some((authority, subs))
}

/// A SID is a capability SID when it is `S-1-15-3-...`. Numeric parsing, not
/// a textual prefix, decides.
fn sid_is_capability(sid: &str) -> bool {
    match sid_numeric_parts(sid) {
        Some((15, subs)) => subs.first() == Some(&3),
        _ => false,
    }
}

/// Whether `sid` is one of the known high-privilege builtin groups or a
/// well-known high-privilege domain group (RID last after the domain SID).
fn sid_is_privileged_group(sid: &str) -> bool {
    let Some((authority, subs)) = sid_numeric_parts(sid) else {
        return false;
    };
    if authority != 5 {
        return false;
    }
    if subs.len() == 2 && subs[0] == 32 {
        return PRIVILEGED_BUILTIN_GROUP_RIDS.contains(&subs[1]);
    }
    if subs.len() >= 5 && subs[0] == 21 {
        return PRIVILEGED_DOMAIN_GROUP_RIDS.contains(subs.last().unwrap());
    }
    false
}

fn verify_container_privileges(token: &TokenFacts) -> Result<(), LaunchFactMismatch> {
    if token.privileges as usize != token.privilege_details.len() {
        return Err(LaunchFactMismatch::PrivilegeCountMismatch {
            reported: token.privileges,
            resolved: token.privilege_details.len(),
        });
    }
    for privilege in &token.privilege_details {
        let allowed = CONTAINER_ALLOWED_PRIVILEGES
            .iter()
            .find(|(name, _)| *name == privilege.name.as_str());
        let Some(&(_, expected_enabled)) = allowed else {
            return Err(LaunchFactMismatch::PrivilegeNotAllowed {
                name: privilege.name.clone(),
                enabled: privilege.enabled,
            });
        };
        if privilege.enabled != expected_enabled {
            return Err(LaunchFactMismatch::PrivilegeStateMismatch {
                name: privilege.name.clone(),
                expected_enabled,
                actual_enabled: privilege.enabled,
            });
        }
    }
    Ok(())
}

fn verify_mitigations(
    profile: Profile,
    requested: Mitigations,
    actual: &MitigationFacts,
) -> Result<(), LaunchFactMismatch> {
    // Verify that every requested hardening is really active. Extra hardening
    // is never a downgrade and is accepted: real measurements on this host
    // show strict_handle=3 (raise + permanently enabled) even for
    // Mitigations::NONE, and dep=3 (DEP + ATL thunk emulation disabled) even
    // though only the low bits were requested. Exact word equality would
    // reject working hardened tokens. For dynamic code, bits 0x2
    // (AllowThreadOptOut) and 0x4 (AllowRemoteDowngrade) *relax* the ban, so
    // when ProhibitDynamicCode is requested the whole 0x7 mask must be 0x1.
    let require_hardening = |field: &'static str,
                             requested: bool,
                             flags: u32,
                             relevant_mask: u32,
                             required_bits: u32| {
        if requested && flags & relevant_mask != required_bits {
            Err(LaunchFactMismatch::MitigationMismatch {
                field,
                expected: required_bits,
                actual: flags,
            })
        } else {
            Ok(())
        }
    };
    require_hardening(
        "image_load",
        requested.no_remote_images,
        actual.image_load,
        0x1,
        0x1,
    )?;
    require_hardening(
        "strict_handle",
        requested.strict_handle_checks,
        actual.strict_handle,
        0x1,
        0x1,
    )?;
    require_hardening(
        "extension_point",
        requested.no_extension_points,
        actual.extension_point,
        0x1,
        0x1,
    )?;
    require_hardening("font", requested.no_non_system_fonts, actual.font, 0x1, 0x1)?;
    require_hardening(
        "dynamic_code",
        requested.no_dynamic_code,
        actual.dynamic_code,
        0x7,
        0x1,
    )?;
    if profile == Profile::AppContainer {
        // Hardened AppContainer launches also require DEP and must not have
        // picked up the two policies that were deliberately left unrequested
        // (they make a statically linked worker fail during DLL initialisation).
        for (field, value) in [
            ("system_call_disable", actual.system_call_disable),
            ("child_process", actual.child_process),
        ] {
            if value != 0 {
                return Err(LaunchFactMismatch::MitigationMismatch {
                    field,
                    expected: 0,
                    actual: value,
                });
            }
        }
        // PROCESS_DEP_ENABLE is bit 0; bit 1 (ATL thunk emulation disabled) is
        // reported on the real working token and is not a weakening.
        if actual.dep & 0x1 != 0x1 {
            return Err(LaunchFactMismatch::MitigationMismatch {
                field: "dep",
                expected: 1,
                actual: actual.dep,
            });
        }
    }
    Ok(())
}

fn verify_job(options: &LaunchOptions, job: &JobFacts) -> Result<(), LaunchFactMismatch> {
    if !job.member {
        return Err(LaunchFactMismatch::WorkerNotInJob);
    }
    let mut expected_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    if options.memory.is_some() {
        expected_flags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
    }
    if options.cpu_time.is_some() {
        expected_flags |= JOB_OBJECT_LIMIT_PROCESS_TIME;
    }
    if job.limit_flags != expected_flags {
        return Err(LaunchFactMismatch::JobLimitFlagsMismatch {
            expected: expected_flags,
            actual: job.limit_flags,
        });
    }
    if job.active_process_limit != 1 {
        return Err(LaunchFactMismatch::JobActiveProcessLimit {
            actual: job.active_process_limit,
        });
    }
    if let Some(memory) = options.memory
        && job.job_memory_limit != memory
    {
        return Err(LaunchFactMismatch::JobMemoryLimit {
            expected: memory,
            actual: job.job_memory_limit,
        });
    }
    if let Some(cpu) = options.cpu_time {
        let expected = cpu_limit_ticks(cpu);
        if job.per_process_user_time_limit != expected {
            return Err(LaunchFactMismatch::JobCpuLimit {
                expected,
                actual: job.per_process_user_time_limit,
            });
        }
    }
    if job.active_processes != 1 {
        return Err(LaunchFactMismatch::JobActiveProcesses {
            actual: job.active_processes,
        });
    }
    Ok(())
}

/// Compare measured launch facts with the requested profile and options.
///
/// This is the single policy predicate used after the worker has been created
/// suspended and assigned to its job, and before `ResumeThread`. An error is
/// never treated as a warning and never falls back to another profile: the
/// caller terminates the suspended process and returns a `LaunchError` whose
/// `step` comes from [`LaunchFactMismatch::step`].
///
/// `expected_container_sid` is the SID this launch requested in
/// `SECURITY_CAPABILITIES` and is required for `Profile::AppContainer`.
pub fn verify_launch_facts(
    options: &LaunchOptions,
    expected_container_sid: Option<&str>,
    facts: &LaunchFacts,
) -> Result<(), LaunchFactMismatch> {
    let token = &facts.token;
    match options.profile {
        Profile::AppContainer => {
            if !token.app_container {
                return Err(LaunchFactMismatch::NotAppContainer);
            }
        }
        Profile::TrustedLowIntegrity => {
            if token.app_container {
                return Err(LaunchFactMismatch::UnexpectedAppContainerToken);
            }
        }
    }
    if token.integrity != LOW_INTEGRITY_RID {
        return Err(LaunchFactMismatch::IntegrityNotLow {
            expected: LOW_INTEGRITY_RID,
            actual: token.integrity,
        });
    }
    if options.profile == Profile::AppContainer {
        let expected = expected_container_sid
            .filter(|sid| !sid.is_empty())
            .ok_or(LaunchFactMismatch::MissingExpectedContainerSid)?;
        match &token.app_container_sid {
            None => return Err(LaunchFactMismatch::MissingAppContainerSid),
            Some(actual) if actual.as_str() != expected => {
                return Err(LaunchFactMismatch::WrongAppContainerSid {
                    expected: expected.to_owned(),
                    actual: actual.clone(),
                });
            }
            Some(_) => {}
        }
        if token.elevated {
            return Err(LaunchFactMismatch::Elevated);
        }
        if token.groups.iter().any(|sid| sid == ADMINISTRATORS_SID) {
            return Err(LaunchFactMismatch::AdministratorsGroupEnabled);
        }
        if let Some(sid) = token.groups.iter().find(|sid| sid_is_privileged_group(sid)) {
            return Err(LaunchFactMismatch::PrivilegedGroupEnabled { sid: sid.clone() });
        }
        if let Some(sid) = token.capabilities.first() {
            return Err(LaunchFactMismatch::CapabilityPresent {
                source: "TokenCapabilities",
                sid: sid.clone(),
            });
        }
        if let Some(sid) = token.groups.iter().find(|sid| sid_is_capability(sid)) {
            return Err(LaunchFactMismatch::CapabilityPresent {
                source: "TokenGroups",
                sid: sid.clone(),
            });
        }
        verify_container_privileges(token)?;
    }
    verify_mitigations(options.profile, options.mitigations, &facts.mitigations)?;
    verify_job(options, &facts.job)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_BREAKAWAY_OK;

    const CONTAINER_SID: &str = "S-1-15-2-1-1234567890-1234567890-1234567890-1234-5678-9012";
    const CAPABILITY_SID: &str = "S-1-15-3-1024-1234567890-1234567890-1234567890-1234567890";

    fn privilege(name: &str, enabled: bool) -> PrivilegeFact {
        PrivilegeFact {
            name: name.to_owned(),
            enabled,
        }
    }

    fn app_container_token() -> TokenFacts {
        TokenFacts {
            integrity: LOW_INTEGRITY_RID,
            app_container: true,
            app_container_sid: Some(CONTAINER_SID.to_owned()),
            elevated: false,
            groups: vec![
                "S-1-1-0".to_owned(),
                "S-1-15-2-1".to_owned(),
                CONTAINER_SID.to_owned(),
            ],
            inactive_groups: vec!["S-1-5-32-544".to_owned()],
            privileges: 2,
            privilege_details: vec![
                privilege("SeChangeNotifyPrivilege", true),
                privilege("SeIncreaseWorkingSetPrivilege", false),
            ],
            capabilities: Vec::new(),
        }
    }

    fn low_integrity_token() -> TokenFacts {
        TokenFacts {
            integrity: LOW_INTEGRITY_RID,
            app_container: false,
            app_container_sid: None,
            elevated: false,
            groups: vec!["S-1-5-32-545".to_owned()],
            inactive_groups: Vec::new(),
            privileges: 1,
            privilege_details: vec![privilege("SeChangeNotifyPrivilege", true)],
            capabilities: Vec::new(),
        }
    }

    fn mitigations_for(options: &LaunchOptions) -> MitigationFacts {
        MitigationFacts {
            image_load: options.mitigations.no_remote_images as u32,
            strict_handle: options.mitigations.strict_handle_checks as u32,
            extension_point: options.mitigations.no_extension_points as u32,
            font: options.mitigations.no_non_system_fonts as u32,
            dynamic_code: options.mitigations.no_dynamic_code as u32,
            system_call_disable: 0,
            child_process: 0,
            dep: 1,
        }
    }

    fn job_for(options: &LaunchOptions) -> JobFacts {
        let mut limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        if options.memory.is_some() {
            limit_flags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
        }
        if options.cpu_time.is_some() {
            limit_flags |= JOB_OBJECT_LIMIT_PROCESS_TIME;
        }
        JobFacts {
            member: true,
            limit_flags,
            active_process_limit: 1,
            job_memory_limit: options.memory.unwrap_or(0),
            per_process_user_time_limit: options.cpu_time.map(cpu_limit_ticks).unwrap_or(0),
            active_processes: 1,
        }
    }

    fn app_facts(options: &LaunchOptions) -> LaunchFacts {
        LaunchFacts {
            token: app_container_token(),
            mitigations: mitigations_for(options),
            job: job_for(options),
        }
    }

    fn verify(options: &LaunchOptions, facts: &LaunchFacts) -> Result<(), LaunchFactMismatch> {
        verify_launch_facts(options, Some(CONTAINER_SID), facts)
    }

    #[test]
    fn matching_app_container_facts_pass() {
        let options = LaunchOptions::app_container();
        let facts = app_facts(&options);
        assert_eq!(verify(&options, &facts), Ok(()));
    }

    #[test]
    fn matching_app_container_facts_with_memory_and_cpu_pass() {
        let options = LaunchOptions::app_container()
            .with_memory(64 << 20)
            .with_cpu_time(Duration::from_secs(2));
        let facts = app_facts(&options);
        assert_eq!(verify(&options, &facts), Ok(()));
    }

    #[test]
    fn matching_app_container_facts_with_no_requested_mitigations_pass() {
        let options = LaunchOptions {
            mitigations: Mitigations::NONE,
            ..LaunchOptions::app_container()
        };
        let mut facts = app_facts(&options);
        // Real Mitigations::NONE worker on this host still reports
        // strict_handle=3 as a default hardening; it must not fail the check.
        facts.mitigations.strict_handle = 3;
        assert_eq!(verify(&options, &facts), Ok(()));
    }

    #[test]
    fn matching_trusted_low_integrity_facts_pass() {
        let options = LaunchOptions::trusted_low_integrity().with_memory(32 << 20);
        let facts = LaunchFacts {
            token: low_integrity_token(),
            mitigations: mitigations_for(&options),
            job: job_for(&options),
        };
        assert_eq!(verify_launch_facts(&options, None, &facts), Ok(()));
    }

    #[test]
    fn non_app_container_token_is_rejected() {
        let options = LaunchOptions::app_container();
        let mut facts = app_facts(&options);
        facts.token = low_integrity_token();
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::NotAppContainer)
        );
        assert_eq!(
            LaunchFactMismatch::NotAppContainer.step(),
            "verify-app-container-token"
        );
    }

    #[test]
    fn app_container_token_in_low_integrity_launch_is_rejected() {
        let options = LaunchOptions::trusted_low_integrity();
        let facts = LaunchFacts {
            token: app_container_token(),
            mitigations: mitigations_for(&options),
            job: job_for(&options),
        };
        assert_eq!(
            verify_launch_facts(&options, None, &facts),
            Err(LaunchFactMismatch::UnexpectedAppContainerToken)
        );
    }

    #[test]
    fn elevated_app_container_token_is_rejected() {
        let options = LaunchOptions::app_container();
        let mut facts = app_facts(&options);
        facts.token.elevated = true;
        assert_eq!(verify(&options, &facts), Err(LaunchFactMismatch::Elevated));
        assert_eq!(LaunchFactMismatch::Elevated.step(), "verify-elevation");
    }

    #[test]
    fn enabled_administrators_group_is_rejected_even_without_elevation_flag() {
        let options = LaunchOptions::app_container();
        let mut facts = app_facts(&options);
        facts.token.groups.push(ADMINISTRATORS_SID.to_owned());
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::AdministratorsGroupEnabled)
        );
        assert_eq!(
            LaunchFactMismatch::AdministratorsGroupEnabled.step(),
            "verify-admin-group"
        );
    }

    #[test]
    fn other_enabled_high_privilege_groups_are_rejected() {
        let options = LaunchOptions::app_container();
        let high_privilege_sids = [
            "S-1-5-32-551",       // Backup Operators (reviewer probe)
            "S-1-5-32-549",       // Server Operators (reviewer probe)
            "S-1-5-32-548",       // Account Operators (reviewer probe)
            "S-1-5-32-550",       // Print Operators (reviewer probe)
            "S-1-5-21-1-2-3-512", // Domain Admins (reviewer probe)
            "S-1-5-32-552",       // Replicator
            "S-1-5-21-1-2-3-518", // Schema Admins
            "S-1-5-21-1-2-3-519", // Enterprise Admins
            "S-1-5-21-1-2-3-520", // Group Policy Creator Owners
            "S-1-5-21-1-2-3-521", // Read-only Domain Controllers
            "S-1-5-21-1-2-3-522", // Cloneable Domain Controllers
            "S-1-5-21-1-2-3-526", // Key Admins
            "S-1-5-21-1-2-3-527", // Enterprise Key Admins
            "S-1-5-21-1-2-3-498", // Enterprise Read-only Domain Controllers
            "S-1-5-21-1-2-3-516", // Domain Controllers
            "S-1-5-21-9-9-9-512", // Domain Admins in another domain
        ];
        for sid in high_privilege_sids {
            let mut facts = app_facts(&options);
            facts.token.groups.push(sid.to_owned());
            assert_eq!(
                verify(&options, &facts),
                Err(LaunchFactMismatch::PrivilegedGroupEnabled {
                    sid: sid.to_owned(),
                }),
                "{sid}"
            );
        }
    }

    #[test]
    fn ordinary_enabled_groups_are_not_rejected() {
        let options = LaunchOptions::app_container();
        for sid in [
            "S-1-1-0",            // Everyone
            "S-1-5-32-545",       // BUILTIN\Users
            "S-1-5-32-555",       // Remote Desktop Users
            "S-1-5-21-1-2-3-513", // Domain Users
        ] {
            let mut facts = app_facts(&options);
            facts.token.groups.push(sid.to_owned());
            assert_eq!(verify(&options, &facts), Ok(()), "{sid}");
        }
    }

    #[test]
    fn non_low_integrity_is_rejected_for_every_other_rid() {
        let options = LaunchOptions::app_container();
        for integrity in [
            0u32, 1, 0x2000, // Medium
            0x3000, // High
            0x4000, // System
        ] {
            let mut facts = app_facts(&options);
            facts.token.integrity = integrity;
            assert_eq!(
                verify(&options, &facts),
                Err(LaunchFactMismatch::IntegrityNotLow {
                    expected: LOW_INTEGRITY_RID,
                    actual: integrity,
                }),
                "RID {integrity:#x}"
            );
        }
    }

    #[test]
    fn wrong_or_missing_app_container_sid_is_rejected() {
        let options = LaunchOptions::app_container();

        let mut facts = app_facts(&options);
        facts.token.app_container_sid =
            Some("S-1-15-2-1-0000000000-0000000000-0000000000-9999-9999-9999".to_owned());
        assert!(matches!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::WrongAppContainerSid { .. })
        ));

        let mut facts = app_facts(&options);
        facts.token.app_container_sid = None;
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::MissingAppContainerSid)
        );

        let facts = app_facts(&options);
        assert_eq!(
            verify_launch_facts(&options, None, &facts),
            Err(LaunchFactMismatch::MissingExpectedContainerSid)
        );
        assert_eq!(
            verify_launch_facts(&options, Some(""), &facts),
            Err(LaunchFactMismatch::MissingExpectedContainerSid)
        );
    }

    #[test]
    fn capability_sids_are_rejected() {
        let options = LaunchOptions::app_container();

        let mut facts = app_facts(&options);
        facts.token.capabilities = vec![CAPABILITY_SID.to_owned()];
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::CapabilityPresent {
                source: "TokenCapabilities",
                sid: CAPABILITY_SID.to_owned(),
            })
        );

        let mut facts = app_facts(&options);
        facts.token.groups.push(CAPABILITY_SID.to_owned());
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::CapabilityPresent {
                source: "TokenGroups",
                sid: CAPABILITY_SID.to_owned(),
            })
        );
    }

    #[test]
    fn inactive_capability_group_does_not_grant_access() {
        let options = LaunchOptions::app_container();
        let mut facts = app_facts(&options);
        facts.token.inactive_groups.push(CAPABILITY_SID.to_owned());
        assert_eq!(verify(&options, &facts), Ok(()));
    }

    #[test]
    fn unexpected_privileges_are_rejected_in_either_state() {
        let options = LaunchOptions::app_container();
        for enabled in [true, false] {
            let mut facts = app_facts(&options);
            facts
                .token
                .privilege_details
                .push(privilege("SeDebugPrivilege", enabled));
            facts.token.privileges = 3;
            assert_eq!(
                verify(&options, &facts),
                Err(LaunchFactMismatch::PrivilegeNotAllowed {
                    name: "SeDebugPrivilege".to_owned(),
                    enabled,
                })
            );
        }
    }

    #[test]
    fn changed_baseline_privilege_state_is_rejected() {
        let options = LaunchOptions::app_container();

        let mut facts = app_facts(&options);
        facts.token.privilege_details[0].enabled = false;
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::PrivilegeStateMismatch {
                name: "SeChangeNotifyPrivilege".to_owned(),
                expected_enabled: true,
                actual_enabled: false,
            })
        );

        let mut facts = app_facts(&options);
        facts.token.privilege_details[1].enabled = true;
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::PrivilegeStateMismatch {
                name: "SeIncreaseWorkingSetPrivilege".to_owned(),
                expected_enabled: false,
                actual_enabled: true,
            })
        );
    }

    #[test]
    fn inconsistent_privilege_count_is_rejected() {
        let options = LaunchOptions::app_container();
        let mut facts = app_facts(&options);
        facts.token.privileges = 0;
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::PrivilegeCountMismatch {
                reported: 0,
                resolved: 2,
            })
        );
    }

    #[test]
    fn missing_each_hardened_mitigation_is_rejected() {
        let options = LaunchOptions::app_container();
        let cases: [(&'static str, fn(&mut MitigationFacts)); 8] = [
            ("image_load", |m| m.image_load = 0),
            ("strict_handle", |m| m.strict_handle = 0),
            ("extension_point", |m| m.extension_point = 0),
            ("font", |m| m.font = 0),
            ("dynamic_code", |m| m.dynamic_code = 0),
            ("system_call_disable", |m| m.system_call_disable = 1),
            ("child_process", |m| m.child_process = 1),
            ("dep", |m| m.dep = 0),
        ];
        for (field, mutate) in cases {
            let mut facts = app_facts(&options);
            mutate(&mut facts.mitigations);
            let result = verify(&options, &facts);
            match &result {
                Err(LaunchFactMismatch::MitigationMismatch { field: got, .. }) => {
                    assert_eq!(*got, field)
                }
                other => panic!("{field}: {other:?}"),
            }
            assert_eq!(result.unwrap_err().step(), "verify-mitigations", "{field}");
        }
    }

    #[test]
    fn unrequested_extra_hardening_bits_are_accepted() {
        let options = LaunchOptions {
            mitigations: Mitigations::NONE,
            ..LaunchOptions::app_container()
        };
        let mut facts = app_facts(&options);
        facts.mitigations.strict_handle = 3;
        facts.mitigations.image_load = 1;
        facts.mitigations.dynamic_code = 1;
        assert_eq!(verify(&options, &facts), Ok(()));
    }

    #[test]
    fn observed_extra_hardening_flags_are_accepted() {
        let options = LaunchOptions::app_container();
        let mut facts = app_facts(&options);
        // These two values were observed on the real AppContainer worker on
        // this host when requesting Mitigations::HARDENED.
        facts.mitigations.strict_handle = 3;
        facts.mitigations.dep = 3;
        assert_eq!(verify(&options, &facts), Ok(()));
    }

    #[test]
    fn dynamic_code_relaxation_bits_are_rejected() {
        let options = LaunchOptions::app_container();
        for actual in [3u32, 5, 7] {
            let mut facts = app_facts(&options);
            facts.mitigations.dynamic_code = actual;
            assert_eq!(
                verify(&options, &facts),
                Err(LaunchFactMismatch::MitigationMismatch {
                    field: "dynamic_code",
                    expected: 1,
                    actual,
                })
            );
        }
    }

    #[test]
    fn worker_outside_the_job_is_rejected() {
        let options = LaunchOptions::app_container();
        let mut facts = app_facts(&options);
        facts.job.member = false;
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::WorkerNotInJob)
        );
        assert_eq!(LaunchFactMismatch::WorkerNotInJob.step(), "verify-job");
    }

    #[test]
    fn job_flag_and_limit_mismatches_are_rejected() {
        let options = LaunchOptions::app_container();

        // Kill-on-close missing.
        let mut facts = app_facts(&options);
        facts.job.limit_flags &= !JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        assert!(matches!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::JobLimitFlagsMismatch { .. })
        ));

        // An escape hatch flag is never requested.
        let mut facts = app_facts(&options);
        facts.job.limit_flags |= JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        assert!(matches!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::JobLimitFlagsMismatch { .. })
        ));

        // Single-process limit is not one.
        let mut facts = app_facts(&options);
        facts.job.active_process_limit = 0;
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::JobActiveProcessLimit { actual: 0 })
        );

        // Active accounting is not the one suspended worker.
        for active in [0u32, 2, 3] {
            let mut facts = app_facts(&options);
            facts.job.active_processes = active;
            assert_eq!(
                verify(&options, &facts),
                Err(LaunchFactMismatch::JobActiveProcesses { actual: active })
            );
        }
    }

    #[test]
    fn requested_memory_and_cpu_limits_must_match_exactly() {
        let memory = 64usize << 20;
        let cpu = Duration::from_secs(2);
        let options = LaunchOptions::app_container()
            .with_memory(memory)
            .with_cpu_time(cpu);

        let mut facts = app_facts(&options);
        facts.job.job_memory_limit = memory + 1;
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::JobMemoryLimit {
                expected: memory,
                actual: memory + 1,
            })
        );

        let mut facts = app_facts(&options);
        facts.job.limit_flags &= !JOB_OBJECT_LIMIT_JOB_MEMORY;
        assert!(matches!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::JobLimitFlagsMismatch { .. })
        ));

        let mut facts = app_facts(&options);
        facts.job.per_process_user_time_limit += 1;
        assert_eq!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::JobCpuLimit {
                expected: cpu_limit_ticks(cpu),
                actual: cpu_limit_ticks(cpu) + 1,
            })
        );

        let mut facts = app_facts(&options);
        facts.job.limit_flags &= !JOB_OBJECT_LIMIT_PROCESS_TIME;
        assert!(matches!(
            verify(&options, &facts),
            Err(LaunchFactMismatch::JobLimitFlagsMismatch { .. })
        ));
    }

    #[test]
    fn mismatch_steps_name_the_failed_category() {
        let cases = [
            (
                LaunchFactMismatch::NotAppContainer,
                "verify-app-container-token",
            ),
            (
                LaunchFactMismatch::IntegrityNotLow {
                    expected: 4096,
                    actual: 8192,
                },
                "verify-integrity-level",
            ),
            (LaunchFactMismatch::Elevated, "verify-elevation"),
            (
                LaunchFactMismatch::AdministratorsGroupEnabled,
                "verify-admin-group",
            ),
            (
                LaunchFactMismatch::PrivilegedGroupEnabled {
                    sid: "S-1-5-32-551".to_owned(),
                },
                "verify-admin-group",
            ),
            (
                LaunchFactMismatch::CapabilityPresent {
                    source: "TokenCapabilities",
                    sid: CAPABILITY_SID.to_owned(),
                },
                "verify-capabilities",
            ),
            (
                LaunchFactMismatch::PrivilegeNotAllowed {
                    name: "SeDebugPrivilege".to_owned(),
                    enabled: true,
                },
                "verify-privileges",
            ),
            (
                LaunchFactMismatch::MitigationMismatch {
                    field: "dynamic_code",
                    expected: 1,
                    actual: 0,
                },
                "verify-mitigations",
            ),
            (LaunchFactMismatch::WorkerNotInJob, "verify-job"),
        ];
        for (mismatch, expected_step) in cases {
            assert_eq!(mismatch.step(), expected_step, "{mismatch}");
            assert!(!mismatch.to_string().is_empty());
        }
    }
}
