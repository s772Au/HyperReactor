//! Background build of trusted standalone programs. No shell, package manager or kernel locks.
use std::{
    io,
    path::{Path, PathBuf},
    process::Command,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Rust,
    Cpp,
}

impl Language {
    /// The only names [`Language::from_name`] accepts.
    pub fn name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Cpp => "cpp",
        }
    }

    /// Whitelist lookup. Anything else is not a deployable language.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "rust" => Some(Self::Rust),
            "cpp" => Some(Self::Cpp),
            _ => None,
        }
    }

    /// File name of a single-file submission.
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Rust => "main.rs",
            Self::Cpp => "main.cpp",
        }
    }
}

pub struct Artifact {
    pub path: PathBuf,
    pub elapsed: Duration,
}

/// Compiler program and its fixed arguments.
fn toolchain(language: Language) -> (&'static str, &'static [&'static str]) {
    match language {
        Language::Rust => {
            #[cfg(windows)]
            {
                (
                    "rustc",
                    &[
                        "--edition=2024",
                        "-C",
                        "opt-level=2",
                        "-C",
                        "panic=abort",
                        "-C",
                        "target-feature=+crt-static",
                    ],
                )
            }
            #[cfg(not(windows))]
            {
                ("rustc", &["--edition=2024", "-C", "opt-level=2"])
            }
        }
        Language::Cpp => ("clang++", &["-std=c++20", "-O2"]),
    }
}

/// Ordinary Win32 form of a path that `fs::canonicalize` returned in Windows'
/// extended-length form. Compiler children and the GNU tools they invoke
/// receive this form instead of `\\?\...`; only a canonical drive path
/// (`\\?\C:\...`) or UNC path (`\\?\UNC\server\share\...`) is converted.
/// Other verbatim forms (device or volume paths) and every non-verbatim path
/// are returned unchanged.
fn plain_win32_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let Some(text) = path.to_str() else {
            return path.to_path_buf();
        };
        let Some(rest) = text.strip_prefix(r"\\?\") else {
            return path.to_path_buf();
        };
        if let Some(unc) = rest.strip_prefix(r"UNC\") {
            let Some((server, tail)) = unc.split_once('\\') else {
                return path.to_path_buf();
            };
            if server.is_empty() || tail.is_empty() || tail.starts_with('\\') {
                return path.to_path_buf();
            }
            return PathBuf::from(format!(r"\\{unc}"));
        }
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            return PathBuf::from(rest);
        }
        path.to_path_buf()
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

fn command(language: Language, source: &Path, output: &Path, temp: &Path) -> Command {
    let (program, args) = toolchain(language);
    let source = plain_win32_path(source);
    let output = plain_win32_path(output);
    let temp = plain_win32_path(temp);
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .env("TMPDIR", &temp)
        .arg(&source)
        .arg("-o")
        .arg(&output);
    cmd
}

/// Only compile trusted source in a host-owned staging directory. No sandbox is provided.
pub fn compile_async(
    language: Language,
    source: &Path,
    staging: &Path,
) -> io::Result<JoinHandle<io::Result<Artifact>>> {
    let src = source.to_owned();
    let staging = staging.to_owned();
    thread::Builder::new()
        .name("native-build".into())
        .spawn(move || {
            let start = Instant::now();
            let source = src.canonicalize()?;
            std::fs::create_dir(&staging)?;
            let path = staging
                .canonicalize()?
                .join(format!("worker{}", std::env::consts::EXE_SUFFIX));
            let temp = std::path::absolute(&staging)?;
            let out = command(language, &source, &path, &temp).output()?;
            if !out.status.success() {
                return Err(io::Error::other(
                    String::from_utf8_lossy(&out.stderr).into_owned(),
                ));
            }
            Ok(Artifact {
                path,
                elapsed: start.elapsed(),
            })
        })
}

/// Resource ceiling for one compiler invocation.
#[derive(Clone, Copy, Debug)]
pub struct CompileLimits {
    /// Wall-clock budget for the whole invocation, including process creation.
    pub timeout: Duration,
    /// Total user plus kernel CPU time of the compiler job and its children.
    pub cpu_time: Duration,
    /// Committed memory ceiling of the compiler job.
    pub memory_bytes: usize,
    /// Maximum total size of the staging directory, including compiler temporaries.
    pub output_bytes: u64,
}

impl Default for CompileLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(120),
            cpu_time: Duration::from_secs(120),
            memory_bytes: 2 << 30,
            output_bytes: 256 << 20,
        }
    }
}

