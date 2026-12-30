//! Host-initiated deployment of reviewed, standalone source. The *compiler* is
//! not sandboxed. A model must not be able to select the host policy or paths.
//!
//! Two entry points share the same launch path:
//!
//! * [`prepare_trusted`] is the original one-shot path. The host names a source
//!   it has reviewed, a fresh directory and a runtime, and a background thread
//!   returns a prepared worker.
//! * [`Deployer`] owns a whole deployment: validated submissions, constrained
//!   builds, hashed artifacts, asynchronous readiness, atomic switch and
//!   rollback, retention, crash recovery, a per-call watchdog and quotas.
//!
//! Untrusted source is rejected. No isolation scheme for unreviewed code has
//! been verified on this host. The confined compiler still has user read access, so
//! there is deliberately no path that accepts it.
use crate::{
    Decision, Kernel, Turn,
    host::round::ManagedInputEvidence,
    isolation::IsolatedWorker,
    native::{
        Artifact, CompileError, CompileLimits, Language, compile_confined, hex, sha256_file,
    },
    programs::Limits,
};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, BufRead, Read, Write},
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{
            Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, channel, sync_channel,
        },
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;

#[derive(Clone, Copy, Debug)]
pub enum Runtime {
    AppContainer,
    TrustedLowIntegrity,
}
pub struct Submission {
    pub language: Language,
    pub source: String,
    pub requested: Limits,
}
pub struct Prepared {
    worker: IsolatedWorker,
    limits: Limits,
    pub compile: Duration,
    pub launch: Duration,
}
impl Prepared {
    pub fn activate(mut self, k: &mut Kernel, revision: u64) -> io::Result<IsolatedWorker> {
        if !k.install_program(revision, self.limits) {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        self.worker.identify(k.id, revision);
        Ok(self.worker)
    }
}

/// Consume the worker's ready line. Host I/O only; never call it on the kernel thread.
fn read_ready(
    worker: &mut IsolatedWorker,
    timeout: Duration,
    cancelled: Option<&AtomicBool>,
) -> io::Result<()> {
    let start = Instant::now();
    let mut line = Vec::new();
    loop {
        if cancelled.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if start.elapsed() > timeout {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut available = 0;
        // SAFETY: pipe and count remain valid until PeekNamedPipe returns.
        if unsafe {
            PeekNamedPipe(
                worker.output.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if available == 0 {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        let mut b = [0u8];
        worker.output.read_exact(&mut b)?;
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
        if line.len() > 6 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    if line != b"ready" && line != b"ready\r" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

/// The host must select a fresh workspace, authorize the source and own the ceiling.
pub fn prepare_trusted(
    sub: Submission,
    ceiling: Limits,
    runtime: Runtime,
    dir: &Path,
) -> io::Result<JoinHandle<io::Result<Prepared>>> {
    if !ceiling.rights.contains(sub.requested.rights)
        || sub.requested.concurrency > ceiling.concurrency
        || sub.requested.pending_per_trigger > ceiling.pending_per_trigger
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let dir = dir.to_owned();
    thread::Builder::new()
        .name("managed-deploy".into())
        .spawn(move || {
            std::fs::create_dir(&dir)?;
            let file = dir.join(match sub.language {
                Language::Rust => "main.rs",
                Language::Cpp => "main.cpp",
            });
            std::fs::write(&file, sub.source)?;
            let artifact = compile_confined(
                sub.language,
                &file,
                &dir.join("build"),
                &CompileLimits::default(),
                &std::sync::atomic::AtomicBool::new(false),
            )
            .map_err(io::Error::other)?;
            let start = Instant::now();
            let mut worker = match runtime {
                Runtime::AppContainer => artifact.isolated()?,
                Runtime::TrustedLowIntegrity => artifact.low_integrity_probe()?,
            };
            read_ready(&mut worker, Duration::from_secs(20), None)?;
            Ok(Prepared {
                worker,
                limits: sub.requested,
                compile: artifact.elapsed,
                launch: start.elapsed(),
            })
        })
}

impl Kernel {
    /// Opt in only after dequeue, before sending this invocation to the worker.
    /// A shared revision cannot be force-terminated on behalf of one of its
    /// callers: every live Trigger bound to the revision must be this one.
    /// The source may be of any kind: a periodic or signal Trigger that owns
    /// the revision exclusively is still the only caller a termination can
    /// affect, and revoking its RUN cancels every invocation it has in flight.
    /// Once bound, later calls of that same live Trigger return
    /// `AlreadyExists` (the first binding owns the only stop handle); calls
    /// of a different Trigger or stale/revoked owner stay refused.
    pub fn bind_exclusive(&mut self, t: &crate::Turn, worker: &IsolatedWorker) -> io::Result<()> {
        let Some(id) = t.target().program_id() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let h = t.source();
        // The worker and the turn must be the ones this kernel may bind. A
        // revoked, cancelled or stale turn is refused before either branch
        // below can treat a binding as already done.
        if !worker.matches(self.id, id) || !self.can_execute(t) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let dedicated = self
            .programs
            .get(&id)
            .ok_or(io::ErrorKind::NotFound)?
            .dedicated;
        // A parked target change already passed admission. It installs when
        // the old turn drains, without another dedicated-program check.
        if self.slots.iter().enumerate().any(|(i, s)| {
            i != h.slot && (s.bound_to(id) || s.pending.as_ref().is_some_and(|(next, _)| {
                next.target.program.as_ref().is_some_and(|p| p.id == id)
            }))
        }) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if dedicated {
            // The revision already belongs to the Trigger that made the first
            // binding. Every later call of that same live slot is benign: the
            // first binding installed the only stop handle, so revoking RUN
            // still terminates this worker for all its calls. Recognise that
            // owner before the `stop.is_none()` test, which only describes a
            // binding that has not happened yet.
            let same_owner = self.lookup(h).is_some_and(|s| {
                s.stop.is_some() && s.bound_to(id) && s.rights.contains(crate::Rights::RUN)
            });
            if same_owner {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            // A different Trigger, another slot's binding, a re-registered
            // slot (its stop handle was cleared), a revoked RUN or a stale
            // handle cannot inherit or replace the dedicated instance.
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // First binding: this live Trigger must be the only caller of the
        // revision, it must still hold RUN and it must not have another stop
        // handle yet.
        let sole_caller = self.lookup(h).is_some_and(|s| {
            s.stop.is_none() && s.bound_to(id) && s.rights.contains(crate::Rights::RUN)
        });
        if !sole_caller {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let stop = worker.stop_handle()?;
        let p = self.programs.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        p.dedicated = true;
        self.slots[h.slot].stop = Some(std::sync::Arc::new(stop));
        Ok(())
    }
}

/// Who vouches for the submitted source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustLevel {
    /// Reviewed by the host operator.
    Trusted,
    /// Model output or any other unreviewed origin.
    Untrusted,
}

/// Why a submission was refused. Nothing is written to disk for a rejection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reject {
    /// Untrusted source is never accepted by this module.
    UntrustedSource,
    EmptySource,
    SourceTooLarge {
        bytes: usize,
        max: usize,
    },
    UnsupportedLanguage(String),
    /// The source would pull in a second file.
    NotSingleFile {
        line: usize,
        declaration: String,
    },
    /// The source declares an external crate, library or non-standard header.
    DependencyDeclaration {
        line: usize,
        declaration: String,
    },
    LimitsAboveCeiling,
    TooManyDeployments {
        limit: usize,
    },
    RevisionSpaceExhausted,
    Io(String),
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UntrustedSource => write!(
                f,
                "untrusted source rejected: isolated build and runtime isolation for unreviewed code are not verified on this host, and the compiler runs with host privileges"
            ),
            Self::EmptySource => write!(f, "source is empty"),
            Self::SourceTooLarge { bytes, max } => {
                write!(f, "source is {bytes} bytes, the limit is {max}")
            }
            Self::UnsupportedLanguage(name) => {
                write!(f, "language {name:?} is not in the whitelist (rust, cpp)")
            }
            Self::NotSingleFile { line, declaration } => write!(
                f,
                "line {line}: {declaration} would pull in another file; a submission is a single file"
            ),
            Self::DependencyDeclaration { line, declaration } => write!(
                f,
                "line {line}: {declaration} declares an external dependency"
            ),
            Self::LimitsAboveCeiling => write!(f, "requested limits exceed the host ceiling"),
            Self::TooManyDeployments { limit } => {
                write!(f, "{limit} deployments are already in flight")
            }
            Self::RevisionSpaceExhausted => write!(f, "revision id space is exhausted"),
            Self::Io(e) => write!(f, "deployment I/O failure: {e}"),
        }
    }
}

impl std::error::Error for Reject {}

/// Standard C++ and C headers a single-file C++ submission may include.
const STD_HEADERS: &[&str] = &[
    "algorithm",
    "any",
    "array",
    "atomic",
    "barrier",
    "bit",
    "bitset",
    "cassert",
    "ccomplex",
    "cctype",
    "cerrno",
    "cfenv",
    "cfloat",
    "charconv",
    "chrono",
    "cinttypes",
    "ciso646",
    "climits",
    "clocale",
    "cmath",
    "codecvt",
    "compare",
    "complex",
    "concepts",
    "condition_variable",
    "coroutine",
    "csetjmp",
    "csignal",
    "cstdalign",
    "cstdarg",
    "cstdbool",
    "cstddef",
    "cstdint",
    "cstdio",
    "cstdlib",
    "cstring",
    "ctime",
    "cuchar",
    "cwchar",
    "cwctype",
    "deque",
    "exception",
    "execution",
    "filesystem",
    "format",
    "forward_list",
    "fstream",
    "functional",
    "future",
    "initializer_list",
    "iomanip",
    "ios",
    "iosfwd",
    "iostream",
    "istream",
    "iterator",
    "latch",
    "limits",
    "list",
    "locale",
    "map",
    "memory",
    "memory_resource",
    "mutex",
    "new",
    "numbers",
    "numeric",
    "optional",
    "ostream",
    "queue",
    "random",
    "ranges",
    "ratio",
    "regex",
    "scoped_allocator",
    "semaphore",
    "set",
    "shared_mutex",
    "source_location",
    "span",
    "sstream",
    "stack",
    "stdexcept",
    "stop_token",
    "streambuf",
    "string",
    "string_view",
    "strstream",
    "syncstream",
    "system_error",
    "thread",
    "tuple",
    "type_traits",
    "typeindex",
    "typeinfo",
    "unordered_map",
    "unordered_set",
    "utility",
    "valarray",
    "variant",
    "vector",
    "version",
    "assert.h",
    "complex.h",
    "ctype.h",
    "errno.h",
    "fenv.h",
    "float.h",
    "inttypes.h",
    "iso646.h",
    "limits.h",
    "locale.h",
    "math.h",
    "setjmp.h",
    "signal.h",
    "stdalign.h",
    "stdarg.h",
    "stdatomic.h",
    "stdbool.h",
    "stddef.h",
    "stdint.h",
    "stdio.h",
    "stdlib.h",
    "string.h",
    "tgmath.h",
    "threads.h",
    "time.h",
    "uchar.h",
    "wchar.h",
    "wctype.h",
];

#[derive(Clone, Copy)]
enum Declaration {
    OtherFile,
    Dependency,
}

impl Declaration {
    fn reject(self, line: usize, declaration: String) -> Reject {
        match self {
            Self::OtherFile => Reject::NotSingleFile { line, declaration },
            Self::Dependency => Reject::DependencyDeclaration { line, declaration },
        }
    }
}

/// Strip comments from one line. `in_block` carries the block-comment state
/// across lines. Double-quoted strings are preserved so that a comment marker
/// inside a string is not mistaken for a comment.
fn code_part(line: &str, in_block: &mut bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if *in_block {
            if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                *in_block = false;
                out.push(' ');
            }
        } else if in_string {
            out.push(c);
            if c == '\\' {
                out.extend(chars.next());
            } else if c == '"' {
                in_string = false;
            }
        } else {
            match c {
                '/' if chars.peek() == Some(&'/') => break,
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    *in_block = true;
                    out.push(' ');
                }
                '"' => {
                    in_string = true;
                    out.push(c);
                }
                _ => out.push(c),
            }
        }
    }
    out
}

fn after_visibility(text: &str) -> &str {
    let mut text = text.trim_start();
    loop {
        if let Some(rest) = text.strip_prefix("pub(") {
            match rest.split_once(')') {
                Some((_, tail)) => text = tail.trim_start(),
                None => return text,
            }
        } else if let Some(rest) = text.strip_prefix("pub ") {
            text = rest.trim_start();
        } else {
            return text;
        }
    }
}

fn rust_declaration(line: &str) -> Option<(Declaration, String)> {
    let text = after_visibility(line);
    if text.starts_with("extern crate") {
        return Some((Declaration::Dependency, "extern crate".into()));
    }
    if (text.starts_with("extern \"") || text.starts_with("unsafe extern \""))
        && text.ends_with('{')
    {
        return Some((Declaration::Dependency, "extern block".into()));
    }
    if text.starts_with("#![feature") {
        return Some((Declaration::Dependency, "#![feature]".into()));
    }
    if text.starts_with("#[link") || text.starts_with("#![link") {
        return Some((Declaration::Dependency, "#[link]".into()));
    }
    if text.starts_with("#[path") {
        return Some((Declaration::OtherFile, "#[path]".into()));
    }
    if text.starts_with("mod ") && text.ends_with(';') {
        return Some((Declaration::OtherFile, "mod".into()));
    }
    for macro_name in ["include!", "include_str!", "include_bytes!"] {
        if text.contains(macro_name) {
            return Some((Declaration::OtherFile, macro_name.into()));
        }
    }
    if let Some(rest) = text.strip_prefix("use ") {
        let first = rest
            .trim_start()
            .trim_start_matches("::")
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("");
        if !matches!(
            first,
            "" | "std" | "core" | "alloc" | "crate" | "self" | "super"
        ) {
            return Some((Declaration::Dependency, format!("use {first}")));
        }
    }
    None
}

fn cpp_declaration(line: &str) -> Option<(Declaration, String)> {
    let text = line.strip_prefix('#').map_or(line, str::trim_start);
    let word_end = |rest: &str| !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
    if let Some(rest) = text.strip_prefix("include")
        && word_end(rest)
    {
        let arg = rest.trim();
        if arg.starts_with('"') {
            return Some((Declaration::OtherFile, "#include \"...\"".into()));
        }
        if let Some(name) = arg.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
            let name = name.trim();
            if !STD_HEADERS.contains(&name) {
                return Some((Declaration::Dependency, format!("#include <{name}>")));
            }
        }
    }
    if (text.starts_with("import ") || text.starts_with("import<"))
        || (text.starts_with("pragma comment") && text.contains("lib"))
    {
        return Some((
            Declaration::Dependency,
            text.split_whitespace().next()?.into(),
        ));
    }
    if text.starts_with("embed") && word_end(&text["embed".len()..]) {
        return Some((Declaration::OtherFile, "#embed".into()));
    }
    None
}

/// Lexical policy check over declarations: the submission is one file with no
/// external dependency. It is not a parser and not a security boundary; it
/// states the rule for source the host has already decided to trust.
pub fn validate_source(language: Language, source: &str) -> Result<(), Reject> {
    let mut in_block = false;
    for (index, raw) in source.lines().enumerate() {
        let code = code_part(raw, &mut in_block);
        let line = code.trim();
        if line.is_empty() {
            continue;
        }
        let hit = match language {
            Language::Rust => rust_declaration(line),
            Language::Cpp => cpp_declaration(line),
        };
        if let Some((kind, declaration)) = hit {
            return Err(kind.reject(index + 1, declaration));
        }
    }
    Ok(())
}

fn within(requested: Limits, ceiling: Limits) -> bool {
    ceiling.rights.contains(requested.rights)
        && requested.concurrency <= ceiling.concurrency
        && requested.pending_per_trigger <= ceiling.pending_per_trigger
}

/// Kernel revision id of one submitted version. Never reused within a deployer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SubmissionId(pub u64);

/// Handle of one dispatched invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CallId(pub u64);

/// Deployment state machine of one version.
///
/// * `Compiling -> Starting -> Ready` on a successful build, hash and handshake.
/// * `Compiling | Starting -> Failed | Cancelled` when the build, the launch
///   or artifact verification fails, or the host cancels.
/// * `Ready -> Active` on `switch`; the previous `Active -> Draining -> Ready`
///   once its calls and queue are empty.
/// * `Active | Draining | Ready -> Unhealthy` when the worker exits.
/// * `Unhealthy -> Starting` on rollback or the crash policy; the version
///   becomes `Active` again when the relaunch is ready.
/// * `Active | Draining | Ready -> Stopping -> Unhealthy` on an explicit stop,
///   a watchdog restart or a quota action.
/// * `Ready | Unhealthy | Failed | Cancelled -> Retired` on reclamation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Accepted. A build thread is writing and compiling the source.
    Compiling,
    /// Compiled and hashed. A worker is launching and waiting for its handshake.
    Starting,
    /// Handshake verified, worker alive, not bound to any trigger.
    Ready,
    /// Bound to triggers. New calls are routed here.
    Active,
    /// Replaced by another version. Still finishing in-flight and queued calls.
    Draining,
    /// Termination was requested and exit has not been confirmed yet.
    Stopping,
    /// The worker is gone. Relaunchable while the artifact still verifies.
    Unhealthy,
    /// Build, launch or artifact verification failed.
    Failed,
    /// The build or relaunch was cancelled.
    Cancelled,
    /// Artifact and directories were removed by reclamation.
    Retired,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub id: SubmissionId,
    pub phase: Phase,
    pub language: Language,
    pub limits: Limits,
    /// SHA-256 of the artifact, lowercase hex.
    pub sha256: Option<String>,
    pub artifact: Option<PathBuf>,
    pub staging: PathBuf,
    pub compile: Duration,
    pub launch: Duration,
    pub restarts: u32,
    pub pinned: bool,
    pub exit_code: Option<u32>,
    pub detail: String,
    /// Calls currently holding a kernel turn on this version.
    pub inflight: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExceedAction {
    /// Terminate the worker and launch a fresh one for the same version.
    Restart,
    /// Terminate the worker and leave the version unhealthy.
    Terminate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaKind {
    Cpu,
    Memory,
    Output,
}

/// Runtime resource ceiling of one worker process.
#[derive(Clone, Copy, Debug)]
pub struct Quota {
    /// Accumulated user plus kernel CPU time since launch.
    pub cpu_time: Duration,
    /// Committed memory ceiling, enforced by the job object.
    pub memory_bytes: usize,
    /// Maximum size of one reply line.
    pub output_bytes_per_call: usize,
    /// Maximum total output since launch.
    pub output_bytes_total: u64,
    pub on_exceed: ExceedAction,
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            cpu_time: Duration::from_secs(600),
            memory_bytes: 1 << 30,
            output_bytes_per_call: 1 << 20,
            output_bytes_total: 1 << 30,
            on_exceed: ExceedAction::Restart,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutAction {
    /// Fail that one call and keep the process and every other call.
    IsolateCall,
    /// Fail every in-flight call of the process and relaunch it.
    RestartWorker,
}

#[derive(Clone, Copy, Debug)]
pub struct Watchdog {
    /// A call with no reply within this budget is timed out.
    pub call_timeout: Duration,
    /// An isolated call whose reply is still missing after this grace marks
    /// the worker as hung. The line protocol has no request ids, so a worker
    /// that never answers an isolated call cannot be trusted to stay in step.
    /// `None` uses `call_timeout` as the grace.
    pub hang_grace: Option<Duration>,
    pub on_timeout: TimeoutAction,
}

impl Default for Watchdog {
    fn default() -> Self {
        Self {
            call_timeout: Duration::from_secs(5),
            hang_grace: Some(Duration::from_secs(5)),
            on_timeout: TimeoutAction::IsolateCall,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashPolicy {
    /// Relaunch the same version.
    Restart,
    /// Return to the previous healthy version; restart only if there is none.
    Rollback,
}

/// Host-owned deployment policy.
#[derive(Clone, Debug)]
pub struct DeployPolicy {
    pub max_source_bytes: usize,
    /// Concurrent builds and launches.
    pub max_deployments: usize,
    pub compile: CompileLimits,
    pub handshake_timeout: Duration,
    pub quota: Quota,
    pub watchdog: Watchdog,
    pub crash: CrashPolicy,
    /// Automatic relaunches of one version before it is abandoned.
    pub max_restarts: u32,
    /// Versions kept in addition to the active one. Pinned versions are always kept.
    pub keep_recent: usize,
}

impl Default for DeployPolicy {
    fn default() -> Self {
        Self {
            max_source_bytes: 256 * 1024,
            max_deployments: 2,
            compile: CompileLimits::default(),
            handshake_timeout: Duration::from_secs(20),
            quota: Quota::default(),
            watchdog: Watchdog::default(),
            crash: CrashPolicy::Rollback,
            max_restarts: 3,
            keep_recent: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsolateReason {
    /// The host cancelled this one call.
    Cancelled,
    /// The watchdog found no reply within the call budget.
    TimedOut,
    /// The kernel cancelled the turn, for example after RUN was revoked.
    Revoked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashAction {
    Restarted,
    RolledBack(SubmissionId),
    Abandoned,
}

/// Observable deployment events. `pump` returns everything since the last call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    /// Build, hash and handshake succeeded.
    Deployed {
        id: SubmissionId,
        sha256: String,
    },
    Activated {
        id: SubmissionId,
    },
    RolledBack {
        from: SubmissionId,
        to: SubmissionId,
    },
    DeployFailed {
        id: SubmissionId,
        reason: String,
    },
    DeployCancelled {
        id: SubmissionId,
    },
    Completed {
        id: SubmissionId,
        call: CallId,
    },
    CallIsolated {
        id: SubmissionId,
        call: CallId,
        reason: IsolateReason,
    },
    /// A reply arrived for a call that had already been isolated.
    LateReply {
        id: SubmissionId,
        call: CallId,
    },
    Crashed {
        id: SubmissionId,
        exit_code: Option<u32>,
        action: CrashAction,
    },
    /// The worker was stopped on purpose and no recovery was attempted.
    Terminated {
        id: SubmissionId,
        exit_code: Option<u32>,
    },
    Hung {
        id: SubmissionId,
    },
    QuotaExceeded {
        id: SubmissionId,
        kind: QuotaKind,
        action: ExceedAction,
    },
    /// The worker broke the line protocol.
    Fault {
        id: SubmissionId,
        detail: String,
    },
    Reclaimed {
        id: SubmissionId,
    },
    /// Calls that were queued in the kernel for a version that stopped
    /// dispatching. Each one was failed.
    QueueDropped {
        id: SubmissionId,
        calls: usize,
    },
    CleanupFailed {
        id: SubmissionId,
        path: PathBuf,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchError {
    Unknown,
    /// The version is not in `Ready` or `Draining`.
    NotReady(Phase),
    WorkerExited,
    KernelRejected,
    /// A bound trigger does not fit the target version: a named entry, rights
    /// above the target's limits, or admission.
    TriggerRejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RollbackError {
    NoActiveVersion,
    NoHealthyVersion,
    KernelRejected,
    /// A bound trigger does not fit the target version.
    TriggerRejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitError {
    Unknown,
    TimedOut,
}

enum DeployEvent {
    Compiled {
        id: SubmissionId,
        generation: u64,
        sha256: [u8; 32],
        artifact: PathBuf,
        compile: Duration,
    },
    Ready {
        id: SubmissionId,
        generation: u64,
        worker: IsolatedWorker,
        io: WorkerIo,
        sha256: [u8; 32],
        compile: Duration,
        launch: Duration,
        /// Failed removal of the now-unneeded staging directory. It must stay
        /// observable on the successful path too, as Report::CleanupFailed.
        cleanup: Option<PathBuf>,
    },
    Failed {
        id: SubmissionId,
        generation: u64,
        reason: String,
        cleanup: Option<PathBuf>,
    },
    Cancelled {
        id: SubmissionId,
        generation: u64,
        cleanup: Option<PathBuf>,
    },
}

enum WorkerEvent {
    Line(Vec<u8>),
    OutputExceeded,
    Closed,
}

enum LineError {
    Overlong,
    Io,
}

/// Read one newline-terminated line of at most `cap` bytes.
fn read_line<R: BufRead>(reader: &mut R, cap: usize) -> Result<Option<Vec<u8>>, LineError> {
    let mut line = Vec::new();
    loop {
        let buf = reader.fill_buf().map_err(|_| LineError::Io)?;
        if buf.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        match buf.iter().position(|&b| b == b'\n') {
            Some(end) => {
                if line.len() + end + 1 > cap {
                    return Err(LineError::Overlong);
                }
                line.extend_from_slice(&buf[..=end]);
                reader.consume(end + 1);
                return Ok(Some(line));
            }
            None => {
                line.extend_from_slice(buf);
                let len = buf.len();
                reader.consume(len);
                if line.len() > cap {
                    return Err(LineError::Overlong);
                }
            }
        }
    }
}

const REQUEST_BACKLOG: usize = 32;

/// Host-side pipes of one worker. Two blocking threads own duplicated pipe
/// handles, so the kernel thread never blocks on worker I/O.
struct WorkerIo {
    requests: SyncSender<Vec<u8>>,
    /// Lines handed to the writer thread and not yet written.
    queued: Arc<AtomicUsize>,
    replies: Receiver<WorkerEvent>,
    _reader: JoinHandle<()>,
    _writer: JoinHandle<()>,
}

impl WorkerIo {
    fn attach(worker: &IsolatedWorker, max_line: usize, max_total: u64) -> io::Result<Self> {
        let mut reader = io::BufReader::new(worker.duplicate_output()?);
        let mut writer = worker.duplicate_input()?;
        let (requests, rx) = sync_channel::<Vec<u8>>(REQUEST_BACKLOG);
        let (tx, replies) = channel::<WorkerEvent>();
        let queued = Arc::new(AtomicUsize::new(0));
        let written = queued.clone();
        let reader_thread =
            thread::Builder::new()
                .name("managed-read".into())
                .spawn(move || {
                    let mut total = 0u64;
                    loop {
                        match read_line(&mut reader, max_line) {
                            Ok(Some(line)) => {
                                total = total.saturating_add(line.len() as u64);
                                let event = if total > max_total {
                                    WorkerEvent::OutputExceeded
                                } else {
                                    WorkerEvent::Line(line)
                                };
                                if tx.send(event).is_err() {
                                    return;
                                }
                                if total > max_total {
                                    return;
                                }
                            }
                            Ok(None) => {
                                let _ = tx.send(WorkerEvent::Closed);
                                return;
                            }
                            Err(LineError::Overlong) => {
                                let _ = tx.send(WorkerEvent::OutputExceeded);
                                return;
                            }
                            Err(LineError::Io) => {
                                let _ = tx.send(WorkerEvent::Closed);
                                return;
                            }
                        }
                    }
                })?;
        let writer_thread =
            thread::Builder::new()
                .name("managed-write".into())
                .spawn(move || {
                    while let Ok(line) = rx.recv() {
                        if writer.write_all(&line).is_err()
                            || writer.write_all(b"\n").is_err()
                            || writer.flush().is_err()
                        {
                            break;
                        }
                        written.fetch_sub(1, Ordering::AcqRel);
                    }
                })?;
        Ok(Self {
            requests,
            queued,
            replies,
            _reader: reader_thread,
            _writer: writer_thread,
        })
    }
}

/// A path alone is not authority to remove a directory. Hold a Windows
/// directory handle without delete sharing until cleanup or deployer drop.
/// Build roots must be private to the host, including their ancestors.
#[derive(Default)]
struct OwnedDirectory(std::sync::Mutex<Option<std::fs::File>>);

impl OwnedDirectory {
    fn create(&self, path: &Path) -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
        const SHARE_READ_WRITE: u32 = 3;
        std::fs::create_dir(path)?;
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE_READ_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        *self.0.lock().expect("private build directory") = Some(dir);
        Ok(())
    }

    fn remove(&self, path: &Path) -> Result<(), PathBuf> {
        let mut guard = self.0.lock().expect("private build directory");
        let Some(dir) = guard.take() else {
            return Ok(());
        };
        // Consume the claim exactly once, even on failure. Retirement must
        // never retry cleanup on a path now occupied by a different build.
        drop(dir);
        remove_retry(path)
    }
}

#[derive(Default)]
struct Ownership {
    staging: OwnedDirectory,
    artifact: OwnedDirectory,
}

struct Staging<'a>(&'a Build);

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        let _ = self.0.ownership.staging.remove(&self.0.staging);
    }
}

/// A locked or recently closed file may need a few attempts on Windows.
fn remove_retry(path: &Path) -> Result<(), PathBuf> {
    for _ in 0..40 {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
    Err(path.to_owned())
}

enum BuildError {
    Cancelled,
    Failed(String),
}

struct Build {
    ownership: Arc<Ownership>,
    id: SubmissionId,
    generation: u64,
    language: Language,
    source: String,
    staging: PathBuf,
    artifact_dir: PathBuf,
    runtime: Runtime,
    policy: DeployPolicy,
    cancel: Arc<AtomicBool>,
    tx: Sender<DeployEvent>,
}

struct Relaunch {
    id: SubmissionId,
    generation: u64,
    artifact: Artifact,
    sha256: [u8; 32],
    runtime: Runtime,
    policy: DeployPolicy,
    cancel: Arc<AtomicBool>,
    tx: Sender<DeployEvent>,
}

fn launch(
    artifact: &Artifact,
    runtime: Runtime,
    policy: &DeployPolicy,
    cancel: &AtomicBool,
) -> Result<(IsolatedWorker, WorkerIo, Duration), BuildError> {
    let start = Instant::now();
    if cancel.load(Ordering::Acquire) {
        return Err(BuildError::Cancelled);
    }
    let memory = policy.quota.memory_bytes;
    let mut worker = match runtime {
        Runtime::AppContainer => artifact.isolated_with_memory(memory),
        Runtime::TrustedLowIntegrity => artifact.low_integrity_with_memory(memory),
    }
    .map_err(|e| BuildError::Failed(format!("worker launch failed: {e}")))?;
    if let Err(e) = read_ready(&mut worker, policy.handshake_timeout, Some(cancel)) {
        return Err(if cancel.load(Ordering::Acquire) {
            BuildError::Cancelled
        } else {
            BuildError::Failed(format!(
                "worker handshake failed: {e} (exit code {:?})",
                worker.exit_code().ok()
            ))
        });
    }
    let io = WorkerIo::attach(
        &worker,
        policy.quota.output_bytes_per_call,
        policy.quota.output_bytes_total,
    )
    .map_err(|e| BuildError::Failed(format!("worker I/O setup failed: {e}")))?;
    Ok((worker, io, start.elapsed()))
}

/// Re-hash the artifact while the worker is running. Windows keeps a running
/// image locked, so an unchanged digest proves the launched file is the file
/// that was hashed. The version cannot be activated before this passes.
fn verify_running(artifact: &Artifact, expected: &[u8; 32]) -> Result<(), BuildError> {
    match sha256_file(&artifact.path) {
        Ok(now) if &now == expected => Ok(()),
        Ok(_) => Err(BuildError::Failed(
            "artifact changed while the worker was starting".into(),
        )),
        Err(e) => Err(BuildError::Failed(format!(
            "artifact could not be re-verified: {e}"
        ))),
    }
}

fn build(
    spec: &Build,
) -> Result<(IsolatedWorker, WorkerIo, [u8; 32], Duration, Duration), BuildError> {
    let io_error = |e: io::Error| BuildError::Failed(e.to_string());
    if spec.cancel.load(Ordering::Acquire) {
        return Err(BuildError::Cancelled);
    }
    spec.ownership.staging.create(&spec.staging).map_err(io_error)?;
    // Ownership::create made this staging directory fresh; label only that
    // own directory now, before writing source. compile_confined must not
    // relabel preexisting caller directories (prepare_staging sees it exists).
    crate::native::label_low_mandatory(&spec.staging).map_err(io_error)?;
    let source = spec.staging.join(spec.language.file_name());
    std::fs::write(&source, &spec.source).map_err(io_error)?;
    let compiled = compile_confined(
        spec.language,
        &source,
        &spec.staging,
        &spec.policy.compile,
        &spec.cancel,
    )
    .map_err(|e| match e {
        CompileError::Cancelled => BuildError::Cancelled,
        other => BuildError::Failed(other.to_string()),
    })?;
    let sha256 = sha256_file(&compiled.path).map_err(io_error)?;
    spec.ownership.artifact.create(&spec.artifact_dir).map_err(io_error)?;
    if matches!(spec.runtime, Runtime::TrustedLowIntegrity) {
        crate::native::label_low_mandatory(&spec.artifact_dir).map_err(io_error)?;
    }
    let name = compiled
        .path
        .file_name()
        .ok_or_else(|| BuildError::Failed("artifact has no file name".into()))?;
    let path = spec.artifact_dir.join(name);
    std::fs::rename(&compiled.path, &path).map_err(io_error)?;
    let _ = spec.tx.send(DeployEvent::Compiled {
        id: spec.id,
        generation: spec.generation,
        sha256,
        artifact: path.clone(),
        compile: compiled.elapsed,
    });
    let artifact = Artifact {
        path,
        elapsed: compiled.elapsed,
    };
    let (worker, io, launch) = launch(&artifact, spec.runtime, &spec.policy, &spec.cancel)?;
    verify_running(&artifact, &sha256)?;
    Ok((worker, io, sha256, compiled.elapsed, launch))
}

fn build_thread(spec: Build) {
    let _staging = Staging(&spec);
    let result = build(&spec);
    // Success, failure, timeout and cancellation all end here.
    let cleanup = spec.ownership.staging.remove(&spec.staging).err();
    let event = match result {
        Ok((worker, io, sha256, compile, launch)) => DeployEvent::Ready {
            id: spec.id,
            generation: spec.generation,
            worker,
            io,
            sha256,
            compile,
            launch,
            cleanup,
        },
        Err(BuildError::Cancelled) => {
            let cleanup = spec.ownership.artifact.remove(&spec.artifact_dir).err().or(cleanup);
            DeployEvent::Cancelled {
                id: spec.id,
                generation: spec.generation,
                cleanup,
            }
        }
        Err(BuildError::Failed(reason)) => {
            let cleanup = spec.ownership.artifact.remove(&spec.artifact_dir).err().or(cleanup);
            DeployEvent::Failed {
                id: spec.id,
                generation: spec.generation,
                reason,
                cleanup,
            }
        }
    };
    let _ = spec.tx.send(event);
}

fn relaunch(spec: &Relaunch) -> Result<(IsolatedWorker, WorkerIo, Duration), BuildError> {
    let io_error = |e: io::Error| BuildError::Failed(e.to_string());
    let now = sha256_file(&spec.artifact.path).map_err(io_error)?;
    if now != spec.sha256 {
        return Err(BuildError::Failed(
            "artifact hash mismatch before relaunch".into(),
        ));
    }
    let (worker, io, launch) = launch(&spec.artifact, spec.runtime, &spec.policy, &spec.cancel)?;
    verify_running(&spec.artifact, &spec.sha256)?;
    Ok((worker, io, launch))
}

fn relaunch_thread(spec: Relaunch) {
    let result = relaunch(&spec);
    let event = match result {
        Ok((worker, io, launch)) => DeployEvent::Ready {
            id: spec.id,
            generation: spec.generation,
            worker,
            io,
            sha256: spec.sha256,
            compile: spec.artifact.elapsed,
            launch,
            cleanup: None,
        },
        Err(BuildError::Cancelled) => DeployEvent::Cancelled {
            id: spec.id,
            generation: spec.generation,
            cleanup: None,
        },
        Err(BuildError::Failed(reason)) => DeployEvent::Failed {
            id: spec.id,
            generation: spec.generation,
            reason,
            cleanup: None,
        },
    };
    let _ = spec.tx.send(event);
}

mod relay;

/// D6-0A private safety facts, operator approval and default-deny policy
/// skeleton. It is not wired to Deployer or any execution path yet.
pub mod sandbox;

struct Call {
    relay: Option<relay::Relay>,
    id: CallId,
    roi: Vec<crate::frames::RemoteFrame>,
    /// `None` once the call was isolated. The entry stays in the queue so the
    /// worker's late reply is consumed by this call and not by the next one.
    turn: Option<Turn>,
    sent_at: Instant,
    /// When the call was isolated, for hang detection.
    isolated_at: Option<Instant>,
}

struct Version {
    ownership: Arc<Ownership>,
    id: SubmissionId,
    generation: u64,
    language: Language,
    limits: Limits,
    phase: Phase,
    sha256: Option<[u8; 32]>,
    artifact: Option<PathBuf>,
    staging: PathBuf,
    worker: Option<IsolatedWorker>,
    io: Option<WorkerIo>,
    calls: VecDeque<Call>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    installed: bool,
    pinned: bool,
    dedicated: bool,
    restarting: bool,
    restarts: u32,
    compile: Duration,
    launch: Duration,
    exit_code: Option<u32>,
    detail: String,
    quota_checked: Instant,
    stop_requested: Option<Instant>,
}

/// A call that still holds a kernel turn. An isolated call keeps its queue
/// entry only to consume a late reply; it never blocks promotion or reclamation.
fn has_live_calls(v: &Version) -> bool {
    v.calls.iter().any(|c| c.turn.is_some())
}

const QUOTA_POLL: Duration = Duration::from_millis(50);
const STOP_CONFIRM: Duration = Duration::from_secs(5);

/// Owner of one deployment: every version of one logical program.
///
/// The deployer is single-writer state. Its non-blocking methods (`submit`,
/// `switch`, `rollback`, `next`, `next_with`, `cancel`, `pump`) belong on the
/// kernel thread. `wait` blocks and belongs on a host worker thread.
pub struct Deployer {
    root: PathBuf,
    ceiling: Limits,
    runtime: Runtime,
    policy: DeployPolicy,
    next_id: u64,
    versions: BTreeMap<SubmissionId, Version>,
    active: Option<SubmissionId>,
    /// Activation stack. The last entry is the active version.
    history: Vec<SubmissionId>,
    events: Receiver<DeployEvent>,
    events_tx: Sender<DeployEvent>,
    reports: Vec<Report>,
    next_call: u64,
    call_protocol: bool,
    roi_protocol: bool,
    roi_relay: bool,
    roi_inputs: Vec<crate::Handle>,
    relay_routes: Option<Vec<(crate::Handle, String, crate::Handle)>>,
    roi_plan: Option<crate::roi::RoiPlan>,
    roi_reserve: Option<Arc<crate::frames::RoiReserve>>,
    kernel_id: Option<u64>,
    /// Host-owned event reference of the invocation the last `next*` call
    /// released, so a host-side runner can find the round it belongs to.
    last_event: Option<u64>,
    /// Evidence adopted by that same released invocation's managed
    /// auto-attach. Cleared until the request line is actually dispatched.
    last_evidence: Option<ManagedInputEvidence>,
}

enum DispatchStep {
    Continue,
    Dispatched(CallId),
    StopAll,
}

impl Deployer {
    /// Opt in before submission. Workers see the kernel-selected entry and
    /// must echo the call number. Different responses can arrive out of order.
    pub fn with_call_protocol(mut self) -> Self {
        self.call_protocol = true;
        self
    }

    /// Opt a trusted worker into the ROI1 line protocol. A worker must
    /// unmap and close the read-only handle before returning its ticket.
    pub fn with_roi_protocol(mut self) -> Self {
        self.roi_protocol = true;
        self
    }

    /// Accept a terminal FWD1 request on an acknowledged ROI call.
    /// Requires a ManagedRunner owner to dispatch the child through Host.
    pub fn with_roi_relay(mut self) -> Self {
        self.roi_relay = true;
        self
    }

    /// Restrict CLI frame sources and relay destinations to exact Trigger generations.
    /// Kernel rights and function grants are still checked for every invocation.
    pub fn configure_roi_routes(&mut self, inputs: Vec<crate::Handle>, routes: Vec<(crate::Handle, String, crate::Handle)>) {
        self.roi_inputs = inputs;
        self.relay_routes = Some(routes);
    }

    /// Enable ROI2 delivery for exact regions partitioned by this host plan.
    /// A single part or an unknown region keeps the ROI1 wire format.
    pub fn set_roi_plan(&mut self, plan: Option<crate::roi::RoiPlan>) {
        self.roi_plan = plan;
    }

    /// Supply an asynchronous inventory for pinned program crops. This
    /// does not authorize any source, receiver or rectangle.
    pub fn set_roi_reserve(&mut self, reserve: Option<Arc<crate::frames::RoiReserve>>) {
        self.roi_reserve = reserve;
    }

    /// `id_base` is the first kernel revision id of this deployment. The host
    /// picks a range that does not collide with its own program ids.
    pub fn new(
        root: impl Into<PathBuf>,
        ceiling: Limits,
        runtime: Runtime,
        id_base: u64,
    ) -> io::Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        let root = root.canonicalize()?;
        let (events_tx, events) = channel();
        Ok(Self {
            root,
            ceiling,
            runtime,
            policy: DeployPolicy::default(),
            next_id: id_base,
            versions: BTreeMap::new(),
            active: None,
            history: Vec::new(),
            events,
            events_tx,
            reports: Vec::new(),
            next_call: 1,
            call_protocol: false,
            roi_protocol: false,
            roi_relay: false,
            roi_inputs: Vec::new(),
            relay_routes: None,
            roi_plan: None,
            roi_reserve: None,
            kernel_id: None,
            last_event: None,
            last_evidence: None,
        })
    }

    pub fn with_policy(mut self, policy: DeployPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn policy(&self) -> &DeployPolicy {
        &self.policy
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Temporary compile directory of a version.
    pub fn staging_dir(&self, id: SubmissionId) -> PathBuf {
        self.root.join(format!("tmp-{}", id.0))
    }

    /// Directory that holds the built artifact of a version.
    pub fn artifact_dir(&self, id: SubmissionId) -> PathBuf {
        self.root.join(format!("v{}", id.0))
    }

    pub fn active(&self) -> Option<SubmissionId> {
        self.active
    }

    /// Kernel revision id triggers should bind to. Only an activated version
    /// has one.
    pub fn active_revision(&self) -> Option<u64> {
        self.active.map(|id| id.0)
    }

    /// Worker of the active version, for `Kernel::bind_exclusive` and frame grants.
    pub fn worker(&self) -> Option<&IsolatedWorker> {
        let id = self.active?;
        let v = self.versions.get(&id)?;
        if v.phase != Phase::Active {
            return None;
        }
        v.worker.as_ref()
    }

    pub fn status(&self, id: SubmissionId) -> Option<Status> {
        self.versions.get(&id).map(|v| self.status_of(v))
    }

    pub fn versions(&self) -> Vec<Status> {
        self.versions.values().map(|v| self.status_of(v)).collect()
    }

    /// Version a call was dispatched to.
    pub fn call_version(&self, call: CallId) -> Option<SubmissionId> {
        self.versions
            .values()
            .find(|v| v.calls.iter().any(|c| c.id == call))
            .map(|v| v.id)
    }

    /// Host-owned event reference of the invocation the last `next` or
    /// `next_with` released. `None` when nothing was released.
    pub fn last_event(&self) -> Option<u64> {
        self.last_event
    }

    /// Evidence adopted by the managed auto-attach of the invocation the
    /// last `next_from_host*` released. `None` for other next paths or when
    /// auto-attach did not run. The caller mirrors it onto its RoundState.
    pub fn last_adopted_evidence(&self) -> Option<ManagedInputEvidence> {
        self.last_evidence
    }

    fn status_of(&self, v: &Version) -> Status {
        Status {
            id: v.id,
            phase: v.phase,
            language: v.language,
            limits: v.limits,
            sha256: v.sha256.as_ref().map(hex),
            artifact: v.artifact.clone(),
            staging: v.staging.clone(),
            compile: v.compile,
            launch: v.launch,
            restarts: v.restarts,
            pinned: v.pinned,
            exit_code: v.exit_code,
            detail: v.detail.clone(),
            inflight: v.calls.iter().filter(|c| c.turn.is_some()).count(),
        }
    }

    /// Validate and accept one single-file submission. Returns as soon as the
    /// source is accepted; compiling, hashing and launching happen on a build
    /// thread while the currently active version keeps serving.
    ///
    /// `language` is a whitelist name: `"rust"` or `"cpp"`. `TrustLevel::Untrusted`
    /// is always rejected with [`Reject::UntrustedSource`].
    pub fn submit(
        &mut self,
        source: &str,
        language: &str,
        limits: Limits,
        trust: TrustLevel,
    ) -> Result<SubmissionId, Reject> {
        if trust == TrustLevel::Untrusted {
            return Err(Reject::UntrustedSource);
        }
        let language = Language::from_name(language)
            .ok_or_else(|| Reject::UnsupportedLanguage(language.to_owned()))?;
        if source.trim().is_empty() {
            return Err(Reject::EmptySource);
        }
        if source.len() > self.policy.max_source_bytes {
            return Err(Reject::SourceTooLarge {
                bytes: source.len(),
                max: self.policy.max_source_bytes,
            });
        }
        validate_source(language, source)?;
        if !within(limits, self.ceiling) {
            return Err(Reject::LimitsAboveCeiling);
        }
        let in_flight = self
            .versions
            .values()
            .filter(|v| matches!(v.phase, Phase::Compiling | Phase::Starting))
            .count();
        if in_flight >= self.policy.max_deployments {
            return Err(Reject::TooManyDeployments {
                limit: self.policy.max_deployments,
            });
        }
        let following = self
            .next_id
            .checked_add(1)
            .filter(|&n| n != crate::entries::KERNEL_ID)
            .ok_or(Reject::RevisionSpaceExhausted)?;
        let id = SubmissionId(self.next_id);
        let staging = self.staging_dir(id);
        let ownership = Arc::new(Ownership::default());
        let spec = Build {
            ownership: ownership.clone(),
            id,
            generation: 1,
            language,
            source: if self.roi_protocol && matches!(language, Language::Rust) {
                // Trusted ABI shim, never part of the submitted source. Keep
                // dependency validation identical for ordinary and ROI workers.
                format!("{source}\n{}", include_str!("managed_roi.rs"))
            } else {
                source.to_owned()
            },
            staging: staging.clone(),
            artifact_dir: self.artifact_dir(id),
            runtime: self.runtime,
            policy: self.policy.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            tx: self.events_tx.clone(),
        };
        let cancel = spec.cancel.clone();
        let thread = thread::Builder::new()
            .name("managed-build".into())
            .spawn(move || build_thread(spec))
            .map_err(|e| Reject::Io(e.to_string()))?;
        self.next_id = following;
        self.versions.insert(
            id,
            Version {
                ownership,
                id,
                generation: 1,
                language,
                limits,
                phase: Phase::Compiling,
                sha256: None,
                artifact: None,
                staging,
                worker: None,
                io: None,
                calls: VecDeque::new(),
                cancel,
                thread: Some(thread),
                installed: false,
                pinned: false,
                dedicated: false,
                restarting: false,
                restarts: 0,
                compile: Duration::ZERO,
                launch: Duration::ZERO,
                exit_code: None,
                detail: String::new(),
                quota_checked: Instant::now(),
                stop_requested: None,
            },
        );
        Ok(id)
    }

    /// Ask for a build or relaunch that has not produced a worker yet to stop.
    /// The thread terminates its compiler or worker and removes its temporary
    /// directory; the phase becomes `Cancelled` on the next `pump` or `wait`.
    pub fn cancel_deployment(&mut self, id: SubmissionId) -> bool {
        let Some(v) = self.versions.get_mut(&id) else {
            return false;
        };
        if !matches!(v.phase, Phase::Compiling | Phase::Starting) || v.thread.is_none() {
            return false;
        }
        v.cancel.store(true, Ordering::Release);
        true
    }

    /// Block until the version leaves `Compiling` and `Starting`. Host thread only.
    pub fn wait(&mut self, id: SubmissionId, timeout: Duration) -> Result<Status, WaitError> {
        let deadline = Instant::now() + timeout;
        loop {
            self.drain_events();
            let status = self.status(id).ok_or(WaitError::Unknown)?;
            if !matches!(status.phase, Phase::Compiling | Phase::Starting) {
                return Ok(status);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(WaitError::TimedOut);
            }
            match self.events.recv_timeout(deadline - now) {
                Ok(event) => self.apply(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(WaitError::TimedOut),
            }
        }
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.apply(event);
        }
    }

    fn apply(&mut self, event: DeployEvent) {
        match event {
            DeployEvent::Compiled {
                id,
                generation,
                sha256,
                artifact,
                compile,
            } => {
                if let Some(v) = self
                    .versions
                    .get_mut(&id)
                    .filter(|v| v.generation == generation && v.phase == Phase::Compiling)
                {
                    v.phase = Phase::Starting;
                    v.sha256 = Some(sha256);
                    v.artifact = Some(artifact);
                    v.compile = compile;
                }
            }
            DeployEvent::Ready {
                id,
                generation,
                mut worker,
                io,
                sha256,
                compile,
                launch,
                cleanup,
            } => {
                if let Some(path) = cleanup {
                    self.reports.push(Report::CleanupFailed { id, path });
                }
                let Some(v) = self.versions.get_mut(&id) else {
                    return;
                };
                if v.generation != generation
                    || !matches!(v.phase, Phase::Compiling | Phase::Starting)
                {
                    // Stale launch: dropping the worker terminates it.
                    return;
                }
                if let Some(kernel) = self.kernel_id {
                    worker.identify(kernel, id.0);
                }
                v.worker = Some(worker);
                v.io = Some(io);
                v.sha256 = Some(sha256);
                v.compile = compile;
                v.launch = launch;
                v.exit_code = None;
                v.detail.clear();
                v.thread = None;
                v.stop_requested = None;
                v.quota_checked = Instant::now();
                v.phase = if self.active == Some(id) {
                    Phase::Active
                } else {
                    Phase::Ready
                };
                self.reports.push(Report::Deployed {
                    id,
                    sha256: hex(&sha256),
                });
                if v.phase == Phase::Active {
                    self.reports.push(Report::Activated { id });
                }
            }
            DeployEvent::Failed {
                id,
                generation,
                reason,
                cleanup,
            } => {
                let Some(v) = self.versions.get_mut(&id) else {
                    return;
                };
                if v.generation != generation {
                    return;
                }
                v.worker = None;
                v.io = None;
                v.thread = None;
                v.phase = Phase::Failed;
                v.detail = reason.clone();
                if self.active == Some(id) {
                    self.active = None;
                    self.history.retain(|&x| x != id);
                }
                self.reports.push(Report::DeployFailed { id, reason });
                if let Some(path) = cleanup {
                    self.reports.push(Report::CleanupFailed { id, path });
                }
            }
            DeployEvent::Cancelled {
                id,
                generation,
                cleanup,
            } => {
                let Some(v) = self.versions.get_mut(&id) else {
                    return;
                };
                if v.generation != generation {
                    return;
                }
                v.worker = None;
                v.io = None;
                v.thread = None;
                v.phase = Phase::Cancelled;
                v.detail = "cancelled".into();
                if self.active == Some(id) {
                    self.active = None;
                    self.history.retain(|&x| x != id);
                }
                self.reports.push(Report::DeployCancelled { id });
                if let Some(path) = cleanup {
                    self.reports.push(Report::CleanupFailed { id, path });
                }
            }
        }
    }

    fn accepts_kernel(&self, k: &Kernel) -> bool {
        self.kernel_id.is_none_or(|owner| owner == k.id)
    }

    /// Atomically make a healthy version the one that serves new calls.
    /// The first successful installation binds this deployment to one kernel.
    ///
    /// The target must be `Ready` or a `Draining` version whose worker is
    /// alive: its artifact was hashed after the worker started and its
    /// handshake was verified. The cutover itself is one pass over the kernel's
    /// triggers; in-flight and queued calls of the previous version keep
    /// running on its worker until they finish.
    pub fn switch(&mut self, k: &mut Kernel, id: SubmissionId) -> Result<(), SwitchError> {
        if !self.accepts_kernel(k) {
            return Err(SwitchError::KernelRejected);
        }
        let v = self.versions.get_mut(&id).ok_or(SwitchError::Unknown)?;
        if !matches!(v.phase, Phase::Ready | Phase::Draining) {
            return Err(SwitchError::NotReady(v.phase));
        }
        if v.worker
            .as_ref()
            .is_none_or(|w| w.exited(0).unwrap_or(true))
        {
            v.phase = Phase::Unhealthy;
            v.worker = None;
            v.io = None;
            return Err(SwitchError::WorkerExited);
        }
        let limits = v.limits;
        match self.active {
            Some(current) if current == id => Ok(()),
            Some(current) => self.cutover(k, current, id).map_err(Into::into),
            None => {
                // Triggers may still be bound to a version that was abandoned
                // by a crash, a deliberate stop or a failed rollback. They
                // are checked before anything is installed, so a refusal
                // leaves no record in the kernel.
                // A submission that failed to install may share its numeric
                // ID with an unrelated program already in the kernel.
                let stale: Vec<u64> = self
                    .versions
                    .iter()
                    .filter_map(|(&other, version)| {
                        (version.installed && other != id && k.slots.iter().any(|s| s.routes_to(other.0)))
                            .then_some(other.0)
                    })
                    .collect();
                let plan = k.prepare_routes(&stale, id.0, &limits)
                    .ok_or(SwitchError::TriggerRejected)?;
                self.install(k, id)
                    .map_err(|_| SwitchError::KernelRejected)?;
                k.commit_routes(plan);
                self.versions.get_mut(&id).expect("checked").phase = Phase::Active;
                self.active = Some(id);
                self.history.push(id);
                self.reports.push(Report::Activated { id });
                Ok(())
            }
        }
    }

    fn install(&mut self, k: &mut Kernel, id: SubmissionId) -> Result<(), ()> {
        if !self.accepts_kernel(k) {
            return Err(());
        }
        let v = self.versions.get_mut(&id).ok_or(())?;
        if v.installed {
            return k.programs.contains_key(&id.0).then_some(()).ok_or(());
        }
        if !k.install_program(id.0, v.limits) {
            return Err(());
        }
        k.programs.get_mut(&id.0).ok_or(())?.managed_roi = self.roi_protocol;
        self.kernel_id.get_or_insert(k.id);
        v.installed = true;
        if let Some(worker) = v.worker.as_mut() {
            worker.identify(k.id, id.0);
        }
        Ok(())
    }

    /// Move the routing from `from` to `to` in one kernel pass.
    fn cutover(
        &mut self,
        k: &mut Kernel,
        from: SubmissionId,
        to: SubmissionId,
    ) -> Result<(), CutoverError> {
        // Refuse before anything is installed or moved.
        let limits = self
            .versions
            .get(&to)
            .ok_or(CutoverError::KernelRejected)?
            .limits;
        let plan = k.prepare_routes(&[from.0], to.0, &limits)
            .ok_or(CutoverError::TriggerRejected)?;
        self.install(k, to)
            .map_err(|_| CutoverError::KernelRejected)?;
        k.commit_routes(plan);
        if let Some(old) = self.versions.get_mut(&from)
            && old.phase == Phase::Active
        {
            old.phase = Phase::Draining;
        }
        let v = self.versions.get_mut(&to).expect("target exists");
        let alive = matches!(v.phase, Phase::Ready | Phase::Draining) && v.worker.is_some();
        v.phase = if alive {
            Phase::Active
        } else {
            Phase::Starting
        };
        self.active = Some(to);
        self.history.retain(|&x| x != to);
        self.history.push(to);
        self.reports.push(Report::Activated { id: to });
        if !alive {
            self.relaunch(to);
        }
        Ok(())
    }

    fn recoverable(&self, id: SubmissionId) -> bool {
        self.versions.get(&id).is_some_and(|v| {
            matches!(v.phase, Phase::Ready | Phase::Draining | Phase::Unhealthy)
                && v.artifact.is_some()
                && v.sha256.is_some()
        })
    }

    fn alive(&self, id: SubmissionId) -> bool {
        self.versions.get(&id).is_some_and(|v| {
            matches!(v.phase, Phase::Ready | Phase::Draining) && v.worker.is_some()
        })
    }

    /// Return to the previous healthy version. A version whose worker is gone
    /// is relaunched after its artifact hash is verified again; until it is
    /// ready, new calls stay queued in the kernel.
    pub fn rollback(&mut self, k: &mut Kernel) -> Result<SubmissionId, RollbackError> {
        if !self.accepts_kernel(k) {
            return Err(RollbackError::KernelRejected);
        }
        let current = self.active.ok_or(RollbackError::NoActiveVersion)?;
        let mut target = None;
        for candidate in self.history.iter().rev().copied() {
            if candidate == current || !self.recoverable(candidate) {
                continue;
            }
            if self.alive(candidate) {
                target = Some(candidate);
                break;
            }
            target.get_or_insert(candidate);
        }
        let target = target.ok_or(RollbackError::NoHealthyVersion)?;
        self.cutover(k, current, target).map_err(|e| match e {
            CutoverError::KernelRejected => RollbackError::KernelRejected,
            CutoverError::TriggerRejected => RollbackError::TriggerRejected,
        })?;
        if let Some(position) = self.history.iter().position(|&x| x == target) {
            self.history.truncate(position + 1);
        }
        self.reports.push(Report::RolledBack {
            from: current,
            to: target,
        });
        Ok(target)
    }

    fn relaunch(&mut self, id: SubmissionId) {
        let runtime = self.runtime;
        let tx = self.events_tx.clone();
        let Some(v) = self.versions.get_mut(&id) else {
            return;
        };
        let (Some(path), Some(sha256)) = (v.artifact.clone(), v.sha256) else {
            v.phase = Phase::Failed;
            v.detail = "no artifact to relaunch".into();
            return;
        };
        v.generation += 1;
        v.phase = Phase::Starting;
        v.cancel.store(false, Ordering::Release);
        v.restarting = false;
        v.stop_requested = None;
        v.detail.clear();
        let spec = Relaunch {
            id,
            generation: v.generation,
            artifact: Artifact {
                path,
                elapsed: v.compile,
            },
            sha256,
            runtime,
            policy: self.policy.clone(),
            cancel: v.cancel.clone(),
            tx,
        };
        match thread::Builder::new()
            .name("managed-relaunch".into())
            .spawn(move || relaunch_thread(spec))
        {
            Ok(thread) => v.thread = Some(thread),
            Err(e) => {
                v.phase = Phase::Failed;
                v.detail = format!("relaunch thread failed: {e}");
            }
        }
    }

    /// Dequeue one invocation for the active version, or for a draining
    /// version that still has queued calls, and send it to the worker.
    ///
    /// The default request line is the JSON arguments of a call, or the decimal
    /// event reference of a plain turn. The protocol is one request line in,
    /// one reply line out, in order unless CALL1 is enabled.
    pub fn next(&mut self, k: &mut Kernel, now: u64, cancelled: impl FnMut(u64)) -> Option<CallId> {
        self.next_with(k, now, cancelled, |turn, event| match turn.arguments() {
            Some(value) => value.to_string().into_bytes(),
            None => event.to_string().into_bytes(),
        })
    }

    /// Same as [`Deployer::next`] with a host-defined request line. The line
    /// must not contain a newline.
    pub fn next_with(
        &mut self,
        k: &mut Kernel,
        now: u64,
        mut cancelled: impl FnMut(u64),
        encode: impl Fn(&Turn, u64) -> Vec<u8>,
    ) -> Option<CallId> {
        self.next_inner(k, now, |_, event, _| cancelled(event), encode, None)
    }

    /// Take the latest scene-matched frame at resource dequeue, only when
    /// explicitly requested by the host and no upstream pin was supplied.
    pub fn next_from_host(
        &mut self,
        host: &mut crate::host::Host,
        now: u64,
        mut cancelled: impl FnMut(u64),
    ) -> Option<CallId> {
        self.next_from_host_checked(host, now, |_, event, _| cancelled(event))
    }

    /// Like [`Self::next_from_host`], also report the binding error when an
    /// exclusive invocation is refused before dispatch. The version and event
    /// identify its queued round even when no call id was allocated.
    pub fn next_from_host_checked(
        &mut self,
        host: &mut crate::host::Host,
        now: u64,
        cancelled: impl FnMut(SubmissionId, u64, Option<io::Error>),
    ) -> Option<CallId> {
        // Always carry the host scene identity and generation: frame-carrying
        // managed calls need them even when no automatic ROI input is enabled,
        // so the kernel grant can reject an old-scene or expired capability.
        let input = Some((
            host.frames().clone(),
            host.scene().epoch,
            host.scene().generation,
        ));
        let call = self.next_inner(host.kernel_mut(), now, cancelled, |turn, event| {
            turn.arguments().map_or_else(|| event.to_string(), |value| value.to_string()).into_bytes()
        }, input.as_ref().map(|(frames, epoch, generation)| {
            (frames.as_ref(), *epoch, *generation)
        }));
        if let (Some(call), Some(event), Some(adopted)) =
            (call, self.last_event, self.last_evidence)
            && let Some(program) = self.call_version(call).map(|id| id.0)
        {
            // The host-owned round is still in its queued table here. Merge
            // only the evidence actually adopted by a dispatched attachment,
            // using the version the call was actually dispatched to. Runners
            // that adopted the round earlier mirror the same getter output.
            host.record_managed_input_evidence(program, event, adopted);
        }
        call
    }

    fn next_inner(
        &mut self,
        k: &mut Kernel,
        now: u64,
        mut cancelled: impl FnMut(SubmissionId, u64, Option<io::Error>),
        encode: impl Fn(&Turn, u64) -> Vec<u8>,
        input: Option<(&crate::host::program::FrameStore, u64, u64)>,
    ) -> Option<CallId> {
        // Numeric program IDs are scoped to a kernel. A foreign queue must
        // not be inspected, consumed or attributed to this worker.
        if !self.accepts_kernel(k) {
            return None;
        }
        self.last_event = None;
        self.last_evidence = None;
        if let Some(active_id) = self.active {
            match self.try_dispatch_version(active_id, k, now, &mut cancelled, &encode, input) {
                DispatchStep::Dispatched(call) => return Some(call),
                DispatchStep::StopAll => return None,
                DispatchStep::Continue => {}
            }
        }
        if !self.versions.values().any(|v| v.phase == Phase::Draining) {
            return None;
        }
        let draining: Vec<SubmissionId> = self
            .versions
            .iter()
            .filter(|(id, v)| Some(**id) != self.active && v.phase == Phase::Draining)
            .map(|(id, _)| *id)
            .collect();
        for id in draining {
            match self.try_dispatch_version(id, k, now, &mut cancelled, &encode, input) {
                DispatchStep::Dispatched(call) => return Some(call),
                DispatchStep::StopAll => return None,
                DispatchStep::Continue => {}
            }
        }
        None
    }

    fn try_dispatch_version(
        &mut self,
        id: SubmissionId,
        k: &mut Kernel,
        now: u64,
        cancelled: &mut impl FnMut(SubmissionId, u64, Option<io::Error>),
        encode: &impl Fn(&Turn, u64) -> Vec<u8>,
        input: Option<(&crate::host::program::FrameStore, u64, u64)>,
    ) -> DispatchStep {
        let Some(v) = self.versions.get_mut(&id) else {
            return DispatchStep::Continue;
        };
        if !matches!(v.phase, Phase::Active | Phase::Draining) {
            return DispatchStep::Continue;
        }
        let Some(io) = v.io.as_ref() else {
            return DispatchStep::Continue;
        };
        if self.next_call == u64::MAX
            || v.calls.iter().filter(|c| c.turn.is_some()).count() >= v.limits.concurrency.get()
            || io.queued.load(Ordering::Acquire) >= REQUEST_BACKLOG
        {
            return DispatchStep::Continue;
        }
        let Some(mut item) = k.next_program(id.0, now, |event| cancelled(id, event, None)) else {
            if v.phase == Phase::Draining && !has_live_calls(v) {
                v.phase = Phase::Ready;
            }
            return DispatchStep::Continue;
        };
        // Resolve the entry from the admitted kernel target, never from
        // arguments. A bare program target has no function name.
        let function = if self.call_protocol {
            match item.turn.target() {
                crate::triggers::Target::Program(_) => Some("-".to_owned()),
                target => {
                    let Some(name) = k.entry_name(target) else {
                        k.fail(item.turn);
                        cancelled(id, item.event, None);
                        return DispatchStep::Continue;
                    };
                    Some(name.to_owned())
                }
            }
        } else {
            None
        };
        let mut line = encode(&item.turn, item.event);
        if line.contains(&b'\n')
            || (self.call_protocol && line.contains(&b'\r'))
            || (self.roi_protocol
                && (line.contains(&b'\r')
                    || line.starts_with(b"ROI1 ")
                    || line.starts_with(b"ROI2 ")))
        {
            k.fail(item.turn);
            self.reports.push(Report::Fault {
                id,
                detail: "invalid request framing".into(),
            });
            return DispatchStep::Continue;
        }
        let wants_attached_input = !item.turn.has_frame_argument()
            && !self.roi_inputs.is_empty()
            && self.roi_inputs.contains(&item.turn.source());
        let mut adopted_evidence = None;
        if wants_attached_input {
            let attached = match input {
                Some((store, scene_epoch, scene_generation)) => {
                    k.attach_managed_input(&mut item.turn, store, scene_epoch, scene_generation, now)
                }
                None => None,
            };
            let Some(adopted) = attached else {
                // A refused attach makes no evidence update and dispatches
                // no request: the round cannot be polluted by a stale frame.
                k.fail(item.turn);
                cancelled(id, item.event, None);
                return DispatchStep::Continue;
            };
            adopted_evidence = Some(adopted);
        }
        // The turn snapshot follows lane reordering, retries and adoption.
        // Bind before duplicating any handle or queueing worker input.
        if v.dedicated || item.turn.config().is_some_and(|c| c.target.exclusive_instance) {
            let binding = v.worker.as_ref()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))
                .and_then(|worker| k.bind_exclusive(&item.turn, worker));
            if let Err(error) = binding
                && error.kind() != io::ErrorKind::AlreadyExists
            {
                k.fail(item.turn);
                cancelled(id, item.event, Some(error));
                return DispatchStep::Continue;
            }
            v.dedicated = true;
        }
        let mut roi = Vec::new();
        let has_frame_argument = item.turn.has_frame_argument();
        if has_frame_argument {
            let scene_generation = input.map(|(_, _, generation)| generation);
            let granted =
                v.worker
                    .as_ref()
                    .filter(|_| self.roi_protocol)
                    .is_some_and(|worker| {
                        k.grant_managed_roi(
                            &mut item.turn,
                            worker,
                            self.roi_reserve.as_deref(),
                            self.roi_plan.as_ref(),
                            &mut roi,
                            now,
                            scene_generation,
                        )
                        .is_ok()
                    });
            if !granted {
                k.fail(item.turn);
                cancelled(id, item.event, None);
                if !roi.is_empty() {
                    // Partial delivery left handles in the target process.
                    self.stop(k, id);
                    return DispatchStep::StopAll;
                }
                return DispatchStep::Continue;
            }
        }
        let number = self.next_call;
        if function.is_some() || has_frame_argument {
            let extra = function.as_ref().map_or(0, |n| 28 + n.len())
                + if has_frame_argument { 12 + roi.len() * 48 } else { 0 };
            let mut framed = Vec::with_capacity(extra + line.len());
            if let Some(name) = function {
                write!(&mut framed, "CALL1 {number} {name} ").expect("writing to Vec");
            }
            if has_frame_argument {
                if roi.len() == 1 {
                    framed.extend_from_slice(b"ROI1 ");
                } else {
                    write!(&mut framed, "ROI2 {} ", roi.len()).expect("writing to Vec");
                }
                for grant in &roi {
                    let frame = grant.frame();
                    let bounds = frame.bounds();
                    let (x, y) = bounds.desktop(0, 0).expect("nonempty grant");
                    let (w, h) = bounds.dimensions();
                    write!(
                        &mut framed,
                        "{} {} {x} {y} {w} {h} {} {} ",
                        grant.ticket(),
                        grant.remote_handle(),
                        frame.sequence(),
                        frame.captured_us()
                    )
                    .expect("writing to Vec");
                }
            }
            framed.extend_from_slice(&line);
            line = framed;
        }
        if io.requests.try_send(line).is_err() {
            k.fail(item.turn);
            self.reports.push(Report::Fault {
                id,
                detail: "request line was rejected".into(),
            });
            if !roi.is_empty() {
                // The duplicated handle is already in this worker.
                self.stop(k, id);
                return DispatchStep::StopAll;
            }
            return DispatchStep::Continue;
        }
        io.queued.fetch_add(1, Ordering::AcqRel);
        self.next_call += 1;
        self.last_event = Some(item.event);
        self.last_evidence = adopted_evidence;
        v.calls.push_back(Call {
            relay: None,
            id: CallId(number),
            roi,
            turn: Some(item.turn),
            sent_at: Instant::now(),
            isolated_at: None,
        });
        DispatchStep::Dispatched(CallId(number))
    }

    /// Cancel one running call. The shared worker is not stopped and no other
    /// call is affected. The worker's reply for this call is discarded when it
    /// arrives, so the protocol stays in step.
    pub fn cancel(&mut self, k: &mut Kernel, call: CallId) -> bool {
        if !self.accepts_kernel(k) {
            return false;
        }
        let Self {
            versions, reports, ..
        } = self;
        for (&id, v) in versions.iter_mut() {
            let Some(c) = v.calls.iter_mut().find(|c| c.id == call) else {
                continue;
            };
            let Some(turn) = c.turn.take() else {
                return false;
            };
            k.fail(turn);
            c.isolated_at = Some(Instant::now());
            if c.relay.is_some() {
                v.calls.retain(|c| c.id != call);
            }
            reports.push(Report::CallIsolated {
                id,
                call,
                reason: IsolateReason::Cancelled,
            });
            return true;
        }
        false
    }

    /// Bind a running call to an exclusive instance, so that revoking RUN on
    /// its trigger terminates the process. The version is never relaunched
    /// automatically afterwards.
    pub fn bind_exclusive(&mut self, k: &mut Kernel, call: CallId) -> io::Result<()> {
        if !self.accepts_kernel(k) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        for v in self.versions.values_mut() {
            let Some(c) = v.calls.iter().find(|c| c.id == call) else {
                continue;
            };
            let (Some(turn), Some(worker)) = (c.turn.as_ref(), v.worker.as_ref()) else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            k.bind_exclusive(turn, worker)?;
            v.dedicated = true;
            return Ok(());
        }
        Err(io::ErrorKind::NotFound.into())
    }

    /// Request termination of a version's worker and fail its in-flight calls.
    /// Exit is confirmed by a later `pump`.
    pub fn hard_stop(&mut self, k: &mut Kernel, id: SubmissionId) -> bool {
        if !self.accepts_kernel(k) {
            return false;
        }
        if self
            .versions
            .get(&id)
            .is_none_or(|v| v.worker.is_none() || v.phase == Phase::Stopping)
        {
            return false;
        }
        self.stop(k, id);
        true
    }

    fn stop(&mut self, k: &mut Kernel, id: SubmissionId) {
        {
            let Some(v) = self.versions.get_mut(&id) else {
                return;
            };
            for call in v.calls.drain(..) {
                if let Some(turn) = call.turn {
                    k.fail(turn);
                }
            }
            v.io = None;
            if let Some(worker) = v.worker.as_ref()
                && let Ok(handle) = worker.stop_handle()
            {
                let _ = handle.request();
            }
            v.phase = Phase::Stopping;
            v.restarting = false;
            v.stop_requested = Some(Instant::now());
            v.detail = "termination requested".into();
        }
        self.drain_queue(k, id);
    }

    fn restart(&mut self, k: &mut Kernel, id: SubmissionId) {
        self.stop(k, id);
        if let Some(v) = self.versions.get_mut(&id) {
            v.restarting = true;
            v.detail = "restarting after a watchdog or quota action".into();
        }
    }

    fn exceed(&mut self, k: &mut Kernel, id: SubmissionId, kind: QuotaKind) {
        let action = self.policy.quota.on_exceed;
        self.reports
            .push(Report::QuotaExceeded { id, kind, action });
        match action {
            ExceedAction::Restart if self.active == Some(id) => self.restart(k, id),
            ExceedAction::Restart | ExceedAction::Terminate => self.stop(k, id),
        }
    }

    /// Non-blocking progress: collect build events and replies, isolate
    /// cancelled and timed-out calls, detect hangs, crashes and quota
    /// violations, and apply the crash policy. Returns the reports since the
    /// previous call.
    pub fn pump(&mut self, k: &mut Kernel) -> Vec<Report> {
        // Leave both buffered worker replies and the report stream intact
        // for the kernel which owns the calls.
        if !self.accepts_kernel(k) {
            return Vec::new();
        }
        self.drain_events();
        for id in self.versions.keys().copied().collect::<Vec<_>>() {
            // A version that no longer dispatches never keeps queued calls
            // alive, including calls enqueued after it stopped.
            if self.versions.get(&id).is_some_and(|v| {
                matches!(
                    v.phase,
                    Phase::Stopping
                        | Phase::Unhealthy
                        | Phase::Failed
                        | Phase::Cancelled
                        | Phase::Retired
                )
            }) {
                self.drain_queue(k, id);
            }
            if self.versions.get(&id).is_none_or(|v| v.worker.is_none()) {
                continue;
            }
            let (lines, exceeded, closed) = self.collect(id);
            for line in lines {
                self.deliver(k, id, line);
            }
            if self.versions.get(&id).is_none_or(|v| v.worker.is_none()) {
                continue;
            }
            if exceeded {
                self.exceed(k, id, QuotaKind::Output);
                continue;
            }
            let v = self.versions.get(&id).expect("checked");
            let exited = v
                .worker
                .as_ref()
                .is_some_and(|w| w.exited(0).unwrap_or(false));
            if exited || closed {
                self.exit(k, id);
                continue;
            }
            if v.phase == Phase::Stopping
                && v.stop_requested.is_some_and(|t| t.elapsed() > STOP_CONFIRM)
            {
                // The job refused to die. Dropping the worker force-terminates it.
                self.force_stop(k, id);
                continue;
            }
            if v.phase == Phase::Stopping {
                continue;
            }
            self.sweep(k, id);
            if self.versions.get(&id).is_none_or(|v| v.worker.is_none()) {
                continue;
            }
            self.check_quota(k, id);
        }
        std::mem::take(&mut self.reports)
    }

    fn collect(&mut self, id: SubmissionId) -> (Vec<Vec<u8>>, bool, bool) {
        let mut lines = Vec::new();
        let mut exceeded = false;
        let mut closed = false;
        let Some(io) = self.versions.get(&id).and_then(|v| v.io.as_ref()) else {
            return (lines, exceeded, closed);
        };
        loop {
            match io.replies.try_recv() {
                Ok(WorkerEvent::Line(line)) => lines.push(line),
                Ok(WorkerEvent::OutputExceeded) => {
                    exceeded = true;
                    break;
                }
                Ok(WorkerEvent::Closed) => {
                    closed = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        (lines, exceeded, closed)
    }

    fn deliver(&mut self, k: &mut Kernel, id: SubmissionId, line: Vec<u8>) {
        let Some(v) = self.versions.get_mut(&id) else {
            return;
        };
        let response = if self.call_protocol {
            // Only a live wire request (including an isolated tombstone)
            // may consume one response. A relay has already replied.
            line.strip_prefix(b"CALL1 ").and_then(|rest| {
                let end = rest.iter().position(|&b| b == b' ')?;
                let token = rest.get(..end)?;
                if token.first() == Some(&b'0') || !token.iter().all(u8::is_ascii_digit) {
                    return None;
                }
                let number = std::str::from_utf8(token).ok()?.parse::<u64>().ok()?;
                let index = v.calls.iter()
                    .position(|c| c.relay.is_none() && c.id == CallId(number))?;
                Some((index, rest[end + 1..].to_vec()))
            })
        } else {
            v.calls.iter().position(|c| c.relay.is_none()).map(|i| (i, line))
        };
        let Some((mut call, line)) = response.and_then(|(i, line)| v.calls.remove(i).map(|c| (c, line)))
        else {
            self.reports.push(Report::Fault {
                id,
                detail: if self.call_protocol { "invalid or unexpected CALL1 response" }
                    else { "worker produced output with no call in flight" }.into(),
            });
            self.stop(k, id);
            return;
        };
        // pump drains buffered replies before sweeping cancellations. The
        // plain FIFO protocol must observe revocation at this boundary too.
        if call.turn.as_ref().is_some_and(Turn::cancelled) {
            k.fail(call.turn.take().expect("checked above"));
            self.reports.push(Report::CallIsolated {
                id,
                call: call.id,
                reason: IsolateReason::Revoked,
            });
        }
        let had_roi = !call.roi.is_empty();
        let line = if had_roi {
            let mut ack = if call.roi.len() == 1 {
                b"ROI1 ".to_vec()
            } else {
                b"ROI2 ".to_vec()
            };
            for grant in &call.roi {
                write!(&mut ack, "{} ", grant.ticket()).expect("writing to Vec");
            }
            let Some(payload) = line.strip_prefix(ack.as_slice()).filter(|_| {
                v.worker.as_ref().is_some_and(|worker| {
                    call.roi.drain(..).all(|grant| {
                        let ticket = grant.ticket();
                        grant.acknowledge(worker, ticket)
                    })
                })
            }) else {
                if let Some(turn) = call.turn.take() {
                    k.fail(turn);
                }
                self.reports.push(Report::Fault {
                    id,
                    detail: "invalid ROI acknowledgement".into(),
                });
                self.stop(k, id);
                return;
            };
            payload.to_vec()
        } else {
            line
        };
        let Some(mut turn) = call.turn.take() else {
            self.reports.push(Report::LateReply { id, call: call.id });
            return;
        };
        if had_roi
            && self.roi_relay
            && let Some(request) = line.strip_prefix(b"FWD1 ")
        {
            call.turn = Some(turn);
            call.relay = Some(relay::Relay::Request(request.to_vec()));
            v.calls.push_back(call);
            return;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\n', '\r']);
        let value = serde_json::from_str::<serde_json::Value>(text)
            .unwrap_or_else(|_| serde_json::Value::String(text.to_owned()));
        k.reply(&mut turn, value);
        k.finish(turn, Decision::Renew);
        self.reports.push(Report::Completed { id, call: call.id });
    }

    /// Isolate revoked and timed-out calls, and detect a hung worker.
    fn sweep(&mut self, k: &mut Kernel, id: SubmissionId) {
        let watchdog = self.policy.watchdog;
        let mut restart = false;
        let mut hung = false;
        let Some(v) = self.versions.get_mut(&id) else {
            return;
        };
        for call in v.calls.iter_mut() {
            let Some(turn) = call.turn.as_ref() else {
                continue;
            };
            let reason = if turn.cancelled() {
                Some(IsolateReason::Revoked)
            } else if call.sent_at.elapsed() > watchdog.call_timeout {
                Some(IsolateReason::TimedOut)
            } else {
                None
            };
            let Some(reason) = reason else {
                continue;
            };
            k.fail(call.turn.take().expect("checked above"));
            call.isolated_at = Some(Instant::now());
            if reason == IsolateReason::TimedOut {
                restart |= watchdog.on_timeout == TimeoutAction::RestartWorker;
            }
            self.reports.push(Report::CallIsolated {
                id,
                call: call.id,
                reason,
            });
        }
        // A relay consumed its worker reply before it started waiting.
        v.calls.retain(|c| c.turn.is_some() || c.relay.is_none());
        let grace = watchdog.hang_grace.unwrap_or(watchdog.call_timeout);
        if !restart
            && v.calls
                .iter()
                .any(|c| c.isolated_at.is_some_and(|t| t.elapsed() > grace))
        {
            restart = true;
            hung = true;
        }
        if restart {
            if hung {
                self.reports.push(Report::Hung { id });
            }
            self.restart(k, id);
        }
    }

    fn check_quota(&mut self, k: &mut Kernel, id: SubmissionId) {
        let quota = self.policy.quota;
        let Some(v) = self.versions.get_mut(&id) else {
            return;
        };
        if v.quota_checked.elapsed() < QUOTA_POLL {
            return;
        }
        v.quota_checked = Instant::now();
        let Some(worker) = v.worker.as_ref() else {
            return;
        };
        let kind = if worker.cpu_time().is_ok_and(|t| t > quota.cpu_time) {
            Some(QuotaKind::Cpu)
        } else if worker.peak_memory().is_ok_and(|m| m > quota.memory_bytes) {
            Some(QuotaKind::Memory)
        } else {
            None
        };
        if let Some(kind) = kind {
            self.exceed(k, id, kind);
        }
    }

    fn force_stop(&mut self, k: &mut Kernel, id: SubmissionId) {
        {
            let Some(v) = self.versions.get_mut(&id) else {
                return;
            };
            for call in v.calls.drain(..) {
                if let Some(turn) = call.turn {
                    k.fail(turn);
                }
            }
            let code = v.worker.as_ref().and_then(|w| w.exit_code().ok());
            v.io = None;
            v.worker = None;
            v.phase = Phase::Unhealthy;
            v.restarting = false;
            v.exit_code = code;
            v.detail = "worker did not exit and was force-terminated".into();
            if self.active == Some(id) {
                self.active = None;
                self.history.retain(|&x| x != id);
            }
            self.reports.push(Report::Terminated {
                id,
                exit_code: code,
            });
        }
        self.drain_queue(k, id);
    }

    /// The worker is gone: fail its calls, mark it unhealthy and recover.
    fn exit(&mut self, k: &mut Kernel, id: SubmissionId) {
        let code;
        let was_active;
        let requested_restart;
        let deliberate;
        let dedicated;
        let restarts;
        {
            let Some(v) = self.versions.get_mut(&id) else {
                return;
            };
            code = v.worker.as_ref().and_then(|w| w.exit_code().ok());
            for call in v.calls.drain(..) {
                if let Some(turn) = call.turn {
                    k.fail(turn);
                }
            }
            v.io = None;
            v.worker = None;
            v.exit_code = code;
            was_active = self.active == Some(id);
            let stopping = v.phase == Phase::Stopping;
            requested_restart = stopping && v.restarting;
            deliberate = stopping && !v.restarting;
            dedicated = v.dedicated;
            restarts = v.restarts;
            v.phase = Phase::Unhealthy;
            v.restarting = false;
            v.stop_requested = None;
            v.detail = "worker exited".into();
        }
        // Calls queued behind the in-flight ones must not wait forever.
        self.drain_queue(k, id);
        let bound = k.slots.iter().any(|s| s.routes_to(id.0));
        // An exclusive instance whose RUN was revoked, a deliberate stop and a
        // version nobody is bound to are never brought back automatically.
        if !was_active || deliberate || dedicated || !bound {
            if was_active {
                self.active = None;
                self.history.retain(|&x| x != id);
            }
            self.reports.push(Report::Terminated {
                id,
                exit_code: code,
            });
            return;
        }
        if !requested_restart
            && self.policy.crash == CrashPolicy::Rollback
            && let Ok(to) = self.rollback(k)
        {
            self.reports.push(Report::Crashed {
                id,
                exit_code: code,
                action: CrashAction::RolledBack(to),
            });
            return;
        }
        if restarts >= self.policy.max_restarts {
            self.active = None;
            self.history.retain(|&x| x != id);
            self.reports.push(Report::Crashed {
                id,
                exit_code: code,
                action: CrashAction::Abandoned,
            });
            return;
        }
        self.versions.get_mut(&id).expect("checked").restarts = restarts + 1;
        self.relaunch(id);
        self.reports.push(Report::Crashed {
            id,
            exit_code: code,
            action: CrashAction::Restarted,
        });
    }

    /// Pin or unpin a version. A pinned version is never reclaimed by `gc`.
    pub fn pin(&mut self, id: SubmissionId, pinned: bool) -> bool {
        let Some(v) = self.versions.get_mut(&id) else {
            return false;
        };
        v.pinned = pinned;
        true
    }

    /// Reclaim idle versions beyond the retention policy: stop the worker,
    /// delete the artifact directory and any leftover temporary directory.
    /// The `keep_recent` most recently submitted idle versions are kept, and
    /// pinned versions are always kept. Returns the reclaimed ids. The active
    /// version, versions with in-flight calls, versions still building and
    /// versions that hold no artifact are never reclaimed.
    pub fn gc(&mut self, k: &mut Kernel) -> Vec<SubmissionId> {
        if !self.accepts_kernel(k) {
            return Vec::new();
        }
        let mut idle: Vec<SubmissionId> = self
            .versions
            .iter()
            .filter(|(_, v)| {
                matches!(v.phase, Phase::Ready | Phase::Unhealthy) && !has_live_calls(v)
            })
            .map(|(id, _)| *id)
            .collect();
        idle.sort_unstable_by(|a, b| b.cmp(a));
        let mut reclaimed = Vec::new();
        for (rank, id) in idle.into_iter().enumerate() {
            if rank < self.policy.keep_recent || self.versions.get(&id).is_some_and(|v| v.pinned) {
                continue;
            }
            if self.reclaim(k, id) {
                reclaimed.push(id);
            }
        }
        reclaimed
    }

    /// Reclaim one idle version now, regardless of retention and pinning.
    pub fn retire(&mut self, k: &mut Kernel, id: SubmissionId) -> bool {
        self.accepts_kernel(k) && self.reclaim(k, id)
    }

    fn reclaim(&mut self, k: &mut Kernel, id: SubmissionId) -> bool {
        let artifact_dir = self.artifact_dir(id);
        {
            let Some(v) = self.versions.get_mut(&id) else {
                return false;
            };
            if !matches!(
                v.phase,
                Phase::Ready | Phase::Unhealthy | Phase::Failed | Phase::Cancelled
            ) || has_live_calls(v)
            {
                return false;
            }
            v.io = None;
            v.worker = None;
        }
        // Isolated calls hold no turn, so they never block reclamation, but
        // anything still queued in the kernel must be failed.
        self.drain_queue(k, id);
        let v = self.versions.get(&id).expect("checked");
        if let Err(path) = v.ownership.artifact.remove(&artifact_dir) {
            self.reports.push(Report::CleanupFailed { id, path });
            return false;
        }
        let v = self.versions.get_mut(&id).expect("checked");
        v.phase = Phase::Retired;
        v.artifact = None;
        self.reports.push(Report::Reclaimed { id });
        true
    }

    /// Fail every in-flight call, cancel builds and stop every worker. Call it
    /// on the kernel thread before dropping the deployer; `Drop` only releases
    /// processes and threads.
    pub fn shutdown(&mut self, k: &mut Kernel) {
        if !self.accepts_kernel(k) {
            return;
        }
        for id in self.versions.keys().copied().collect::<Vec<_>>() {
            let Some(v) = self.versions.get_mut(&id) else {
                continue;
            };
            v.cancel.store(true, Ordering::Release);
            if v.worker.is_some() && v.phase != Phase::Stopping {
                self.stop(k, id);
            }
        }
    }

    /// Reports produced by methods that do not return them.
    pub fn take_reports(&mut self) -> Vec<Report> {
        std::mem::take(&mut self.reports)
    }

    /// Fail every call still queued in the kernel for a version that no longer
    /// dispatches. Without this the callers would wait forever.
    fn drain_queue(&mut self, k: &mut Kernel, id: SubmissionId) -> usize {
        if self.kernel_id != Some(k.id) || !self.versions.get(&id).is_some_and(|v| v.installed) {
            return 0;
        }
        let dropped = k.drain_program(id.0, |_| {});
        if dropped > 0 {
            self.reports
                .push(Report::QueueDropped { id, calls: dropped });
        }
        dropped
    }
}

enum CutoverError {
    KernelRejected,
    TriggerRejected,
}

impl From<CutoverError> for SwitchError {
    fn from(e: CutoverError) -> Self {
        match e {
            CutoverError::KernelRejected => Self::KernelRejected,
            CutoverError::TriggerRejected => Self::TriggerRejected,
        }
    }
}

impl Drop for Deployer {
    fn drop(&mut self) {
        for v in self.versions.values_mut() {
            v.cancel.store(true, Ordering::Release);
            if let Some(thread) = v.thread.take() {
                // Build threads observe cancellation within one poll interval
                // and remove their temporary directory before exiting.
                let _ = thread.join();
            }
            v.io = None;
            v.worker = None;
        }
    }
}
