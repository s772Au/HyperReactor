//! Windows runtime isolation for a newly built, dedicated worker executable.
//! Compile-time access must be controlled separately (see `native::compile_isolated`).
//!
//! Two profiles exist and they are not interchangeable:
//!
//! * [`Profile::AppContainer`] is a real boundary. The worker runs with an
//!   AppContainer token that has no capabilities, so it cannot read files that
//!   were not granted to its SID, cannot reach the network and cannot see the
//!   user's named objects. The host must own a persistent AppContainer profile
//!   for the lifetime of the worker.
//! * [`Profile::TrustedLowIntegrity`] only keeps a reviewed program from
//!   writing where the user can write. The token keeps the user's identity, so
//!   the worker can still read every file the user can read and can still use
//!   the network. It is not a boundary against unreviewed code.
//!
//! A launch that cannot apply its whole profile fails with a [`LaunchError`]
//! that names the call that failed. Nothing is ever downgraded silently.
use std::{
    ffi::OsStr,
    fmt,
    fs::File,
    io::{self, PipeReader, PipeWriter},
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, Isolation::*, *},
    System::{JobObjects::*, Threading::*},
};

mod launch_facts;
pub use launch_facts::{
    CONTAINER_ALLOWED_PRIVILEGES, JobFacts, LOW_INTEGRITY_RID, LaunchFactMismatch,
    LaunchFacts, PrivilegeFact, verify_launch_facts,
};

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}
fn wide_str(s: &str) -> Vec<u16> {
    wide(OsStr::new(s))
}

// Mitigation policy word for PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY. The word
// packs one four-bit field per policy; the field holds one option. The
// positions below were established by experiment on this host (Windows 11
// build 26300, ARM64): every other encoding tried was rejected by
// `CreateProcessW` with ERROR_INVALID_PARAMETER, and the kernel-reported
// policies are checked by the tests.
const MITIGATION_STRICT_HANDLE_CHECK: u64 = 1 << 24;
const MITIGATION_EXTENSION_POINT_DISABLE: u64 = 1 << 32;
const MITIGATION_DYNAMIC_CODE_ALWAYS_OFF: u64 = 1 << 36;
const MITIGATION_FONT_DISABLE: u64 = 1 << 48;
const MITIGATION_IMAGE_LOAD_NO_REMOTE: u64 = 1 << 52;

/// `SE_GROUP_INTEGRITY`, the attribute of a mandatory label SID.
const SE_GROUP_INTEGRITY: u32 = 0x20;

/// The isolation boundary a worker is launched with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// AppContainer token without capabilities, persistent per-launch profile,
    /// one-process job, handle allow-list, process mitigations.
    AppContainer,
    /// Restricted token at low integrity, one-process job, handle allow-list,
    /// process mitigations. Reviewed source only: the token keeps the user's
    /// identity, so reads and network access are not restricted.
    TrustedLowIntegrity,
}

/// Process mitigation policies applied at process creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mitigations {
    /// Raise an exception when the worker references an invalid handle.
    pub strict_handle_checks: bool,
    /// Disable AppInit DLLs and other legacy extension points.
    pub no_extension_points: bool,
    /// Refuse to load fonts that are not in the system font directory.
    pub no_non_system_fonts: bool,
    /// Refuse to load images from remote (UNC) locations.
    pub no_remote_images: bool,
    /// Refuse to create or modify executable memory.
    pub no_dynamic_code: bool,
}

impl Mitigations {
    pub const NONE: Self = Self {
        strict_handle_checks: false,
        no_extension_points: false,
        no_non_system_fonts: false,
        no_remote_images: false,
        no_dynamic_code: false,
    };
    /// Everything that cannot break a statically linked worker.
    pub const BASELINE: Self = Self {
        strict_handle_checks: true,
        no_extension_points: true,
        no_non_system_fonts: true,
        no_remote_images: true,
        no_dynamic_code: false,
    };
    /// Baseline plus a ban on executable memory.
    ///
    /// A ban on Win32k system calls is deliberately absent: a statically
    /// linked worker still dies during DLL initialisation with
    /// STATUS_DLL_INIT_FAILED when it is set.
    pub const HARDENED: Self = Self {
        no_dynamic_code: true,
        ..Self::BASELINE
    };

    pub const fn bits(self) -> u64 {
        let mut bits = 0;
        if self.strict_handle_checks {
            bits |= MITIGATION_STRICT_HANDLE_CHECK;
        }
        if self.no_extension_points {
            bits |= MITIGATION_EXTENSION_POINT_DISABLE;
        }
        if self.no_non_system_fonts {
            bits |= MITIGATION_FONT_DISABLE;
        }
        if self.no_remote_images {
            bits |= MITIGATION_IMAGE_LOAD_NO_REMOTE;
        }
        if self.no_dynamic_code {
            bits |= MITIGATION_DYNAMIC_CODE_ALWAYS_OFF;
        }
        bits
    }
}

/// Everything a launch needs beyond the binary path.
#[derive(Clone, Copy, Debug)]
pub struct LaunchOptions {
    pub profile: Profile,
    /// Hard ceiling on the committed memory of the worker job.
    pub memory: Option<usize>,
    /// Per-process user-mode CPU budget. The job terminates the worker when it
    /// is exhausted.
    pub cpu_time: Option<Duration>,
    pub mitigations: Mitigations,
}

impl LaunchOptions {
    pub const fn app_container() -> Self {
        Self {
            profile: Profile::AppContainer,
            memory: None,
            cpu_time: None,
            mitigations: Mitigations::HARDENED,
        }
    }
    pub const fn trusted_low_integrity() -> Self {
        Self {
            profile: Profile::TrustedLowIntegrity,
            memory: None,
            cpu_time: None,
            mitigations: Mitigations::BASELINE,
        }
    }
    pub const fn with_memory(mut self, memory: usize) -> Self {
        self.memory = Some(memory);
        self
    }
    pub const fn with_cpu_time(mut self, cpu_time: Duration) -> Self {
        self.cpu_time = Some(cpu_time);
        self
    }
}