#[derive(Debug)]
pub enum CompileError {
    /// The toolchain could not be started.
    Spawn(io::Error),
    /// Any other file or job object failure.
    Io(io::Error),
    /// The compiler exited with a failure status.
    Failed { code: Option<i32>, stderr: String },
    /// The wall-clock budget was exhausted and the job was terminated.
    Timeout,
    /// The CPU budget was exhausted and the job was terminated.
    CpuExceeded,
    /// The staging directory grew past its quota and the job was terminated.
    OutputExceeded { bytes: u64 },
    /// The caller asked for cancellation and the job was terminated.
    Cancelled,
    /// The compiler reported success but produced no executable.
    MissingArtifact,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "compiler could not be started: {e}"),
            Self::Io(e) => write!(f, "compile I/O failure: {e}"),
            Self::Failed { code, stderr } => {
                write!(f, "compiler failed with status {code:?}: {}", stderr.trim())
            }
            Self::Timeout => write!(f, "compile timed out"),
            Self::CpuExceeded => write!(f, "compile exceeded its CPU time limit"),
            Self::OutputExceeded { bytes } => {
                write!(
                    f,
                    "compile output directory exceeded its quota ({bytes} bytes)"
                )
            }
            Self::Cancelled => write!(f, "compile cancelled"),
            Self::MissingArtifact => write!(f, "compiler produced no executable"),
        }
    }
}

impl std::error::Error for CompileError {}

impl From<io::Error> for CompileError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

#[cfg(windows)]
impl From<crate::isolation::LaunchError> for CompileError {
    fn from(e: crate::isolation::LaunchError) -> Self {
        Self::Io(io::Error::from(e))
    }
}

/// Total size of regular files below `dir`. Unreadable entries count as zero.
pub fn dir_size(dir: &Path) -> u64 {
    fn walk(dir: &Path, total: &mut u64) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                walk(&entry.path(), total);
            } else {
                *total = total.saturating_add(meta.len());
            }
        }
    }
    let mut total = 0;
    walk(dir, &mut total);
    total
}

/// Captured compiler output is truncated to this many bytes per stream.
const DIAGNOSTIC_CAP: usize = 64 * 1024;
/// CPU time and directory size are sampled at this interval while compiling.
const USAGE_POLL: Duration = Duration::from_millis(100);

fn drain<R: io::Read + Send + 'static>(reader: Option<R>) -> io::Result<JoinHandle<Vec<u8>>> {
    thread::Builder::new()
        .name("native-drain".into())
        .spawn(move || {
            let mut kept = Vec::new();
            let Some(mut reader) = reader else {
                return kept;
            };
            let mut chunk = [0u8; 4096];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let take = DIAGNOSTIC_CAP.saturating_sub(kept.len()).min(n);
                kept.extend_from_slice(&chunk[..take]);
            }
            kept
        })
}