/// The exact call that refused to create the worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchError {
    /// Name of the Win32 entry point that failed.
    pub step: &'static str,
    /// Win32 error code, or the HRESULT for the `userenv.dll` entry points.
    pub code: i32,
    pub detail: String,
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} failed with code {:#x}: {}",
            self.step, self.code, self.detail
        )
    }
}

impl std::error::Error for LaunchError {}

impl From<LaunchError> for io::Error {
    fn from(e: LaunchError) -> io::Error {
        io::Error::other(e)
    }
}

fn fail(step: &'static str) -> LaunchError {
    let e = io::Error::last_os_error();
    LaunchError {
        step,
        code: e.raw_os_error().unwrap_or(-1),
        detail: e.to_string(),
    }
}

fn fail_with(step: &'static str, e: io::Error) -> LaunchError {
    LaunchError {
        step,
        code: e.raw_os_error().unwrap_or(-1),
        detail: e.to_string(),
    }
}

fn fail_hr(step: &'static str, hr: i32) -> LaunchError {
    LaunchError {
        step,
        code: hr,
        detail: format!("HRESULT {hr:#010x}"),
    }
}

fn check_step(step: &'static str, b: i32) -> Result<(), LaunchError> {
    if b == 0 { Err(fail(step)) } else { Ok(()) }
}

fn check_code(step: &'static str, code: u32) -> Result<(), LaunchError> {
    if code == 0 {
        Ok(())
    } else {
        Err(fail_with(
            step,
            io::Error::from_raw_os_error(code as i32),
        ))
    }
}

#[track_caller]
fn ok(b: i32) -> io::Result<()> {
    if b == 0 {
        Err(io::Error::other(format!(
            "{} at {}",
            io::Error::last_os_error(),
            std::panic::Location::caller()
        )))
    } else {
        Ok(())
    }
}
fn sid_string(sid: PSID) -> Option<String> {
    if sid.is_null() {
        return None;
    }
    let mut p: *mut u16 = null_mut();
    // SAFETY: the SID is valid and the returned buffer is freed below.
    unsafe {
        if ConvertSidToStringSidW(sid, &mut p) == 0 {
            return None;
        }
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        LocalFree(p.cast());
        Some(s)
    }
}

/// How the AppContainer identity of a worker is obtained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerIdentity<'a> {
    /// Register a profile under this name for the lifetime of the worker and
    /// delete it when the worker is dropped. A name that is already
    /// registered is an error.
    Register(&'a str),
    /// Use the SID derived from this name without registering it. Windows 11
    /// (build 26300) refuses to start such a process with
    /// `ERROR_FILE_NOT_FOUND`; the variant exists so that the refusal can be
    /// observed and tested.
    Derived(&'a str),
}

/// The AppContainer identity and environment of a worker, stated explicitly.
#[derive(Clone, Copy, Debug)]
pub struct ContainerSetup<'a> {
    pub identity: ContainerIdentity<'a>,
    /// The worker's environment. `LOCALAPPDATA` has to be present.
    pub environment: &'a [(&'a str, &'a str)],
}

/// The AppContainer SID of one worker, with the profile it owns.
struct Container {
    // Present only when this value registered the profile and therefore owns
    // its deletion.
    name: Option<Vec<u16>>,
    // Stored as an integer so the worker stays `Send`; the SID is owned by
    // this value and is never shared.
    sid: usize,
}

impl Container {
    fn create(identity: ContainerIdentity<'_>) -> Result<Self, LaunchError> {
        let mut sid: PSID = null_mut();
        let name = match identity {
            ContainerIdentity::Register(name) => {
                let name = wide_str(name);
                // SAFETY: all strings are NUL-terminated and outlive the call.
                let hr = unsafe {
                    CreateAppContainerProfile(
                        name.as_ptr(),
                        wide_str("HyperReactor worker").as_ptr(),
                        wide_str("HyperReactor isolated worker").as_ptr(),
                        null(),
                        0,
                        &mut sid,
                    )
                };
                if hr != 0 || sid.is_null() {
                    return Err(fail_hr("CreateAppContainerProfile", hr));
                }
                Some(name)
            }
            ContainerIdentity::Derived(name) => {
                let name = wide_str(name);
                // SAFETY: the name is NUL-terminated and outlives the call.
                let hr = unsafe {
                    DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid)
                };
                if hr != 0 || sid.is_null() {
                    return Err(fail_hr("DeriveAppContainerSidFromAppContainerName", hr));
                }
                None
            }
        };
        Ok(Self {
            name,
            sid: sid as usize,
        })
    }

    fn sid(&self) -> PSID {
        self.sid as PSID
    }

    /// Add one access entry for the container SID to `path`.
    fn grant(&self, path: &[u16], mask: u32, inherit: bool) -> Result<(), LaunchError> {
        grant_sid(self.sid(), path, mask, inherit)
    }
}

/// Add one access entry for `sid` to `path`.
pub(crate) fn grant_sid(
    sid: PSID,
    path: &[u16],
    mask: u32,
    inherit: bool,
) -> Result<(), LaunchError> {
    // SAFETY: path is NUL-terminated. The original DACL lives inside sd.
    unsafe {
        let mut sd = null_mut();
        let mut old = null_mut();
        check_code(
            "GetNamedSecurityInfoW",
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut old,
                null_mut(),
                &mut sd,
            ),
        )?;
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: mask,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: if inherit {
                OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
            } else {
                NO_INHERITANCE
            },
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                ptstrName: sid as *mut u16,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut acl = null_mut();
        let code = SetEntriesInAclW(1, &entry, old, &mut acl);
        LocalFree(sd);
        check_code("SetEntriesInAclW", code)?;
        let code = SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl,
            null(),
        );
        LocalFree(acl.cast());
        check_code("SetNamedSecurityInfoW", code)
    }
}

/// The mitigation policies the kernel reports for a running process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MitigationFacts {
    /// `PROCESS_MITIGATION_IMAGE_LOAD_POLICY.Flags`.
    pub image_load: u32,
    /// `PROCESS_MITIGATION_STRICT_HANDLE_CHECK_POLICY.Flags`.
    pub strict_handle: u32,
    /// `PROCESS_MITIGATION_EXTENSION_POINT_DISABLE_POLICY.Flags`.
    pub extension_point: u32,
    /// `PROCESS_MITIGATION_FONT_DISABLE_POLICY.Flags`.
    pub font: u32,
    /// `PROCESS_MITIGATION_DYNAMIC_CODE_POLICY.Flags`.
    pub dynamic_code: u32,
    /// `PROCESS_MITIGATION_SYSTEM_CALL_DISABLE_POLICY.Flags`.
    pub system_call_disable: u32,
    /// `PROCESS_MITIGATION_CHILD_PROCESS_POLICY.Flags`.
    pub child_process: u32,
    /// `GetProcessDEPPolicy` flags; 1 is `PROCESS_DEP_ENABLE`.
    pub dep: u32,
}

fn query_mitigation(process: HANDLE, policy: PROCESS_MITIGATION_POLICY) -> io::Result<u32> {
    let mut flags = 0u32;
    // SAFETY: every queried policy is a 32-bit flags structure.
    ok(unsafe {
        GetProcessMitigationPolicy(
            process,
            policy,
            (&raw mut flags).cast(),
            size_of_val(&flags),
        )
    })?;
    Ok(flags)
}

/// Query every mitigation policy the launch verifier compares. Any query
/// failure is an error; there is no default that looks like a safe value.
fn query_process_mitigations(process: HANDLE) -> io::Result<MitigationFacts> {
    let mut dep = 0u32;
    let mut permanent = 0;
    // SAFETY: both out parameters are valid for the duration of the call.
    ok(unsafe { GetProcessDEPPolicy(process, &mut dep, &mut permanent) })?;
    Ok(MitigationFacts {
        image_load: query_mitigation(process, ProcessImageLoadPolicy)?,
        strict_handle: query_mitigation(process, ProcessStrictHandleCheckPolicy)?,
        extension_point: query_mitigation(process, ProcessExtensionPointDisablePolicy)?,
        font: query_mitigation(process, ProcessFontDisablePolicy)?,
        dynamic_code: query_mitigation(process, ProcessDynamicCodePolicy)?,
        system_call_disable: query_mitigation(process, ProcessSystemCallDisablePolicy)?,
        child_process: query_mitigation(process, ProcessChildProcessPolicy)?,
        dep,
    })
}

impl Drop for Container {
    fn drop(&mut self) {
        // SAFETY: the SID and the name are owned by this object.
        unsafe {
            if let Some(name) = &self.name {
                DeleteAppContainerProfile(name.as_ptr());
            }
            FreeSid(self.sid());
        }
    }
}

pub(crate) struct Attributes(pub(crate) Vec<usize>);
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast());
        }
    }
}

/// A kill-on-close job object. Compilers and workers run inside one so that no
/// child survives a timeout, a cancellation or a host crash.
pub(crate) struct Job {
    handle: OwnedHandle,
}
impl Job {
    /// `memory` caps the committed memory of the whole job. `single_process`
    /// forbids any child process. Limits that cannot be applied are an error,
    /// never a silent downgrade.
    pub(crate) fn new(memory: Option<usize>, single_process: bool) -> io::Result<Self> {
        Self::with_cpu(memory, single_process, None)
    }

    /// Same as [`Job::new`] with a per-process user-mode CPU budget. The job
    /// terminates a process that exhausts it.
    pub(crate) fn with_cpu(
        memory: Option<usize>,
        single_process: bool,
        cpu_time: Option<Duration>,
    ) -> io::Result<Self> {
        // SAFETY: the handle returned by CreateJobObjectW is owned exactly once.
        unsafe {
            let raw = CreateJobObjectW(null(), null());
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let handle = OwnedHandle::from_raw_handle(raw);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            let mut flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if single_process {
                flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
                limits.BasicLimitInformation.ActiveProcessLimit = 1;
            }
            if let Some(bytes) = memory {
                flags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                limits.JobMemoryLimit = bytes;
            }
            if let Some(cpu) = cpu_time {
                flags |= JOB_OBJECT_LIMIT_PROCESS_TIME;
                // The limit is expressed in 100 nanosecond units.
                limits.BasicLimitInformation.PerProcessUserTimeLimit =
                    launch_facts::cpu_limit_ticks(cpu);
            }
            limits.BasicLimitInformation.LimitFlags = flags;
            ok(SetInformationJobObject(
                handle.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            ))?;
            Ok(Self { handle })
        }
    }

    pub(crate) fn assign(&self, process: HANDLE) -> io::Result<()> {
        // SAFETY: both handles are live for the duration of the call.
        ok(unsafe { AssignProcessToJobObject(self.handle.as_raw_handle(), process) })
    }

    pub(crate) fn terminate(&self, code: u32) -> io::Result<()> {
        // SAFETY: only processes that were assigned to this job are affected.
        ok(unsafe { TerminateJobObject(self.handle.as_raw_handle(), code) })
    }