/// Compile trusted source under a job object. Blocking: call it on a build
/// thread, never on the kernel thread. The compiler is created suspended,
/// assigned to the job and only then resumed, so it and every child it spawns
/// are covered by the limits. Every exit path empties the job before
/// returning, so no compiler child outlives this call.
#[cfg(windows)]
pub fn compile_constrained(
    language: Language,
    source: &Path,
    staging: &Path,
    limits: &CompileLimits,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<Artifact, CompileError> {
    win::compile_with(win::spawn, language, source, staging, limits, cancelled)
}

/// Compile source under a restricted token at low integrity. Blocking: call it
/// on a build thread, never on the kernel thread.
///
/// Compared with [`compile_constrained`] the compiler gets no privilege, a low
/// mandatory integrity level, a minimal environment (the host environment,
/// which may hold credentials, is not passed on), the staging directory as its
/// working directory and the full path of the toolchain program.
///
/// This is not a read boundary. The token keeps the user's identity, so a
/// source file can still make the compiler open any file the user can open
/// (`include_str!`, `#include`). Restricting SIDs, which would take that away,
/// do not start a process on this host.
#[cfg(windows)]
pub fn compile_confined(
    language: Language,
    source: &Path,
    staging: &Path,
    limits: &CompileLimits,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<Artifact, CompileError> {
    win::compile_with(
        win::spawn_confined,
        language,
        source,
        staging,
        limits,
        cancelled,
    )
}

/// Label a host-owned disposable managed build directory for the Low-IL
/// confined compiler. Windows mandatory no-write-up otherwise denies the
/// compiler writes inside the ordinary Medium-integrity TEMP/root. Only this
/// directory inherits the Low label; its parent, deployment root and TEMP are
/// deliberately not modified.
#[cfg(windows)]
pub(crate) fn label_low_mandatory(path: &Path) -> io::Result<()> {
    win::label_low_mandatory(path)
}
#[cfg(not(windows))]
pub(crate) fn label_low_mandatory(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Create the staging directory if needed and return it with the artifact path.
#[cfg(windows)]
fn prepare_staging(staging: &Path) -> io::Result<(PathBuf, PathBuf)> {
    // Label only a directory this call actually created. A caller-supplied
    // existing directory (AlreadyExists), including its contents and parent,
    // must never be relabeled. Such a directory may fail closed if it does not
    // already permit the Low-IL compiler to write; the caller owns its access.
    let created = match std::fs::create_dir(staging) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };
    let staging = staging.canonicalize()?;
    if created {
        label_low_mandatory(&staging)?;
    }
    let path = staging.join(format!("worker{}", std::env::consts::EXE_SUFFIX));
    Ok((staging, path))
}

/// Watch one compiler process until it exits or breaks a limit.
#[cfg(windows)]
#[expect(
    clippy::too_many_arguments,
    reason = "the supervision inputs are independent handles and paths"
)]
fn supervise(
    start: Instant,
    process: std::os::windows::io::OwnedHandle,
    stdout: io::PipeReader,
    stderr: io::PipeReader,
    staging: &Path,
    path: &Path,
    limits: &CompileLimits,
    cancelled: &std::sync::atomic::AtomicBool,
    job: &crate::isolation::Job,
) -> Result<Artifact, CompileError> {
    use std::sync::atomic::Ordering;
    use win::exited;
    let (out, err) = match (drain(Some(stdout)), drain(Some(stderr))) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(e), _) | (_, Err(e)) => {
            let _ = job.terminate(1);
            return Err(CompileError::Io(e));
        }
    };
    let mut outcome = None;
    let mut code = None;
    let mut next_usage_check = Instant::now() + USAGE_POLL;
    loop {
        if cancelled.load(Ordering::Acquire) {
            outcome = Some(CompileError::Cancelled);
            break;
        }
        // An exit that is already visible wins over every limit: a compiler
        // that finished at the deadline is not reported as timed out.
        if let Some(c) = exited(&process) {
            code = Some(c);
            break;
        }
        if start.elapsed() > limits.timeout {
            outcome = Some(CompileError::Timeout);
            break;
        }
        if Instant::now() >= next_usage_check {
            next_usage_check = Instant::now() + USAGE_POLL;
            if job.cpu_time().is_ok_and(|t| t > limits.cpu_time) {
                outcome = Some(CompileError::CpuExceeded);
                break;
            } else {
                let bytes = dir_size(&staging);
                if bytes > limits.output_bytes {
                    outcome = Some(CompileError::OutputExceeded { bytes });
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    if outcome.is_some() {
        let _ = job.terminate(1);
    } else {
        // A child the compiler left behind would hold the pipes and the files.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && job.active_processes().unwrap_or(0) != 0 {
            thread::sleep(Duration::from_millis(10));
        }
        if job.active_processes().unwrap_or(0) != 0 {
            let _ = job.terminate(1);
        }
    }
    // The pipes reach end of file once the job is empty.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && job.active_processes().unwrap_or(0) != 0 {
        thread::sleep(Duration::from_millis(10));
    }
    let _ = out.join();
    let stderr = err.join().unwrap_or_default();
    if let Some(e) = outcome {
        return Err(e);
    }
    let bytes = dir_size(&staging);
    if bytes > limits.output_bytes {
        return Err(CompileError::OutputExceeded { bytes });
    }
    let Some(code) = code else {
        return Err(CompileError::Io(io::Error::other(
            "compiler status unavailable",
        )));
    };
    if code != 0 {
        return Err(CompileError::Failed {
            code: Some(code as i32),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        });
    }
    if !path.is_file() {
        return Err(CompileError::MissingArtifact);
    }
    Ok(Artifact {
        path: path.to_path_buf(),
        elapsed: start.elapsed(),
    })
}

#[cfg(windows)]
mod win {
    use super::{CompileError, Language, plain_win32_path, toolchain};
    use crate::isolation::{Attributes, Job};
    use std::{
        ffi::OsStr,
        io,
        mem::{size_of, size_of_val},
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::{Path, PathBuf},
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        System::Threading::*,
    };

    /// The compiler process and the parent's ends of its output pipes.
    pub(super) struct Compiler {
        pub(super) process: OwnedHandle,
        pub(super) stdout: io::PipeReader,
        pub(super) stderr: io::PipeReader,
    }

    fn check(b: i32) -> io::Result<()> {
        if b == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain([0]).collect()
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    /// A UTF-16 path for a child-process parameter, without the extended-length
    /// prefix `canonicalize` adds on Windows.
    fn plain_wide_path(path: &Path) -> Vec<u16> {
        wide_path(&plain_win32_path(path))
    }

    /// A restricted host may inherit the required label without permission
    /// to rewrite it. Accept only the complete label, including propagation
    /// to both files and directories. Unknown forms take the normal set path.
    pub(super) fn has_build_label(path: &Path) -> bool {
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let mut text = null_mut();
        let mut len = 0;
        // SAFETY: the path is terminated. Both outputs are LocalAlloc buffers.
        // The successful conversion supplies the UTF-16 allocation length,
        // including its terminator. No reference survives LocalFree.
        unsafe {
            if GetNamedSecurityInfoW(
                wide_path(path).as_ptr(), SE_FILE_OBJECT, LABEL_SECURITY_INFORMATION,
                null_mut(), null_mut(), null_mut(), null_mut(), &mut sd,
            ) != 0 {
                return false;
            }
            let converted = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd, SDDL_REVISION_1, LABEL_SECURITY_INFORMATION, &mut text, &mut len,
            );
            LocalFree(sd);
            if converted == 0 || text.is_null() {
                return false;
            }
            let value = String::from_utf16_lossy(std::slice::from_raw_parts(text, len as usize));
            LocalFree(text.cast());
            let label = value.trim_end_matches('\0');
            let ace = label.strip_prefix("S:AI").or_else(|| label.strip_prefix("S:"));
            matches!(ace, Some(
                "(ML;OICI;NW;;;LW)" | "(ML;OICIID;NW;;;LW)"
                | "(ML;OICI;NW;;;S-1-16-4096)" | "(ML;OICIID;NW;;;S-1-16-4096)"
            ))
        }
    }

    /// Mark one host-owned disposable build directory with an inheritable Low
    /// mandatory label. Only this directory (and objects created inside it) is
    /// relaxed for the Low-IL confined compiler; parent/root/TEMP are untouched.
    pub(super) fn label_low_mandatory(path: &Path) -> io::Result<()> {
        if has_build_label(path) {
            return Ok(());
        }
        let target = wide_path(path);
        let sddl = wide("S:(ML;OICI;NW;;;LW)");
        // SAFETY: every pointer is valid for the duration of the call. The
        // converted security descriptor owns its SACL and is freed after
        // SetNamedSecurityInfoW has made its own copy.
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            if sd.is_null() {
                return Err(io::Error::other(
                    "mandatory label SDDL produced no descriptor",
                ));
            }
            let mut present: i32 = 0;
            let mut defaulted: i32 = 0;
            let mut sacl: *mut ACL = null_mut();
            let got = GetSecurityDescriptorSacl(sd, &mut present, &mut sacl, &mut defaulted);
            let result = if got == 0 {
                Err(io::Error::last_os_error())
            } else if present == 0 || sacl.is_null() {
                Err(io::Error::other("mandatory label SDDL produced no SACL"))
            } else {
                let code = SetNamedSecurityInfoW(
                    target.as_ptr(),
                    SE_FILE_OBJECT,
                    LABEL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    null(),
                    sacl,
                );
                if code == 0 {
                    Ok(())
                } else {
                    let error = io::Error::from_raw_os_error(code as i32);
                    Err(io::Error::new(
                        error.kind(),
                        format!("set Low mandatory label on {}: {error}", path.display()),
                    ))
                }
            };
            LocalFree(sd);
            result
        }
    }

    /// One command-line argument, quoted the way `std::process::Command` does.
    fn quote(arg: &OsStr) -> Vec<u16> {
        let wide: Vec<u16> = arg.encode_wide().collect();
        let special = |c: u16| c == b' ' as u16 || c == b'\t' as u16 || c == b'"' as u16;
        if !wide.is_empty() && !wide.iter().copied().any(special) {
            return wide;
        }
        let mut out = vec![b'"' as u16];
        let mut slashes = 0;
        for c in wide {
            if c == b'\\' as u16 {
                slashes += 1;
                continue;
            }
            let extra = if c == b'"' as u16 { 1 } else { 0 };
            out.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2 + extra));
            slashes = 0;
            out.push(c);
        }
        out.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
        out.push(b'"' as u16);
        out
    }

    /// Append one `KEY=value` environment entry, including its terminating NUL.
    fn push_env(block: &mut Vec<u16>, key: &str, value: &OsStr) {
        block.extend(key.encode_utf16());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }

    /// The parent's environment with the temporary directories moved into
    /// the staging directory, as a UTF-16 environment block.
    fn environment(temp: &Path) -> Vec<u16> {
        let temp = plain_win32_path(temp);
        let mut block = Vec::new();
        for (key, value) in std::env::vars_os() {
            let Some(key) = key.to_str() else {
                continue;
            };
            if key.is_empty()
                || key.starts_with('=')
                || ["TEMP", "TMP", "TMPDIR"]
                    .iter()
                    .any(|name| key.eq_ignore_ascii_case(name))
            {
                continue;
            }
            push_env(&mut block, key, value.as_os_str());
        }
        for name in ["TEMP", "TMP", "TMPDIR"] {
            push_env(&mut block, name, temp.as_os_str());
        }
        block.push(0);
        block
    }

    /// A minimal environment for a confined compiler: the toolchain search
    /// path, the system directories and the staging directory as temporary
    /// space. Nothing else from the host environment is passed on.
    fn isolated_environment(temp: &Path) -> Vec<u16> {
        let temp = plain_win32_path(temp);
        const KEEP: [&str; 13] = [
            "SystemRoot",
            "windir",
            "SystemDrive",
            "PATH",
            "PATHEXT",
            "ProgramData",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "CommonProgramFiles",
            "CommonProgramFiles(x86)",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
            "OS",
        ];
        let mut block = Vec::new();
        for (key, value) in std::env::vars_os() {
            let Some(key) = key.to_str() else {
                continue;
            };
            if !KEEP.iter().any(|name| key.eq_ignore_ascii_case(name)) {
                continue;
            }
            push_env(&mut block, key, value.as_os_str());
        }
        for name in ["TEMP", "TMP", "TMPDIR"] {
            push_env(&mut block, name, temp.as_os_str());
        }
        block.push(0);
        block
    }

    /// The full command line: program, fixed arguments, source and `-o output`.
    fn command_line(program: &OsStr, args: &[&str], source: &Path, output: &Path) -> Vec<u16> {
        let program = plain_win32_path(Path::new(program));
        let source = plain_win32_path(source);
        let output = plain_win32_path(output);
        let mut line = quote(program.as_os_str());
        line.push(b' ' as u16);
        for arg in args {
            line.extend(quote(OsStr::new(arg)));
            line.push(b' ' as u16);
        }
        line.extend(quote(source.as_os_str()));
        line.push(b' ' as u16);
        line.extend(quote(OsStr::new("-o")));
        line.push(b' ' as u16);
        line.extend(quote(output.as_os_str()));
        line.push(0);
        line
    }

    /// The full path of a toolchain program, looked up on the host `PATH`.
    fn resolve(program: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(format!("{program}{}", std::env::consts::EXE_SUFFIX)))
            .find(|candidate| candidate.is_file())
    }

    /// Compile via `spawn`: canonicalize source, prepare staging and job, then supervise.
    pub(super) fn compile_with(
        spawn: fn(Language, &Path, &Path, &Path, &Job) -> Result<Compiler, CompileError>,
        language: Language,
        source: &Path,
        staging: &Path,
        limits: &super::CompileLimits,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<super::Artifact, CompileError> {
        let start = super::Instant::now();
        let source = source.canonicalize()?;
        let (staging, path) = super::prepare_staging(staging)?;
        let job = Job::new(Some(limits.memory_bytes), false)?;
        let Compiler {
            process,
            stdout,
            stderr,
        } = spawn(language, &source, &path, &staging, &job)?;
        super::supervise(
            start, process, stdout, stderr, &staging, &path, limits, cancelled, &job,
        )
    }

    /// Create the compiler suspended, assign it to the job and only then let
    /// it run, so no compiler child starts outside the job's limits.
    pub(super) fn spawn(
        language: Language,
        source: &Path,
        output: &Path,
        temp: &Path,
        job: &Job,
    ) -> Result<Compiler, CompileError> {
        let (program, args) = toolchain(language);
        let mut line = command_line(OsStr::new(program), args, source, output);
        let mut env = environment(temp);
        // SAFETY: every pointer-backed value outlives the process creation call.
        unsafe { create(&mut line, &mut env, None, None, job, None) }
    }

    /// Create the compiler under a restricted token: low integrity and no
    /// privileges. The program is named by its full path so that no search
    /// order decides which binary runs, and the working directory is the
    /// staging directory.
    pub(super) fn spawn_confined(
        language: Language,
        source: &Path,
        output: &Path,
        temp: &Path,
        job: &Job,
    ) -> Result<Compiler, CompileError> {
        let (program, args) = toolchain(language);
        let program = resolve(program).ok_or_else(|| {
            CompileError::Spawn(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{program} is not on PATH"),
            ))
        })?;
        let mut line = command_line(program.as_os_str(), args, source, output);
        let mut env = isolated_environment(temp);
        // SAFETY: every handle and SID created here is owned by this function
        // and released before it returns.
        unsafe {
            let mut raw = null_mut();
            check(OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ASSIGN_PRIMARY,
                &mut raw,
            ))
            .map_err(CompileError::Io)?;
            let parent = OwnedHandle::from_raw_handle(raw);
            let mut token = null_mut();
            check(CreateRestrictedToken(
                parent.as_raw_handle(),
                DISABLE_MAX_PRIVILEGE,
                0,
                null(),
                0,
                null(),
                0,
                null(),
                &mut token,
            ))
            .map_err(CompileError::Io)?;
            let token = OwnedHandle::from_raw_handle(token);
            let mut label_sid: PSID = null_mut();
            check(ConvertStringSidToSidW(
                wide("S-1-16-4096").as_ptr(),
                &mut label_sid,
            ))
            .map_err(CompileError::Io)?;
            let label = TOKEN_MANDATORY_LABEL {
                Label: SID_AND_ATTRIBUTES {
                    Sid: label_sid,
                    Attributes: 0x20,
                },
            };
            let lowered = check(SetTokenInformation(
                token.as_raw_handle(),
                TokenIntegrityLevel,
                (&raw const label).cast(),
                size_of_val(&label) as u32 + GetLengthSid(label_sid),
            ));
            LocalFree(label_sid);
            lowered.map_err(CompileError::Io)?;
            create(
                &mut line,
                &mut env,
                Some(temp),
                Some(&program),
                job,
                Some(token.as_raw_handle()),
            )
        }
    }

    /// Create one compiler process, suspended, with a handle allow-list, and
    /// assign it to the job before it runs.
    unsafe fn create(
        line: &mut Vec<u16>,
        env: &mut Vec<u16>,
        cwd: Option<&Path>,
        application: Option<&Path>,
        job: &Job,
        token: Option<HANDLE>,
    ) -> Result<Compiler, CompileError> {
        let (stdout, out_write) = io::pipe().map_err(CompileError::Io)?;
        let (stderr, err_write) = io::pipe().map_err(CompileError::Io)?;
        let handles = [out_write.as_raw_handle(), err_write.as_raw_handle()];
        // SAFETY: every pointer-backed value outlives the process creation
        // call. The two returned handles are each transferred exactly once.
        unsafe {
            for h in handles {
                check(SetHandleInformation(
                    h,
                    HANDLE_FLAG_INHERIT,
                    HANDLE_FLAG_INHERIT,
                ))
                .map_err(CompileError::Io)?;
            }
            let mut bytes = 0;
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
            if bytes == 0 {
                return Err(CompileError::Io(io::Error::last_os_error()));
            }
            let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
            let ptr = storage.as_mut_ptr().cast();
            check(InitializeProcThreadAttributeList(ptr, 1, 0, &mut bytes))
                .map_err(CompileError::Io)?;
            let _attrs = Attributes(storage);
            check(UpdateProcThreadAttribute(
                ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(&handles),
                null_mut(),
                null(),
            ))
            .map_err(CompileError::Io)?;
            let start = STARTUPINFOEXW {
                lpAttributeList: ptr,
                StartupInfo: STARTUPINFOW {
                    cb: size_of::<STARTUPINFOEXW>() as u32,
                    dwFlags: STARTF_USESTDHANDLES,
                    hStdInput: null_mut(),
                    hStdOutput: handles[0],
                    hStdError: handles[1],
                    ..Default::default()
                },
            };
            let mut pi = PROCESS_INFORMATION::default();
            let application = application.map(plain_wide_path);
            let cwd = cwd.map(plain_wide_path);
            let app = application.as_ref().map_or(null(), |p| p.as_ptr());
            let dir = cwd.as_ref().map_or(null(), |p| p.as_ptr());
            let flags = EXTENDED_STARTUPINFO_PRESENT
                | CREATE_SUSPENDED
                | CREATE_NO_WINDOW
                | CREATE_UNICODE_ENVIRONMENT;
            let created = match token {
                None => check(CreateProcessW(
                    app,
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    flags,
                    env.as_ptr().cast(),
                    dir,
                    &start.StartupInfo,
                    &mut pi,
                )),
                Some(token) => check(CreateProcessAsUserW(
                    token,
                    app,
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    flags,
                    env.as_ptr().cast(),
                    dir,
                    &start.StartupInfo,
                    &mut pi,
                )),
            };
            created.map_err(CompileError::Spawn)?;
            let process = OwnedHandle::from_raw_handle(pi.hProcess);
            let thread = OwnedHandle::from_raw_handle(pi.hThread);
            let assigned = job.assign(process.as_raw_handle());
            let resumed = assigned.is_ok() && ResumeThread(thread.as_raw_handle()) != u32::MAX;
            if !resumed {
                TerminateProcess(process.as_raw_handle(), 1);
                return Err(CompileError::Io(
                    assigned.err().unwrap_or_else(io::Error::last_os_error),
                ));
            }
            // Only the child keeps the write ends; the parent must see EOF.
            drop(out_write);
            drop(err_write);
            Ok(Compiler {
                process,
                stdout,
                stderr,
            })
        }
    }

    /// Exit code once the process has terminated, `None` while it runs.
    pub(super) fn exited(process: &OwnedHandle) -> Option<u32> {
        // SAFETY: the handle is owned by the caller for the duration of the call.
        unsafe {
            if WaitForSingleObject(process.as_raw_handle(), 0) != WAIT_OBJECT_0 {
                return None;
            }
            let mut code = 0;
            (GetExitCodeProcess(process.as_raw_handle(), &mut code) != 0).then_some(code)
        }
    }

    #[cfg(test)]
    mod boundary_tests {
        use super::{command_line, environment, isolated_environment, plain_wide_path};
        use std::{ffi::OsStr, path::Path};

        fn text(line: &[u16]) -> String {
            let end = line.iter().position(|c| *c == 0).unwrap_or(line.len());
            String::from_utf16_lossy(&line[..end])
        }

        fn entries(block: &[u16]) -> Vec<(String, String)> {
            let mut out = Vec::new();
            let mut start = 0;
            while let Some(end) = block[start..].iter().position(|c| *c == 0) {
                if end == 0 {
                    break;
                }
                let entry = String::from_utf16_lossy(&block[start..start + end]);
                if let Some((key, value)) = entry.split_once('=') {
                    out.push((key.to_owned(), value.to_owned()));
                }
                start += end + 1;
            }
            out
        }

        #[test]
        fn compiler_command_line_uses_plain_program_source_and_output() {
            let staging = Path::new(r"\\?\C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000");
            let line = command_line(
                OsStr::new(r"\\?\C:\Tools\rustc.exe"),
                &["--edition=2024"],
                &staging.join("main.rs"),
                &staging.join("worker.exe"),
            );
            assert_eq!(
                text(&line),
                r"C:\Tools\rustc.exe --edition=2024 C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000\main.rs -o C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000\worker.exe"
            );
        }

        #[test]
        fn child_process_application_and_cwd_parameters_are_plain() {
            let encoded = plain_wide_path(Path::new(r"\\?\C:\Program Files\rustc.exe"));
            assert_eq!(
                String::from_utf16(&encoded[..encoded.len() - 1]).unwrap(),
                r"C:\Program Files\rustc.exe"
            );
        }

        #[test]
        fn compiler_environment_temp_variables_use_the_plain_staging_path() {
            let staging = Path::new(r"\\?\C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000");
            let plain = r"C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000";
            for block in [environment(staging), isolated_environment(staging)] {
                let env = entries(&block);
                for name in ["TEMP", "TMP", "TMPDIR"] {
                    let value = env
                        .iter()
                        .find(|(key, _)| key.as_str() == name)
                        .map(|(_, value)| value.as_str());
                    assert_eq!(value, Some(plain), "{name}");
                }
                for (key, value) in &env {
                    if ["TEMP", "TMP", "TMPDIR"].contains(&key.as_str()) {
                        assert!(!value.contains(r"\\?\"), "{key}={value}");
                    }
                }
            }
        }
    }
}

/// SHA-256 (FIPS 180-4). Self-contained so artifact hashes need no dependency.
pub struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffered: usize,
    length: u64,
}