    fn accounting(&self) -> io::Result<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the buffer matches the class size and outlives the call.
        ok(unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            )
        })?;
        Ok(info)
    }

    /// Read the job's limits and membership back from the kernel. The caller
    /// passes the suspended worker handle; every successful call must see the
    /// worker in this job and exactly the requested limits.
    fn facts(&self, process: HANDLE) -> io::Result<JobFacts> {
        let mut member = 0;
        // SAFETY: both handles are live for the duration of the call and
        // `member` is a valid out parameter.
        ok(unsafe { IsProcessInJob(process, self.handle.as_raw_handle(), &mut member) })?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: the buffer matches the class size and outlives the call.
        ok(unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw mut limits).cast(),
                size_of_val(&limits) as u32,
                null_mut(),
            )
        })?;
        let accounting = self.accounting()?;
        Ok(JobFacts {
            member: member != 0,
            limit_flags: limits.BasicLimitInformation.LimitFlags,
            active_process_limit: limits.BasicLimitInformation.ActiveProcessLimit,
            job_memory_limit: limits.JobMemoryLimit,
            per_process_user_time_limit: limits.BasicLimitInformation.PerProcessUserTimeLimit,
            active_processes: accounting.ActiveProcesses,
        })
    }

    /// Accumulated user plus kernel time of every process that ran in the job.
    pub(crate) fn cpu_time(&self) -> io::Result<Duration> {
        let info = self.accounting()?;
        let ticks = u64::try_from(info.TotalUserTime.max(0))
            .unwrap_or(0)
            .saturating_add(u64::try_from(info.TotalKernelTime.max(0)).unwrap_or(0));
        Ok(Duration::from_nanos(ticks.saturating_mul(100)))
    }

    pub(crate) fn active_processes(&self) -> io::Result<u32> {
        Ok(self.accounting()?.ActiveProcesses)
    }

    /// Peak committed memory of the job in bytes.
    pub(crate) fn peak_memory(&self) -> io::Result<usize> {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: the buffer matches the class size and outlives the call.
        ok(unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            )
        })?;
        Ok(info.PeakJobMemoryUsed.max(info.PeakProcessMemoryUsed))
    }

    fn duplicate(handle: HANDLE) -> io::Result<File> {
        let mut out = null_mut();
        // SAFETY: the duplicate is a new handle in this process, owned by the caller.
        ok(unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                handle,
                GetCurrentProcess(),
                &mut out,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        })?;
        // SAFETY: `out` is a fresh duplicate owned by this process.
        Ok(File::from(unsafe { OwnedHandle::from_raw_handle(out) }))
    }
}

/// What the worker's primary token actually looks like after launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenFacts {
    /// Mandatory integrity level as a RID: 4096 is low.
    pub integrity: u32,
    pub app_container: bool,
    pub app_container_sid: Option<String>,
    pub elevated: bool,
    /// Group SIDs that are enabled and therefore grant access.
    pub groups: Vec<String>,
    /// Group SIDs that are present but not enabled (deny-only or disabled).
    /// They never grant access.
    pub inactive_groups: Vec<String>,
    /// Number of privileges in the token, enabled and disabled together.
    pub privileges: u32,
    /// Every privilege with its resolved name and enabled state. The launch
    /// verifier rejects a token whose reported count and resolved names do not
    /// agree instead of guessing which privileges are present.
    pub privilege_details: Vec<PrivilegeFact>,
    /// Every SID returned by `TokenCapabilities`. A capability-less
    /// AppContainer launch must observe an empty list.
    pub capabilities: Vec<String>,
}

fn token_bytes(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u8>> {
    let mut len = 0u32;
    // SAFETY: the first call only asks for the required size.
    unsafe { GetTokenInformation(token, class, null_mut(), 0, &mut len) };
    // Some classes, TokenElevation among them, reject a buffer that is larger
    // than the structure, so the exact size is tried first.
    for extra in [0u32, 64, 256] {
        let mut buf = vec![0u8; len as usize + extra as usize];
        let mut returned = 0u32;
        // SAFETY: the buffer is large enough for the class and outlives the call.
        if unsafe {
            GetTokenInformation(
                token,
                class,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut returned,
            )
        } != 0
        {
            buf.truncate(returned as usize);
            return Ok(buf);
        }
    }
    Err(io::Error::last_os_error())
}

fn token_groups(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
) -> io::Result<(Vec<String>, Vec<String>)> {
    let buf = token_bytes(token, class)?;
    if buf.len() < 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short TOKEN_GROUPS buffer",
        ));
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    // TOKEN_GROUPS is { DWORD GroupCount; SID_AND_ATTRIBUTES Groups[] } and
    // the array starts at the alignment of a pointer.
    let mut off = 8usize;
    let mut enabled = Vec::with_capacity(count);
    let mut inactive = Vec::new();
    for _ in 0..count {
        if off + 16 > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated TOKEN_GROUPS buffer",
            ));
        }
        let sid = usize::from_le_bytes(buf[off..off + 8].try_into().unwrap()) as PSID;
        let attributes = u32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap());
        // A truncated group list or an unformattable SID must fail closed: a
        // skipped group could hide an enabled capability.
        let text = sid_string(sid).ok_or_else(|| {
            io::Error::other("TOKEN_GROUPS contains a SID that could not be formatted")
        })?;
        // SE_GROUP_ENABLED is 0x4; a deny-only or disabled group grants nothing.
        if attributes & 0x4 != 0 {
            enabled.push(text);
        } else {
            inactive.push(text);
        }
        off += 16;
    }
    Ok((enabled, inactive))
}

/// Resolve every entry of `TokenPrivileges` to its name and enabled state.
/// Failure is an error: an unresolved privilege must not be mistaken for a
/// missing one. `TOKEN_PRIVILEGES` is { DWORD PrivilegeCount;
/// LUID_AND_ATTRIBUTES Privileges[] }, with each entry 12 bytes (8-byte LUID
/// plus 4-byte attributes).
fn token_privileges(token: HANDLE) -> io::Result<Vec<PrivilegeFact>> {
    let buf = token_bytes(token, TokenPrivileges)?;
    if buf.len() < 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short TokenPrivileges buffer",
        ));
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let mut off = 4usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if off + 12 > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated TokenPrivileges buffer",
            ));
        }
        let luid = LUID {
            LowPart: u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()),
            HighPart: i32::from_le_bytes(buf[off + 4..off + 8].try_into().unwrap()),
        };
        let attributes = u32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap());
        let mut len = 0u32;
        // SAFETY: the first call asks for the required buffer size. The LUID
        // is a local value that outlives both calls.
        unsafe { LookupPrivilegeNameW(null(), &luid, null_mut(), &mut len) };
        if len == 0 {
            return Err(io::Error::other(format!(
                "LookupPrivilegeNameW failed for LUID {:#x}:{:#x}: {}",
                luid.LowPart,
                luid.HighPart,
                io::Error::last_os_error()
            )));
        }
        let mut name = vec![0u16; len as usize + 1];
        // SAFETY: `name` is writable for `len` UTF-16 code units.
        if unsafe { LookupPrivilegeNameW(null(), &luid, name.as_mut_ptr(), &mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        name.truncate(len as usize);
        let name = String::from_utf16(&name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "privilege name is not valid UTF-16",
            )
        })?;
        out.push(PrivilegeFact {
            name,
            enabled: attributes & SE_PRIVILEGE_ENABLED != 0,
        });
        off += 12;
    }
    Ok(out)
}

/// SIDs returned by `TokenCapabilities`, which has `TOKEN_GROUPS` layout.
/// Every entry is retained; an empty-capability token must return none.
fn token_capabilities(token: HANDLE) -> io::Result<Vec<String>> {
    let buf = token_bytes(token, TokenCapabilities)?;
    if buf.len() < 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short TokenCapabilities buffer",
        ));
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let mut off = 8usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if off + 16 > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated TokenCapabilities buffer",
            ));
        }
        let sid = usize::from_le_bytes(buf[off..off + 8].try_into().unwrap()) as PSID;
        let text = sid_string(sid).ok_or_else(|| {
            io::Error::other("TokenCapabilities contains a SID that could not be formatted")
        })?;
        out.push(text);
        off += 16;
    }
    Ok(out)
}

fn token_facts(token: HANDLE) -> io::Result<TokenFacts> {
    // SAFETY: every buffer handed to GetTokenInformation is sized by the API.
    unsafe {
        let integrity = {
            let buf = token_bytes(token, TokenIntegrityLevel)?;
            if buf.len() < size_of::<PSID>() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "short TokenIntegrityLevel buffer",
                ));
            }
            let sid = *(buf.as_ptr() as *const PSID);
            if sid.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "TokenIntegrityLevel has no SID",
                ));
            }
            *GetSidSubAuthority(sid, 0)
        };
        let container = token_bytes(token, TokenIsAppContainer)?;
        if container.len() < 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short TokenIsAppContainer buffer",
            ));
        }
        let app_container =
            u32::from_le_bytes(container[0..4].try_into().unwrap()) == 1;
        let app_container_sid = match token_bytes(token, TokenAppContainerSid) {
            Ok(buf) if buf.len() >= size_of::<PSID>() => {
                let sid = *(buf.as_ptr() as *const PSID);
                sid_string(sid)
            }
            Ok(_) => None,
            Err(e) if app_container => return Err(e),
            Err(_) => None,
        };
        let elevation = token_bytes(token, TokenElevation)?;
        if elevation.len() < 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short TokenElevation buffer",
            ));
        }
        let elevated = u32::from_le_bytes(elevation[0..4].try_into().unwrap()) == 1;
        let privilege_details = token_privileges(token)?;
        let privileges = u32::try_from(privilege_details.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "too many token privileges")
        })?;
        let capabilities = match token_capabilities(token) {
            Ok(capabilities) => capabilities,
            Err(e) if app_container => return Err(e),
            Err(_) => Vec::new(),
        };
        let (groups, inactive_groups) = token_groups(token, TokenGroups)?;
        Ok(TokenFacts {
            integrity,
            app_container,
            app_container_sid,
            elevated,
            groups,
            inactive_groups,
            privileges,
            privilege_details,
            capabilities,
        })
    }
}

/// The primary token of this process, for hosts that report their own state.
pub fn current_token_facts() -> io::Result<TokenFacts> {
    let mut raw = null_mut();
    // SAFETY: the token handle is owned by this function.
    unsafe {
        ok(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw))?;
        let token = OwnedHandle::from_raw_handle(raw);
        token_facts(token.as_raw_handle())
    }
}

/// A created process that has not been resumed yet. It is terminated unless
/// the launch finishes.
struct Suspended {
    process: Option<OwnedHandle>,
    thread: Option<OwnedHandle>,
}
impl Suspended {
    fn process(&self) -> HANDLE {
        self.process.as_ref().expect("suspended process").as_raw_handle()
    }
    fn thread(&self) -> HANDLE {
        self.thread.as_ref().expect("suspended thread").as_raw_handle()
    }
    /// Terminate the still-suspended worker and wait briefly for the kernel to
    /// confirm that it has exited. The `Drop` guard remains the backstop for
    /// every error path (including a failure of this call).
    fn terminate_and_wait(&self) -> io::Result<()> {
        // SAFETY: the process handle is owned by this object.
        unsafe {
            if TerminateProcess(self.process(), 1) == 0 {
                return Err(io::Error::last_os_error());
            }
            match WaitForSingleObject(self.process(), 2000) {
                WAIT_OBJECT_0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        }
    }
    /// Give up the kill guard and hand the handles to the caller.
    fn disarm(mut self) -> (OwnedHandle, OwnedHandle) {
        (
            self.process.take().expect("suspended process"),
            self.thread.take().expect("suspended thread"),
        )
    }
}
impl Drop for Suspended {
    fn drop(&mut self) {
        let Some(process) = self.process.take() else {
            return;
        };
        // SAFETY: the handles are owned by this object.
        unsafe {
            TerminateProcess(process.as_raw_handle(), 1);
            WaitForSingleObject(process.as_raw_handle(), 2000);
        }
    }
}

/// Collect every fact compared by [`verify_launch_facts`] from the suspended
/// process itself and from the job that owns it. Each item comes from a live
/// handle owned by this launch: the token from `OpenProcessToken(process)`,
/// mitigations from `GetProcessMitigationPolicy` / `GetProcessDEPPolicy` on
/// `process`, and job membership/limits/accounting from `IsProcessInJob` and
/// `QueryInformationJobObject` on `job`. There is no caller-supplied fact and
/// no default value on a query error.
fn observe_launch_facts(
    process: HANDLE,
    job: &Job,
) -> Result<LaunchFacts, (&'static str, io::Error)> {
    let mut raw = null_mut();
    // SAFETY: `raw` receives a new handle owned by the token value below.
    unsafe { ok(OpenProcessToken(process, TOKEN_QUERY, &mut raw)) }
        .map_err(|e| ("OpenProcessToken(worker)", e))?;
    // SAFETY: the handle was returned by OpenProcessToken and is owned here.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let token = token_facts(token.as_raw_handle())
        .map_err(|e| ("GetTokenInformation(worker)", e))?;
    let mitigations = query_process_mitigations(process)
        .map_err(|e| ("GetProcessMitigationPolicy(worker)", e))?;
    let job = job
        .facts(process)
        .map_err(|e| ("QueryInformationJobObject(worker)", e))?;
    Ok(LaunchFacts {
        token,
        mitigations,
        job,
    })
}

pub struct IsolatedWorker {
    pub input: PipeWriter,
    pub output: PipeReader,
    revision: Option<(u64, u64)>,
    pub(crate) process: OwnedHandle,
    job: Option<Job>,
    // Held only so the AppContainer profile is deleted with the worker.
    _container: Option<Container>,
    profile: Profile,
    mitigations: u64,
}
impl Drop for IsolatedWorker {
    fn drop(&mut self) {
        // SAFETY: only the process created below is terminated, before profile teardown.
        unsafe {
            if WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_TIMEOUT {
                TerminateProcess(self.process.as_raw_handle(), 1);
                WaitForSingleObject(self.process.as_raw_handle(), 2000);
            }
        }
    }
}

impl IsolatedWorker {
    pub(crate) fn is_container(&self) -> bool {
        self.profile == Profile::AppContainer
    }