const ROUND: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0; 64],
            buffered: 0,
            length: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ROUND[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        if self.buffered > 0 {
            let take = (64 - self.buffered).min(data.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&data[..take]);
            self.buffered += take;
            data = &data[take..];
            if self.buffered < 64 {
                return;
            }
            Self::compress(&mut self.state, &self.buffer);
            self.buffered = 0;
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let block: &[u8; 64] = chunk.try_into().expect("64-byte chunk");
            Self::compress(&mut self.state, block);
        }
        let rest = chunks.remainder();
        self.buffer[..rest.len()].copy_from_slice(rest);
        self.buffered = rest.len();
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bits = self.length.wrapping_mul(8).to_be_bytes();
        let mut tail = [0u8; 128];
        tail[..self.buffered].copy_from_slice(&self.buffer[..self.buffered]);
        tail[self.buffered] = 0x80;
        let total = if self.buffered < 56 { 64 } else { 128 };
        tail[total - 8..total].copy_from_slice(&bits);
        for chunk in tail[..total].chunks_exact(64) {
            let block: &[u8; 64] = chunk.try_into().expect("64-byte chunk");
            Self::compress(&mut self.state, block);
        }
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize()
}

pub fn sha256_file(path: &Path) -> io::Result<[u8; 32]> {
    use io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hasher.update(&chunk[..n]);
    }
    Ok(hasher.finalize())
}