    /// The profile this worker was launched with.
    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// The mitigation policy word that was applied at process creation.
    pub fn mitigations(&self) -> u64 {
        self.mitigations
    }

    pub fn process_id(&self) -> u32 {
        // SAFETY: the process handle is owned for the duration of this call.
        unsafe { GetProcessId(self.process.as_raw_handle()) }
    }

    /// The primary token of the running worker, read from the outside.
    pub fn token_facts(&self) -> io::Result<TokenFacts> {
        let mut raw = null_mut();
        // SAFETY: the token handle is owned by this function.
        unsafe {
            ok(OpenProcessToken(
                self.process.as_raw_handle(),
                TOKEN_QUERY,
                &mut raw,
            ))?;
            let token = OwnedHandle::from_raw_handle(raw);
            token_facts(token.as_raw_handle())
        }
    }

    /// The mitigation policies the kernel reports for the running worker.
    pub fn mitigation_facts(&self) -> io::Result<MitigationFacts> {
        query_process_mitigations(self.process.as_raw_handle())
    }

    pub fn exit_code(&self) -> io::Result<u32> {
        let mut code = 0;
        unsafe {
            ok(GetExitCodeProcess(self.process.as_raw_handle(), &mut code))?;
        }
        Ok(code)
    }
    /// Accumulated CPU time of the worker since launch.
    pub fn cpu_time(&self) -> io::Result<Duration> {
        self.job()?.cpu_time()
    }
    /// Peak committed memory of the worker in bytes.
    pub fn peak_memory(&self) -> io::Result<usize> {
        self.job()?.peak_memory()
    }
    fn job(&self) -> io::Result<&Job> {
        self.job
            .as_ref()
            .ok_or_else(|| io::Error::other("the worker job is closed"))
    }
    /// A second reader for the worker's stdout. The deployer owns worker I/O
    /// through duplicates, so the original handles are never read concurrently.
    pub(crate) fn duplicate_output(&self) -> io::Result<File> {
        Job::duplicate(self.output.as_raw_handle())
    }
    /// A second writer for the worker's stdin.
    pub(crate) fn duplicate_input(&self) -> io::Result<File> {
        Job::duplicate(self.input.as_raw_handle())
    }

    /// Close the job handle without touching the process. With
    /// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` the worker is terminated by the
    /// kernel; the caller confirms with [`IsolatedWorker::exited`].
    pub fn close_job(&mut self) {
        self.job = None;
    }

    /// Only use a freshly staged build. Never fall back to a weaker profile.
    pub fn launch_with(binary: &Path, options: &LaunchOptions) -> Result<Self, LaunchError> {
        match options.profile {
            Profile::AppContainer => {
                let root = std::env::var("SystemRoot").map_err(|_| LaunchError {
                    step: "environment",
                    code: ERROR_ENVVAR_NOT_FOUND as i32,
                    detail: "SystemRoot is required to build the worker environment".into(),
                })?;
                let directory = binary
                    .parent()
                    .ok_or(LaunchError {
                        step: "working-directory",
                        code: 0,
                        detail: "the worker binary has no parent directory".into(),
                    })?
                    .to_string_lossy()
                    .into_owned();
                let name = format!(
                    "HyperReactor.{}.{}",
                    std::process::id(),
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                );
                // The worker's own directory is passed as LOCALAPPDATA so that
                // no host path is disclosed to the worker.
                let pairs = [
                    ("SystemRoot", root.as_str()),
                    ("LOCALAPPDATA", directory.as_str()),
                ];
                let setup = ContainerSetup {
                    identity: ContainerIdentity::Register(&name),
                    environment: &pairs,
                };
                Self::launch_impl(binary, Some(&setup), options)
            }
            Profile::TrustedLowIntegrity => Self::launch_impl(binary, None, options),
        }
    }

    /// Launch an AppContainer worker with an explicit identity and
    /// environment. `options.profile` has to be [`Profile::AppContainer`].
    ///
    /// [`IsolatedWorker::launch_with`] uses a unique registered profile and a
    /// two-variable environment. This entry point exists for hosts that pin a
    /// profile name and for the diagnosis of the failure modes.
    pub fn launch_container(
        binary: &Path,
        setup: &ContainerSetup<'_>,
        options: &LaunchOptions,
    ) -> Result<Self, LaunchError> {
        if options.profile != Profile::AppContainer {
            return Err(LaunchError {
                step: "profile",
                code: 0,
                detail: "launch_container needs Profile::AppContainer".into(),
            });
        }
        Self::launch_impl(binary, Some(setup), options)
    }