pub fn hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// A worker sends a single ready line before accepting messages. Host I/O must
/// stay off the kernel thread. Only use this adapter for trusted, cooperative binaries.
pub struct ReadyWorker {
    pub child: std::process::Child,
    pub input: std::process::ChildStdin,
    pub output: io::BufReader<std::process::ChildStdout>,
    pub startup: Duration,
}

impl Artifact {
    pub fn start_async(&self) -> io::Result<JoinHandle<io::Result<ReadyWorker>>> {
        use std::{io::BufRead, process::Stdio};
        let path = self.path.clone();
        thread::Builder::new()
            .name("native-start".into())
            .spawn(move || {
                let start = Instant::now();
                let mut child = Command::new(path)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()?;
                let input = child.stdin.take().expect("piped stdin");
                let mut output = io::BufReader::new(child.stdout.take().expect("piped stdout"));
                let mut ready = String::new();
                if output.read_line(&mut ready).is_err() || ready.trim() != "ready" {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::other("worker did not announce readiness"));
                }
                Ok(ReadyWorker {
                    child,
                    input,
                    output,
                    startup: start.elapsed(),
                })
            })
    }
}

#[cfg(all(test, windows))]
mod low_label_tests {
    use super::label_low_mandatory;
    use std::{
        path::Path,
        process::Command,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn labels(path: &Path) -> String {
        let out = Command::new("icacls")
            .arg(path)
            .output()
            .expect("icacls available on Windows");
        assert!(out.status.success(), "icacls failed for {path:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn low_label_on_fresh_build_dir_is_inherited_by_children_only() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("hrt-low-label-{}-{nanos}", std::process::id()));
        let staging = base.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let base_before = labels(&base);
        label_low_mandatory(&staging).unwrap();
        assert!(super::win::has_build_label(&staging));
        let marked = labels(&staging);
        assert!(
            marked.contains("Low Mandatory Level"),
            "staging label: {marked}"
        );
        let child = staging.join("child.tmp");
        std::fs::write(&child, b"reviewed build input").unwrap();
        let sub = staging.join("subdir");
        std::fs::create_dir(&sub).unwrap();
        assert!(super::win::has_build_label(&sub));
        assert!(!super::win::has_build_label(&child));
        for path in [&child, &sub] {
            let text = labels(path);
            assert!(
                text.contains("Low Mandatory Level"),
                "{path:?} did not inherit Low: {text}"
            );
        }
        assert_eq!(labels(&base), base_before, "parent must not be relabeled");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn existing_caller_build_dir_is_never_relabelled_by_prepare_or_public_compile() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "hrt-existing-scope-{}-{nanos}",
            std::process::id()
        ));
        let existing = base.join("existing");
        std::fs::create_dir_all(&existing).unwrap();
        let marker = existing.join("marker.txt");
        std::fs::write(&marker, b"caller-owned").unwrap();
        let child = existing.join("child.tmp");
        std::fs::write(&child, b"existing child").unwrap();
        let source = existing.join("main.rs");
        std::fs::write(&source, "fn main() {}\n").unwrap();
        let base_before = labels(&base);
        let dir_before = labels(&existing);
        let marker_before = labels(&marker);
        let child_before = labels(&child);
        // prepare_staging sees AlreadyExists: it must not relabel the caller's
        // directory or its existing contents. Returning paths is fine; later
        // compilation under the low-IL token may fail closed.
        let _ = super::prepare_staging(&existing);
        assert_eq!(labels(&existing), dir_before, "prepare_staging relabeled existing dir");
        assert_eq!(labels(&marker), marker_before, "prepare_staging changed marker label");
        assert_eq!(labels(&base), base_before, "prepare_staging changed parent label");
        // Public compile_confined on the same existing caller directory: either
        // proceeds with the caller's existing access or fails closed, but never
        // lowers labels of the directory, its marker/child, or its parent.
        let limits = super::CompileLimits {
            timeout: std::time::Duration::from_secs(10),
            ..Default::default()
        };
        let _outcome = super::compile_confined(
            super::Language::Rust,
            &source,
            &existing,
            &limits,
            &std::sync::atomic::AtomicBool::new(false),
        );
        assert_eq!(labels(&existing), dir_before, "compile_confined relabeled existing dir");
        assert_eq!(labels(&marker), marker_before, "compile_confined changed marker label");
        assert_eq!(labels(&child), child_before, "compile_confined changed child label");
        assert_eq!(labels(&base), base_before, "compile_confined changed parent label");
        assert_eq!(std::fs::read(&marker).unwrap(), b"caller-owned");
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(all(test, windows))]
mod compiler_path_tests {
    use super::{Language, command, plain_win32_path};
    use std::path::{Path, PathBuf};

    fn plain(text: &str) -> PathBuf {
        plain_win32_path(Path::new(text))
    }

    #[test]
    fn canonical_drive_paths_lose_only_the_extended_prefix() {
        assert_eq!(
            plain(r"\\?\C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000\main.rs"),
            PathBuf::from(r"C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000\main.rs")
        );
        assert_eq!(
            plain(r"\\?\c:\build\worker.exe"),
            PathBuf::from(r"c:\build\worker.exe")
        );
        assert_eq!(plain(r"\\?\C:\"), PathBuf::from(r"C:\"));
        assert_eq!(
            plain(r"\\?\C:\Users\测试\main.rs"),
            PathBuf::from(r"C:\Users\测试\main.rs")
        );
    }

    #[test]
    fn canonical_unc_paths_keep_server_and_share() {
        assert_eq!(
            plain(r"\\?\UNC\server\share\dir\main.rs"),
            PathBuf::from(r"\\server\share\dir\main.rs")
        );
        assert_eq!(
            plain(r"\\?\UNC\server\share"),
            PathBuf::from(r"\\server\share")
        );
        assert_eq!(
            plain(r"\\?\UNC\server\share\"),
            PathBuf::from(r"\\server\share\")
        );
    }

    #[test]
    fn non_verbatim_and_other_extended_forms_are_unchanged() {
        for text in [
            r"C:\Users\runner\main.rs",
            r"\\server\share\main.rs",
            r"\\.\C:\projection\main.rs",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\main.rs",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\main.rs",
            r"relative\main.rs",
            r"\rooted\main.rs",
            "",
        ] {
            assert_eq!(plain(text), PathBuf::from(text), "{text:?} changed");
        }
    }

    #[test]
    fn ambiguous_or_incomplete_extended_forms_are_unchanged() {
        for text in [
            r"\\?\C:",
            r"\\?\C:relative\main.rs",
            r"\\?\C:/relative/main.rs",
            r"\\?\1:\main.rs",
            r"\\?\CC:\main.rs",
            r"\\?\",
            r"\\?\unc\server\share\main.rs",
            r"\\?\UNC\",
            r"\\?\UNC\server",
            r"\\?\UNC\server\",
            r"\\?\UNC\server\\main.rs",
            r"\\?\UNC\\share\main.rs",
            r"//?/C:/main.rs",
        ] {
            assert_eq!(plain(text), PathBuf::from(text), "{text:?} changed");
        }
    }

    #[test]
    fn async_compile_command_uses_plain_source_output_and_temp() {
        let staging = r"\\?\C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000";
        let plain_staging = r"C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000";
        let source = Path::new(staging).join("main.rs");
        let output = Path::new(staging).join("worker.exe");
        let cmd = command(Language::Rust, &source, &output, Path::new(staging));
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let expected_source = format!(r"{plain_staging}\main.rs");
        let expected_output = format!(r"{plain_staging}\worker.exe");
        assert!(args.iter().any(|arg| arg == &expected_source), "{args:?}");
        assert!(args.iter().any(|arg| arg == &expected_output), "{args:?}");
        assert!(args.iter().all(|arg| !arg.contains(r"\\?\")), "{args:?}");
        let env: Vec<(String, String)> = cmd
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        for name in ["TEMP", "TMP", "TMPDIR"] {
            let value = env
                .iter()
                .find(|(key, _)| key.as_str() == name)
                .map(|(_, value)| value.as_str());
            assert_eq!(value, Some(plain_staging), "{name}");
        }
    }
}