    fn launch_impl(
        binary: &Path,
        setup: Option<&ContainerSetup<'_>>,
        options: &LaunchOptions,
    ) -> Result<Self, LaunchError> {
        let path = wide(binary.as_os_str());
        let cwd = wide(
            binary
                .parent()
                .ok_or(LaunchError {
                    step: "working-directory",
                    code: 0,
                    detail: "the worker binary has no parent directory".into(),
                })?
                .as_os_str(),
        );
        let mut container = match setup {
            Some(setup) => {
                let c = Container::create(setup.identity)?;
                // The binary is read and executed; the dedicated working
                // directory is also writable so the worker can keep its own
                // state there and nowhere else.
                c.grant(&path, GENERIC_READ | GENERIC_EXECUTE, false)?;
                c.grant(
                    &cwd,
                    GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE,
                    true,
                )?;
                Some(c)
            }
            None => None,
        };
        let env = match setup {
            Some(setup) => environment_block(setup.environment),
            None => low_integrity_environment(),
        };
        let (read, input) = io::pipe().map_err(|e| fail_with("CreatePipe", e))?;
        let (output, write) = io::pipe().map_err(|e| fail_with("CreatePipe", e))?;
        let handles = [read.as_raw_handle(), write.as_raw_handle()];
        let mitigations = options.mitigations.bits();
        // SAFETY: all pointer-backed attributes outlive the process creation
        // call. Each returned handle is transferred exactly once.
        unsafe {
            for h in handles {
                check_step("SetHandleInformation", SetHandleInformation(
                    h,
                    HANDLE_FLAG_INHERIT,
                    HANDLE_FLAG_INHERIT,
                ))?;
            }
            // Handle list, optional security capabilities, optional mitigation
            // policy.
            //
            // `PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY` is deliberately not
            // used: with it a statically linked worker dies during DLL
            // initialisation (STATUS_DLL_INIT_FAILED) on this host. The job
            // limit is what forbids a second process.
            let count = 1 + container.is_some() as u32 + (mitigations != 0) as u32;
            let mut bytes = 0;
            InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes);
            if bytes == 0 {
                return Err(fail("InitializeProcThreadAttributeList"));
            }
            let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
            let ptr = storage.as_mut_ptr().cast();
            check_step(
                "InitializeProcThreadAttributeList",
                InitializeProcThreadAttributeList(ptr, count, 0, &mut bytes),
            )?;
            let _attrs = Attributes(storage);
            // The attribute list keeps a pointer to this value, so it has to
            // outlive the process creation call below.
            let caps = SECURITY_CAPABILITIES {
                AppContainerSid: container.as_ref().map_or(null_mut(), |c| c.sid()),
                ..Default::default()
            };
            if container.is_some() {
                check_step(
                    "UpdateProcThreadAttribute(SECURITY_CAPABILITIES)",
                    UpdateProcThreadAttribute(
                        ptr,
                        0,
                        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                        (&raw const caps).cast(),
                        size_of_val(&caps),
                        null_mut(),
                        null(),
                    ),
                )?;
            }
            if mitigations != 0 {
                check_step(
                    "UpdateProcThreadAttribute(MITIGATION_POLICY)",
                    UpdateProcThreadAttribute(
                        ptr,
                        0,
                        PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY as usize,
                        (&raw const mitigations).cast(),
                        size_of_val(&mitigations),
                        null_mut(),
                        null(),
                    ),
                )?;
            }
            check_step(
                "UpdateProcThreadAttribute(HANDLE_LIST)",
                UpdateProcThreadAttribute(
                    ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handles.as_ptr().cast(),
                    size_of_val(&handles),
                    null_mut(),
                    null(),
                ),
            )?;
            // Created before the process so a failure cannot leave a running child.
            let job = Job::with_cpu(options.memory, true, options.cpu_time)
                .map_err(|e| fail_with("CreateJobObjectW", e))?;
            let start = STARTUPINFOEXW {
                lpAttributeList: ptr,
                StartupInfo: STARTUPINFOW {
                    cb: size_of::<STARTUPINFOEXW>() as u32,
                    dwFlags: STARTF_USESTDHANDLES,
                    hStdInput: handles[0],
                    hStdOutput: handles[1],
                    hStdError: handles[1],
                    ..Default::default()
                },
            };
            let mut pi = PROCESS_INFORMATION::default();
            let flags = EXTENDED_STARTUPINFO_PRESENT
                | CREATE_NO_WINDOW
                | CREATE_UNICODE_ENVIRONMENT
                | CREATE_SUSPENDED;
            if container.is_some() {
                check_step(
                    "CreateProcessW",
                    CreateProcessW(
                        path.as_ptr(),
                        null_mut(),
                        null(),
                        null(),
                        1,
                        flags,
                        env.as_ptr().cast(),
                        cwd.as_ptr(),
                        &start.StartupInfo,
                        &mut pi,
                    ),
                )?;
            } else {
                let mut raw = null_mut();
                check_step(
                    "OpenProcessToken",
                    OpenProcessToken(
                        GetCurrentProcess(),
                        TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ASSIGN_PRIMARY,
                        &mut raw,
                    ),
                )?;
                let parent = OwnedHandle::from_raw_handle(raw);
                let mut restricted = null_mut();
                check_step(
                    "CreateRestrictedToken",
                    CreateRestrictedToken(
                        parent.as_raw_handle(),
                        DISABLE_MAX_PRIVILEGE,
                        0,
                        null(),
                        0,
                        null(),
                        0,
                        null(),
                        &mut restricted,
                    ),
                )?;
                let restricted = OwnedHandle::from_raw_handle(restricted);
                let mut sid = null_mut();
                check_step(
                    "ConvertStringSidToSidW",
                    ConvertStringSidToSidW(wide_str("S-1-16-4096").as_ptr(), &mut sid),
                )?;
                let label = TOKEN_MANDATORY_LABEL {
                    Label: SID_AND_ATTRIBUTES {
                        Sid: sid,
                        Attributes: SE_GROUP_INTEGRITY,
                    },
                };
                let res = check_step(
                    "SetTokenInformation(TokenIntegrityLevel)",
                    SetTokenInformation(
                        restricted.as_raw_handle(),
                        TokenIntegrityLevel,
                        (&raw const label).cast(),
                        size_of_val(&label) as u32 + GetLengthSid(sid),
                    ),
                );
                LocalFree(sid);
                res?;
                check_step(
                    "CreateProcessAsUserW",
                    CreateProcessAsUserW(
                        restricted.as_raw_handle(),
                        path.as_ptr(),
                        null_mut(),
                        null(),
                        null(),
                        1,
                        flags,
                        env.as_ptr().cast(),
                        cwd.as_ptr(),
                        &start.StartupInfo,
                        &mut pi,
                    ),
                )?;
            }
            let suspended = Suspended {
                process: Some(OwnedHandle::from_raw_handle(pi.hProcess)),
                thread: Some(OwnedHandle::from_raw_handle(pi.hThread)),
            };
            check_step(
                "AssignProcessToJobObject",
                AssignProcessToJobObject(job.handle.as_raw_handle(), suspended.process()),
            )?;
            let observed = observe_launch_facts(suspended.process(), &job)
                .map_err(|(step, e)| fail_with(step, e))?;
            // The expected SID is the SID requested in SECURITY_CAPABILITIES
            // above, formatted from the same Container value that is kept for
            // the lifetime of the worker.
            let expected_sid = match &container {
                Some(container) => Some(sid_string(container.sid()).ok_or(LaunchError {
                    step: "verify-app-container-sid",
                    code: 0,
                    detail: "the requested AppContainer SID could not be formatted".into(),
                })?),
                None => None,
            };
            if let Err(mismatch) =
                verify_launch_facts(options, expected_sid.as_deref(), &observed)
            {
                // Never resume on a mismatch. Termination is explicit here; the
                // Suspended Drop below is the backstop if this call also fails
                // or if any fact query returned an error above.
                return Err(match suspended.terminate_and_wait() {
                    Ok(()) => LaunchError {
                        step: mismatch.step(),
                        code: 0,
                        detail: mismatch.to_string(),
                    },
                    Err(e) => LaunchError {
                        step: "verify-terminate-worker",
                        code: e.raw_os_error().unwrap_or(-1),
                        detail: format!(
                            "{mismatch}; terminating the suspended worker failed: {e}"
                        ),
                    },
                });
            }
            if ResumeThread(suspended.thread()) == u32::MAX {
                return Err(fail("ResumeThread"));
            }
            let (process, thread) = suspended.disarm();
            drop(thread);
            let worker = Self {
                input,
                output,
                revision: None,
                process,
                job: Some(job),
                _container: container.take(),
                profile: options.profile,
                mitigations,
            };
            Ok(worker)
        }
    }
}

/// The environment block for a low integrity worker.
fn low_integrity_environment() -> Vec<u16> {
    let mut env = wide_str(&format!(
        "SystemRoot={}",
        std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into())
    ));
    env.push(0);
    env
}

/// An explicit environment block, as a UTF-16 double-NUL-terminated block.
///
/// `CreateProcessW` rejects an AppContainer process whose explicit environment
/// block has no `LOCALAPPDATA` variable with `ERROR_ENVVAR_NOT_FOUND` (203).
/// The probe accepted a non-existent path and an empty value, so the variable
/// only has to be present.
fn environment_block(pairs: &[(&str, &str)]) -> Vec<u16> {
    let mut env = Vec::new();
    for (key, value) in pairs {
        env.extend(key.encode_utf16());
        env.push(b'=' as u16);
        env.extend(value.encode_utf16());
        env.push(0);
    }
    env.push(0);
    env
}

impl crate::native::Artifact {
    /// Launch with an explicit profile. Failure is an error, never a downgrade.
    pub fn launch(&self, options: &LaunchOptions) -> Result<IsolatedWorker, LaunchError> {
        IsolatedWorker::launch_with(&self.path, options)
    }

    pub fn isolated(&self) -> io::Result<IsolatedWorker> {
        self.launch(&LaunchOptions::app_container()).map_err(Into::into)
    }

    /// AppContainer launch with a hard job memory limit. Failure is an error.
    pub fn isolated_with_memory(&self, memory: usize) -> io::Result<IsolatedWorker> {
        self.launch(&LaunchOptions::app_container().with_memory(memory))
            .map_err(Into::into)
    }

    /// Trusted benchmark only. Not a sandbox for third-party code.
    pub fn low_integrity_probe(&self) -> io::Result<IsolatedWorker> {
        self.launch(&LaunchOptions::trusted_low_integrity())
            .map_err(Into::into)
    }

    /// Same low-integrity launch with a hard job memory limit.
    pub fn low_integrity_with_memory(&self, memory: usize) -> io::Result<IsolatedWorker> {
        self.launch(&LaunchOptions::trusted_low_integrity().with_memory(memory))
            .map_err(Into::into)
    }
}

/// Only jobs with one dedicated worker are bound to this control path.
pub(crate) struct Stop {
    job: OwnedHandle,
    error: std::sync::atomic::AtomicI32,
}
impl Stop {
    pub(crate) fn request(&self) {
        // SAFETY: a private duplicate of the original job handle, never a recycled PID.
        if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } == 0 {
            self.error.store(
                io::Error::last_os_error().raw_os_error().unwrap_or(-1),
                std::sync::atomic::Ordering::Release,
            );
        }
    }
}

impl IsolatedWorker {
    pub(crate) fn identify(&mut self, kernel: u64, revision: u64) {
        self.revision = Some((kernel, revision));
    }
    pub(crate) fn matches(&self, kernel: u64, revision: u64) -> bool {
        self.revision == Some((kernel, revision))
    }
    pub(crate) fn stop_handle(&self) -> io::Result<Stop> {
        Ok(Stop {
            job: self.job()?.handle.try_clone()?,
            error: 0.into(),
        })
    }
    /// Poll with zero timeout on the kernel thread. Wait off-thread for confirmation.
    pub fn exited(&self, timeout_ms: u32) -> io::Result<bool> {
        // SAFETY: process handle is owned for the duration of this call.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), timeout_ms) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }
}
impl crate::Kernel {
    pub fn termination_error(&self, h: crate::Handle) -> Option<i32> {
        let code = self
            .lookup(h)?
            .stop
            .as_ref()?
            .error
            .load(std::sync::atomic::Ordering::Acquire);
        (code != 0).then_some(code)
    }
}
