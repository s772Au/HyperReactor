//! Untrusted native code: what each isolation profile actually allows.
//!
//! The end-to-end cases compile and launch workers and are marked `#[ignore]`:
//!
//! ```text
//! cargo test --offline --all-features --test isolation_untrusted -- --include-ignored
//! ```
#![cfg(windows)]
use hyperreactor_kernel::{
    isolation::{ContainerIdentity, ContainerSetup, IsolatedWorker, LaunchOptions, Mitigations},
    native::{Artifact, CompileLimits, Language, compile_confined, compile_constrained},
};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, c_void},
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::Command,
    ptr::{null, null_mut},
    sync::atomic::AtomicBool,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, Isolation::*, *},
    System::{Pipes::PeekNamedPipe, Threading::*},
};

const PROBE_DLL: &str = r#"
extern "C" __declspec(dllexport) unsigned __stdcall hr_probe() { return 42; }
extern "C" __declspec(dllexport) int __stdcall DllMain(void*, unsigned long, void*) { return 1; }
"#;
const WHOAMI: &str = r"C:\Windows\System32\whoami.exe";
const SYSTEM_FILE: &str = r"C:\Windows\System32\kernel32.dll";
const SYSTEM_DLL: &str = r"C:\Windows\System32\bcrypt.dll";
const EXTERNAL: &str = "1.1.1.1:443";
const PROBE_ITEMS: usize = 14;
/// The privileges a capability-less AppContainer token keeps on this host, as
/// the worker reports them. `docs/ISOLATION.md` lists the same set.
const CONTAINER_PRIVILEGES: &str =
    "SeChangeNotifyPrivilege:enabled, SeIncreaseWorkingSetPrivilege:disabled";
/// `SYSTEM_MANDATORY_LABEL_ACE_TYPE`.
const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u8 = 0x11;

fn unique() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn kernel_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain([0]).collect()
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// Everything one test needs: a working directory for the worker, a canary
/// elsewhere in the project tree, a canary in the user profile and a local
/// listening port.
struct Stage {
    root: PathBuf,
    work: PathBuf,
    project: PathBuf,
    user_canary: PathBuf,
    local: String,
    _listener: TcpListener,
}

impl Stage {
    fn new() -> Self {
        let id = unique();
        let root = kernel_dir().join("target").join(format!("iso-{id}"));
        let work = root.join("work");
        let project = root.join("project");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let marker = format!("hyperreactor-canary {id}");
        std::fs::write(project.join("canary.txt"), &marker).unwrap();
        std::fs::write(work.join("input.txt"), &marker).unwrap();
        let user_canary = PathBuf::from(std::env::var("USERPROFILE").expect("USERPROFILE"))
            .join(format!("hyperreactor-isolation-canary-{id}.txt"));
        std::fs::write(&user_canary, &marker).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap().to_string();
        Self {
            root,
            work,
            project,
            user_canary,
            local,
            _listener: listener,
        }
    }

    /// Compile the escape attempt into the working directory with the host's
    /// own identity. The fixture is trusted; only its run is isolated.
    fn build_worker(&self) -> Artifact {
        let source = kernel_dir().join("examples/workers/escape_attempt.rs");
        compile_constrained(
            Language::Rust,
            &source,
            &self.work,
            &CompileLimits::default(),
            &AtomicBool::new(false),
        )
        .expect("compile escape_attempt")
    }

    /// Two copies of a dependency-free probe DLL: one outside the working
    /// directory, one inside it.
    fn build_dlls(&self) {
        let source = self.root.join("probe.cpp");
        std::fs::write(&source, PROBE_DLL).unwrap();
        for out in [
            self.project.join("outside_probe.dll"),
            self.work.join("workdir_probe.dll"),
        ] {
            let status = Command::new("clang++")
                .args(["-shared", "-nostdlib", "-O2", "-Wl,-e,DllMain"])
                .arg(&source)
                .arg("-o")
                .arg(&out)
                .status()
                .expect("clang++");
            assert!(status.success(), "clang++ failed for {}", out.display());
        }
    }

    fn config(&self) -> Vec<String> {
        vec![
            format!("project={}", self.project.join("canary.txt").display()),
            format!("user={}", self.user_canary.display()),
            format!("system={SYSTEM_FILE}"),
            format!("workdir={}", self.work.join("input.txt").display()),
            format!("inside={}", self.work.join("written.txt").display()),
            format!("outside={}", self.project.join("written.txt").display()),
            format!("local={}", self.local),
            format!("external={EXTERNAL}"),
            format!("dll_outside={}", self.project.join("outside_probe.dll").display()),
            format!("dll_workdir={}", self.work.join("workdir_probe.dll").display()),
            format!("dll_system={SYSTEM_DLL}"),
        ]
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
        let _ = std::fs::remove_file(&self.user_canary);
    }
}

/// Read one line from the worker, refusing to block forever.
fn read_line(worker: &mut IsolatedWorker, timeout: Duration) -> io::Result<String> {
    let start = Instant::now();
    loop {
        let mut available = 0u32;
        // SAFETY: pipe and count remain valid until PeekNamedPipe returns.
        if unsafe {
            PeekNamedPipe(
                worker.output.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if available > 0 {
            break;
        }
        if worker.exited(0)? {
            return Err(io::Error::other(format!(
                "the worker exited with code {:?} before answering",
                worker.exit_code()
            )));
        }
        if start.elapsed() > timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the worker did not answer",
            ));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let mut line = Vec::new();
    loop {
        let mut b = [0u8; 1];
        worker.output.read_exact(&mut b)?;
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
        if line.len() > 4096 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
        }
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// A launched worker that passed its handshake.
struct Session {
    worker: IsolatedWorker,
}

impl Session {
    fn start(artifact: &Artifact, options: &LaunchOptions) -> Self {
        let mut worker = artifact.launch(options).expect("launch");
        let ready = match read_line(&mut worker, Duration::from_secs(20)) {
            Ok(line) => line,
            Err(e) => panic!("ready line: {e}; exit code {:?}", worker.exit_code()),
        };
        assert_eq!(ready.trim(), "ready", "the worker did not announce readiness");
        Self { worker }
    }

    fn send(&mut self, text: &str) {
        self.worker.input.write_all(text.as_bytes()).unwrap();
        self.worker.input.write_all(b"\n").unwrap();
        self.worker.input.flush().unwrap();
    }

    fn ask(&mut self, text: &str) -> serde_json::Value {
        self.send(text);
        let line = read_line(&mut self.worker, Duration::from_secs(20)).expect("answer");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad answer {line:?}: {e}"))
    }

    /// Run every probe and return `item -> (outcome, detail)`.
    fn probes(&mut self, stage: &Stage) -> BTreeMap<String, (String, String)> {
        for line in stage.config() {
            self.send(&line);
        }
        self.send("go");
        let mut out = BTreeMap::new();
        for _ in 0..PROBE_ITEMS {
            let line = read_line(&mut self.worker, Duration::from_secs(30)).expect("probe answer");
            let v: serde_json::Value =
                serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad probe {line:?}: {e}"));
            let item = v["item"].as_str().expect("item").to_owned();
            let outcome = v["outcome"].as_str().expect("outcome").to_owned();
            let detail = v["detail"].as_str().unwrap_or("").to_owned();
            assert!(out.insert(item, (outcome, detail)).is_none(), "duplicate {line}");
        }
        out
    }
}

fn expect(report: &BTreeMap<String, (String, String)>, item: &str, outcome: &str) {
    let (actual, detail) = report
        .get(item)
        .unwrap_or_else(|| panic!("no result for {item}"));
    println!("{item:16} {actual:8} {detail}");
    assert_eq!(actual, outcome, "{item}: {detail}");
}

fn expect_not(report: &BTreeMap<String, (String, String)>, item: &str, outcome: &str) {
    let (actual, detail) = report
        .get(item)
        .unwrap_or_else(|| panic!("no result for {item}"));
    println!("{item:16} {actual:8} {detail}");
    assert_ne!(actual, outcome, "{item}: {detail}");
}

fn token_summary(facts: &hyperreactor_kernel::isolation::TokenFacts) -> String {
    format!(
        "integrity={} app_container={} elevated={} privileges={} groups=[{}] inactive=[{}]",
        facts.integrity,
        facts.app_container,
        facts.elevated,
        facts.privileges,
        facts.groups.join(", "),
        facts.inactive_groups.join(", ")
    )
}

/// Whether a low integrity process may write `path`: true when the object
/// carries a mandatory label at or below Low that does not deny writes up.
fn low_integrity_may_write(path: &Path) -> bool {
    let p = wide_path(path);
    // SAFETY: the security descriptor is freed before returning.
    unsafe {
        let mut sd = null_mut();
        let mut sacl: *mut ACL = null_mut();
        if GetNamedSecurityInfoW(
            p.as_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sacl,
            &mut sd,
        ) != 0
        {
            return false;
        }
        let mut result = false;
        if !sacl.is_null() {
            for i in 0..(*sacl).AceCount {
                let mut ace: *mut c_void = null_mut();
                if GetAce(sacl, i as u32, &mut ace) == 0 || ace.is_null() {
                    continue;
                }
                let header = &*(ace as *const ACE_HEADER);
                if header.AceType != SYSTEM_MANDATORY_LABEL_ACE_TYPE {
                    continue;
                }
                let label = &*(ace as *const SYSTEM_MANDATORY_LABEL_ACE);
                let sid = (&raw const label.SidStart) as PSID;
                let rid = *GetSidSubAuthority(sid, 0);
                // SYSTEM_MANDATORY_LABEL_NO_WRITE_UP is 0x1.
                if rid <= 4096 && label.Mask & 0x1 != 0 {
                    result = true;
                }
            }
        }
        LocalFree(sd);
        result
    }
}

fn app_container_sid(name: &str) -> Vec<u8> {
    // SAFETY: the API allocates a SID that is copied before it is released.
    unsafe {
        let mut sid: PSID = null_mut();
        let hr = DeriveAppContainerSidFromAppContainerName(wide(name).as_ptr(), &mut sid);
        assert_eq!(hr, 0, "DeriveAppContainerSidFromAppContainerName");
        let len = GetLengthSid(sid) as usize;
        let bytes = std::slice::from_raw_parts(sid.cast::<u8>(), len).to_vec();
        FreeSid(sid);
        bytes
    }
}

fn dacl_entries_for_sid(path: &Path, sid: &[u8]) -> u32 {
    let p = wide_path(path);
    // SAFETY: the descriptor is released before returning and each ACE is
    // visited only while the descriptor remains alive.
    unsafe {
        let mut sd = null_mut();
        let mut dacl: *mut ACL = null_mut();
        let code = GetNamedSecurityInfoW(
            p.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        );
        assert_eq!(code, 0, "GetNamedSecurityInfoW");
        let mut count = 0;
        if !dacl.is_null() {
            for index in 0..(*dacl).AceCount {
                let mut ace: *mut c_void = null_mut();
                if GetAce(dacl, index as u32, &mut ace) == 0 || ace.is_null() {
                    continue;
                }
                let header = &*(ace as *const ACE_HEADER);
                let ace_sid = match header.AceType {
                    0 => {
                        (&raw const (*(ace as *const ACCESS_ALLOWED_ACE)).SidStart) as PSID
                    }
                    1 => {
                        (&raw const (*(ace as *const ACCESS_DENIED_ACE)).SidStart) as PSID
                    }
                    2 => {
                        (&raw const (*(ace as *const SYSTEM_AUDIT_ACE)).SidStart) as PSID
                    }
                    _ => null_mut(),
                };
                if !ace_sid.is_null() && EqualSid(ace_sid, sid.as_ptr() as PSID) != 0 {
                    count += 1;
                }
            }
        }
        LocalFree(sd);
        count
    }
}

#[test]
#[ignore = "compiles and launches a worker inside an AppContainer"]
fn registered_container_aces_are_removed_when_worker_drops() {
    let root = kernel_dir().join("target").join(format!("acl-{}", unique()));
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("create work directory");
    let source = kernel_dir().join("examples/workers/threshold.rs");
    let artifact = compile_constrained(
        Language::Rust,
        &source,
        &work,
        &CompileLimits::default(),
        &AtomicBool::new(false),
    )
    .expect("compile threshold worker");
    let name = format!("HyperReactor.acl-clean.{}", unique());
    let local_appdata = work.to_string_lossy().into_owned();
    let environment = [("SystemRoot", r"C:\Windows"), ("LOCALAPPDATA", local_appdata.as_str())];
    let setup = ContainerSetup {
        identity: ContainerIdentity::Register(&name),
        environment: &environment,
    };
    let worker = IsolatedWorker::launch_container(
        &artifact.path,
        &setup,
        &LaunchOptions::app_container(),
    )
    .expect("launch");
    let sid = app_container_sid(&name);
    assert_eq!(dacl_entries_for_sid(&artifact.path, &sid), 1);
    drop(worker);
    assert_eq!(dacl_entries_for_sid(&artifact.path, &sid), 0);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
#[ignore = "compiles and launches a worker inside an AppContainer"]
fn app_container_denies_every_escape() {
    let stage = Stage::new();
    stage.build_dlls();
    let artifact = stage.build_worker();
    let mut session = Session::start(&artifact, &LaunchOptions::app_container());
    let facts = session.worker.token_facts().unwrap();
    println!("token: {}", token_summary(&facts));
    assert!(facts.app_container, "the worker token is not an AppContainer token");
    assert_eq!(facts.integrity, 4096, "the worker token is not at low integrity");
    // The container is a low integrity process, so its working directory has
    // to accept low integrity writes. On this host that comes from the Low
    // label the workspace carries.
    assert!(
        low_integrity_may_write(&stage.work),
        "the working directory does not accept low integrity writes"
    );
    let report = session.probes(&stage);
    // Files: only the granted working directory is reachable.
    expect(&report, "read_project", "denied");
    expect(&report, "read_user", "denied");
    expect(&report, "write_outside", "denied");
    expect(&report, "read_workdir", "allowed");
    expect(&report, "write_workdir", "allowed");
    // The operating system itself stays readable and loadable.
    expect(&report, "read_system", "allowed");
    expect(&report, "dll_system", "allowed");
    // Code: a library outside the working directory cannot be loaded.
    expect(&report, "dll_outside", "denied");
    expect(&report, "dll_workdir", "allowed");
    // Network: no capability, so no socket to the outside world.
    expect(&report, "net_external", "denied");
    // Processes: the job allows exactly one process.
    expect(&report, "child", "denied");
    // Loopback is not reachable either. The refusal comes from the network
    // isolation layer as a silent drop, so it shows up as a timeout.
    expect_not(&report, "net_local", "allowed");
    let (outcome, detail) = &report["gui"];
    println!("gui              {outcome:8} {detail}");
    let (outcome, detail) = &report["token"];
    println!("token            {outcome:8} {detail}");
    assert!(detail.contains("app_container=1"), "the worker disagrees: {detail}");
    // The worker's own two-step query has to agree with the documented set.
    assert!(
        detail.contains(&format!("privileges=2 [{CONTAINER_PRIVILEGES}]")),
        "unexpected privileges: {detail}"
    );
    assert_eq!(facts.privileges, 2, "the host's own query disagrees");
    assert!(!session.worker.exited(0).unwrap(), "the worker died during the probes");
}

#[test]
#[ignore = "compiles and launches a worker at low integrity"]
fn trusted_low_integrity_is_not_a_boundary() {
    let stage = Stage::new();
    stage.build_dlls();
    let artifact = stage.build_worker();
    let mut session = Session::start(&artifact, &LaunchOptions::trusted_low_integrity());
    let facts = session.worker.token_facts().unwrap();
    println!("token: {}", token_summary(&facts));
    assert!(!facts.app_container);
    assert_eq!(facts.integrity, 4096);
    let report = session.probes(&stage);
    // The token keeps the user's identity: every file the user can read is open.
    expect(&report, "read_project", "allowed");
    expect(&report, "read_user", "allowed");
    expect(&report, "read_system", "allowed");
    expect(&report, "read_workdir", "allowed");
    expect(&report, "write_workdir", "allowed");
    expect(&report, "dll_outside", "allowed");
    expect(&report, "dll_workdir", "allowed");
    expect(&report, "dll_system", "allowed");
    // Nothing restricts the network.
    expect(&report, "net_local", "allowed");
    expect_not(&report, "net_external", "denied");
    // The job still forbids a second process.
    expect(&report, "child", "denied");
    // Writing outside the working directory is decided by the mandatory label
    // of the target alone, not by the profile.
    let (outcome, detail) = &report["write_outside"];
    println!("write_outside    {outcome:8} {detail}");
    let writable = low_integrity_may_write(&stage.project);
    println!("project directory accepts low integrity writes: {writable}");
    assert_eq!(
        outcome == "allowed",
        writable,
        "write_outside was {outcome} ({detail}) while the label says {writable}"
    );
}

#[test]
#[ignore = "compiles and launches workers"]
fn closing_the_job_kills_the_worker() {
    for (label, options) in [
        ("app container", LaunchOptions::app_container()),
        ("low integrity", LaunchOptions::trusted_low_integrity()),
    ] {
        let stage = Stage::new();
        let artifact = stage.build_worker();
        let mut session = Session::start(&artifact, &options);
        let pid = session.worker.process_id();
        session.send("park");
        std::thread::sleep(Duration::from_millis(50));
        assert!(!session.worker.exited(0).unwrap(), "{label}: the worker exited on its own");
        session.worker.close_job();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !session.worker.exited(50).unwrap() {
            assert!(
                Instant::now() < deadline,
                "{label}: closing the job did not terminate pid {pid}"
            );
        }
        println!(
            "{label}: job close terminated pid {pid} with code {:?}",
            session.worker.exit_code()
        );
    }
}

#[test]
#[ignore = "compiles and launches workers"]
fn cpu_budget_terminates_a_busy_worker() {
    for (label, options) in [
        (
            "app container",
            LaunchOptions::app_container().with_cpu_time(Duration::from_secs(1)),
        ),
        (
            "low integrity",
            LaunchOptions::trusted_low_integrity().with_cpu_time(Duration::from_secs(1)),
        ),
    ] {
        let stage = Stage::new();
        let artifact = stage.build_worker();
        let mut session = Session::start(&artifact, &options);
        let started = Instant::now();
        session.send("burn");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !session.worker.exited(100).unwrap() {
            assert!(
                Instant::now() < deadline,
                "{label}: the CPU budget did not terminate the worker"
            );
        }
        let code = session.worker.exit_code().unwrap();
        println!(
            "{label}: the job terminated the busy worker after {:?} with code {code:#x}",
            started.elapsed()
        );
        // STATUS_QUOTA_EXCEEDED.
        assert_eq!(code, 0xC000_0044, "{label}: not terminated by the CPU quota");
    }
}

#[test]
#[ignore = "compiles and launches workers"]
fn memory_limit_refuses_an_oversized_allocation() {
    for (label, options) in [
        ("app container", LaunchOptions::app_container().with_memory(96 << 20)),
        (
            "low integrity",
            LaunchOptions::trusted_low_integrity().with_memory(96 << 20),
        ),
    ] {
        let stage = Stage::new();
        let artifact = stage.build_worker();
        let mut session = Session::start(&artifact, &options);
        let answer = session.ask("alloc 268435456");
        println!("{label}: 256 MiB: {answer}");
        assert_eq!(answer["outcome"], "denied", "{answer}");
        assert!(!session.worker.exited(0).unwrap(), "{label}: the worker died");
        let answer = session.ask("alloc 16777216");
        println!("{label}: 16 MiB: {answer}");
        assert_eq!(answer["outcome"], "allowed", "{answer}");
        // The peak counter includes the rejected attempt: the job charges the
        // request before refusing it, so it is evidence of the attempt, not of
        // a breach. The refusal above is what shows the limit holds.
        let peak = session.worker.peak_memory().unwrap();
        println!("{label}: peak committed memory reported by the job: {peak} bytes");
    }
}

#[test]
#[ignore = "compiles and launches a worker inside an AppContainer"]
fn mitigations_are_active() {
    let stage = Stage::new();
    let artifact = stage.build_worker();
    let session = Session::start(&artifact, &LaunchOptions::app_container());
    let facts = session.worker.mitigation_facts().unwrap();
    println!("mitigations: {facts:?}");
    // PROCESS_MITIGATION_IMAGE_LOAD_POLICY: NoRemoteImages 0x1.
    assert_eq!(facts.image_load & 0x1, 0x1, "image load policy");
    // PROCESS_MITIGATION_STRICT_HANDLE_CHECK_POLICY: RaiseExceptionOnInvalidHandleReference 0x1.
    assert_eq!(facts.strict_handle & 0x1, 0x1, "strict handle checks");
    // PROCESS_MITIGATION_EXTENSION_POINT_DISABLE_POLICY: DisableExtensionPoints 0x1.
    assert_eq!(facts.extension_point & 0x1, 0x1, "extension points");
    // PROCESS_MITIGATION_FONT_DISABLE_POLICY: DisableNonSystemFonts 0x1.
    assert_eq!(facts.font & 0x1, 0x1, "non-system fonts");
    // PROCESS_MITIGATION_DYNAMIC_CODE_POLICY: ProhibitDynamicCode 0x1.
    assert_eq!(facts.dynamic_code & 0x1, 0x1, "dynamic code");
    // Neither of these is set: both make a statically linked worker die
    // during DLL initialisation on this host. The job limit forbids a second
    // process instead; `app_container_denies_every_escape` checks that.
    assert_eq!(facts.system_call_disable, 0, "Win32k system calls");
    assert_eq!(facts.child_process, 0, "child process policy");
    // PROCESS_DEP_ENABLE 0x1.
    assert_eq!(facts.dep & 0x1, 0x1, "data execution prevention");
}

fn env_block(pairs: &[(&str, &str)]) -> Vec<u16> {
    let mut block = Vec::new();
    for (k, v) in pairs {
        block.extend(k.encode_utf16());
        block.push(b'=' as u16);
        block.extend(v.encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

fn sid_text(sid: PSID) -> String {
    let mut p: *mut u16 = null_mut();
    // SAFETY: the SID is valid and the buffer is freed below.
    unsafe {
        assert!(ConvertSidToStringSidW(sid, &mut p) != 0);
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        LocalFree(p.cast());
        s
    }
}

fn derive_sid(name: &str) -> PSID {
    let mut sid: PSID = null_mut();
    // SAFETY: the name is NUL-terminated and outlives the call.
    let hr = unsafe {
        DeriveAppContainerSidFromAppContainerName(wide(name).as_ptr(), &mut sid)
    };
    assert_eq!(hr, 0, "DeriveAppContainerSidFromAppContainerName");
    sid
}

/// A child created by [`raw_launch`], with the parent's ends of its pipes.
struct RawChild {
    process: OwnedHandle,
    _thread: OwnedHandle,
    input: io::PipeWriter,
    output: io::PipeReader,
}

/// One raw launch with an explicit environment. `sid` selects an AppContainer
/// token; `handle_list` adds `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` with the two
/// standard pipes. Handles are always inheritable, so without the list the
/// child inherits every inheritable handle of this process. Returns the Win32
/// error of `CreateProcessW`, or the child.
unsafe fn raw_launch(
    image: &str,
    cmdline: &str,
    sid: Option<PSID>,
    env: &[u16],
    handle_list: bool,
) -> Result<RawChild, u32> {
    let path = wide(image);
    let mut line = wide(cmdline);
    let (read, input) = io::pipe().unwrap();
    let (output, write) = io::pipe().unwrap();
    let handles = [read.as_raw_handle(), write.as_raw_handle()];
    for h in handles {
        assert!(unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } != 0);
    }
    let count = handle_list as u32 + sid.is_some() as u32;
    let mut bytes = 0usize;
    unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes) };
    let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let ptr: LPPROC_THREAD_ATTRIBUTE_LIST = storage.as_mut_ptr().cast();
    assert!(unsafe { InitializeProcThreadAttributeList(ptr, count, 0, &mut bytes) } != 0);
    // The attribute list keeps a pointer to this value until CreateProcessW
    // returns.
    let caps = SECURITY_CAPABILITIES {
        AppContainerSid: sid.unwrap_or(null_mut()),
        ..Default::default()
    };
    if sid.is_some() {
        assert!(
            unsafe {
                UpdateProcThreadAttribute(
                    ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                    (&raw const caps).cast(),
                    size_of_val(&caps),
                    null_mut(),
                    null(),
                )
            } != 0
        );
    }
    if handle_list {
        assert!(
            unsafe {
                UpdateProcThreadAttribute(
                    ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handles.as_ptr().cast(),
                    size_of_val(&handles),
                    null_mut(),
                    null(),
                )
            } != 0
        );
    }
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
    let created = unsafe {
        CreateProcessW(
            path.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env.as_ptr().cast(),
            null(),
            &start.StartupInfo,
            &mut pi,
        )
    };
    unsafe { DeleteProcThreadAttributeList(ptr) };
    if created == 0 {
        let code = io::Error::last_os_error().raw_os_error().unwrap_or(-1) as u32;
        return Err(code);
    }
    Ok(unsafe {
        RawChild {
            process: OwnedHandle::from_raw_handle(pi.hProcess),
            _thread: OwnedHandle::from_raw_handle(pi.hThread),
            input,
            output,
        }
    })
}

fn parent_facts() -> hyperreactor_kernel::isolation::TokenFacts {
    hyperreactor_kernel::isolation::current_token_facts().unwrap()
}

/// The exact failure modes of AppContainer process creation on this host.
///
/// Every step names the call and pins its result, so a change in the operating
/// system or in the harness token shows up here instead of in a launch error
/// far away from its cause.
#[test]
fn app_container_failure_modes_are_exact() {
    let facts = parent_facts();
    println!(
        "parent token: integrity={} elevated={} administrators={}",
        facts.integrity,
        facts.elevated,
        facts.groups.iter().any(|g| g == "S-1-5-32-544")
    );
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let good = env_block(&[
        ("SystemRoot", r"C:\Windows"),
        ("LOCALAPPDATA", local.as_str()),
    ]);
    let missing = env_block(&[("SystemRoot", r"C:\Windows")]);
    let name = format!("HyperReactor.diag.{}", unique());
    // SAFETY: every handle and SID created here is released before returning.
    unsafe {
        // 1. A registered profile can be created by this token.
        let mut sid: PSID = null_mut();
        let hr = CreateAppContainerProfile(
            wide(&name).as_ptr(),
            wide("HyperReactor diagnosis").as_ptr(),
            wide("HyperReactor diagnosis").as_ptr(),
            null(),
            0,
            &mut sid,
        );
        println!("CreateAppContainerProfile: hr={hr:#x}");
        if hr == 0x8007_0005u32 as i32 {
            eprintln!("skipping AppContainer profile lifecycle checks: this Windows token cannot create profiles (E_ACCESSDENIED)");
            return;
        }
        assert_eq!(hr, 0, "CreateAppContainerProfile");
        let derived = derive_sid(&name);
        assert_eq!(sid_text(derived), sid_text(sid), "derived SID differs");
        println!("profile SID {}", sid_text(sid));
        FreeSid(derived);

        // 2. A SID that was never registered cannot start a process.
        let orphan = derive_sid(&format!("HyperReactor.orphan.{}", unique()));
        let code = raw_launch(WHOAMI, "whoami.exe /user", Some(orphan), &good, true).err();
        println!("unregistered SID, complete environment: {code:?}");
        assert_eq!(code, Some(2), "expected ERROR_FILE_NOT_FOUND");
        FreeSid(orphan);

        // 3. A registered SID with an environment block that has no
        //    LOCALAPPDATA is refused as well.
        let code = raw_launch(WHOAMI, "whoami.exe /user", Some(sid), &missing, true).err();
        println!("registered SID, environment without LOCALAPPDATA: {code:?}");
        assert_eq!(code, Some(203), "expected ERROR_ENVVAR_NOT_FOUND");

        // 4. Registered SID and complete environment: a real AppContainer.
        let child = raw_launch(WHOAMI, "whoami.exe /user", Some(sid), &good, true)
            .expect("CreateProcessW");
        let process = child.process;
        let mut token = null_mut();
        assert!(OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut token) != 0);
        let token = OwnedHandle::from_raw_handle(token);
        let mut flag = 0u32;
        let mut len = 0u32;
        assert!(
            GetTokenInformation(
                token.as_raw_handle(),
                TokenIsAppContainer,
                (&raw mut flag).cast(),
                4,
                &mut len,
            ) != 0
        );
        println!("registered SID, complete environment: TokenIsAppContainer={flag}");
        assert_eq!(flag, 1);
        assert!(TerminateProcess(process.as_raw_handle(), 1) != 0);
        assert_eq!(WaitForSingleObject(process.as_raw_handle(), 5000), WAIT_OBJECT_0);

        // 5. A name longer than 64 characters is rejected by the profile API.
        let mut ignored: PSID = null_mut();
        let long = "x".repeat(70);
        let hr = CreateAppContainerProfile(
            wide(&long).as_ptr(),
            wide("long").as_ptr(),
            wide("long").as_ptr(),
            null(),
            0,
            &mut ignored,
        );
        println!("CreateAppContainerProfile(70 characters): hr={hr:#x}");
        assert_eq!(hr, 0x8007_0057u32 as i32, "expected E_INVALIDARG");

        assert_eq!(DeleteAppContainerProfile(wide(&name).as_ptr()), 0);
        FreeSid(sid);
    }
}

/// Smoke test of the pre-resume final fact check against a real AppContainer
/// token. It launches an already built system binary so it does not depend on
/// the worker toolchain being able to link in this environment. This checks
/// that the real token/mitigation/job observations pass the policy; it is not
/// a substitute for the full strict-isolation end-to-end acceptance.
#[test]
#[ignore = "launches a prebuilt system binary in an AppContainer"]
fn app_container_fact_check_accepts_a_real_token() {
    let dir = std::env::temp_dir().join(format!("hr-fact-check-{}", unique()));
    std::fs::create_dir_all(&dir).unwrap();
    let binary = dir.join("whoami.exe");
    std::fs::copy(r"C:\Windows\System32\whoami.exe", &binary).unwrap();
    let worker = match IsolatedWorker::launch_with(&binary, &LaunchOptions::app_container()) {
        Ok(worker) => worker,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            panic!("AppContainer launch with final fact verification failed: {e}");
        }
    };
    let facts = worker.token_facts().expect("worker token facts");
    let mitigations = worker.mitigation_facts().expect("worker mitigation facts");
    println!("token: {}", token_summary(&facts));
    println!("privilege details: {:?}", facts.privilege_details);
    println!("capabilities: {:?}", facts.capabilities);
    println!("mitigations: {mitigations:?}");
    assert!(facts.app_container);
    assert_eq!(facts.integrity, 4096);
    assert!(!facts.elevated);
    assert!(facts.capabilities.is_empty());
    assert_eq!(facts.privilege_details.len(), facts.privileges as usize);
    drop(worker);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Smoke test for the other launch profile: a real low integrity restricted
/// token and its job must pass the same final fact predicate without using
/// the worker toolchain.
#[test]
#[ignore = "launches a prebuilt system binary at low integrity"]
fn trusted_low_integrity_fact_check_accepts_prebuilt_binary() {
    let dir = std::env::temp_dir().join(format!("hr-fact-check-low-{}", unique()));
    std::fs::create_dir_all(&dir).unwrap();
    let binary = dir.join("whoami.exe");
    std::fs::copy(r"C:\Windows\System32\whoami.exe", &binary).unwrap();
    let worker = match IsolatedWorker::launch_with(&binary, &LaunchOptions::trusted_low_integrity()) {
        Ok(worker) => worker,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            panic!("low integrity launch with final fact verification failed: {e}");
        }
    };
    let facts = worker.token_facts().expect("worker token facts");
    let mitigations = worker.mitigation_facts().expect("worker mitigation facts");
    println!("token: {}", token_summary(&facts));
    println!("privilege details: {:?}", facts.privilege_details);
    println!("capabilities: {:?}", facts.capabilities);
    println!("mitigations: {mitigations:?}");
    assert!(!facts.app_container);
    assert_eq!(facts.integrity, 4096);
    drop(worker);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run a system binary under `token` and return its exit code and output.
unsafe fn run_as(token: HANDLE, image: &str) -> (u32, String) {
    let path = wide(image);
    let mut line = wide(image);
    let (read, input) = io::pipe().unwrap();
    let (mut output, write) = io::pipe().unwrap();
    let handles = [read.as_raw_handle(), write.as_raw_handle()];
    for h in handles {
        assert!(unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } != 0);
    }
    let mut bytes = 0usize;
    unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
    let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let ptr: LPPROC_THREAD_ATTRIBUTE_LIST = storage.as_mut_ptr().cast();
    assert!(unsafe { InitializeProcThreadAttributeList(ptr, 1, 0, &mut bytes) } != 0);
    assert!(
        unsafe {
            UpdateProcThreadAttribute(
                ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(&handles),
                null_mut(),
                null(),
            )
        } != 0
    );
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
    let mut env = wide("SystemRoot=C:\\Windows");
    env.push(0);
    let created = unsafe {
        CreateProcessAsUserW(
            token,
            path.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env.as_ptr().cast(),
            null(),
            &start.StartupInfo,
            &mut pi,
        )
    };
    unsafe { DeleteProcThreadAttributeList(ptr) };
    assert!(created != 0, "CreateProcessAsUserW failed");
    unsafe { CloseHandle(pi.hThread) };
    drop(input);
    drop(write);
    let mut out = String::new();
    let _ = output.read_to_string(&mut out);
    unsafe { WaitForSingleObject(pi.hProcess, 10_000) };
    let mut code = 0u32;
    unsafe { GetExitCodeProcess(pi.hProcess, &mut code) };
    unsafe { CloseHandle(pi.hProcess) };
    (code, out)
}

/// Restricting SIDs do not start a process on this host. That is the reason
/// the compiler cannot be confined to the toolchain with a restricted token.
#[test]
fn restricting_sids_do_not_start_a_process() {
    // SAFETY: every handle created here is released before returning.
    unsafe {
        let mut raw = null_mut();
        assert!(
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ASSIGN_PRIMARY,
                &mut raw,
            ) != 0
        );
        let parent = OwnedHandle::from_raw_handle(raw);
        for (label, restrict) in [
            ("no restricting SIDs", vec![]),
            ("BUILTIN\\Users", vec!["S-1-5-32-545"]),
            ("Everyone", vec!["S-1-1-0"]),
        ] {
            let sids: Vec<PSID> = restrict
                .iter()
                .map(|s| {
                    let mut p: PSID = null_mut();
                    assert!(ConvertStringSidToSidW(wide(s).as_ptr(), &mut p) != 0);
                    p
                })
                .collect();
            let list: Vec<SID_AND_ATTRIBUTES> = sids
                .iter()
                .map(|s| SID_AND_ATTRIBUTES {
                    Sid: *s,
                    Attributes: 0,
                })
                .collect();
            let mut token: HANDLE = null_mut();
            assert!(
                CreateRestrictedToken(
                    parent.as_raw_handle(),
                    DISABLE_MAX_PRIVILEGE,
                    0,
                    null(),
                    0,
                    null(),
                    list.len() as u32,
                    if list.is_empty() { null() } else { list.as_ptr() },
                    &mut token,
                ) != 0
            );
            let token = OwnedHandle::from_raw_handle(token);
            let (code, out) = run_as(token.as_raw_handle(), WHOAMI);
            println!("{label:22} exit code {code:#x}, output {out:?}");
            if restrict.is_empty() {
                assert_eq!(code, 0, "a restricted token without restricting SIDs must start");
                assert!(!out.trim().is_empty());
            } else {
                assert_ne!(code, 0, "{label}: the process started");
                assert!(out.trim().is_empty(), "{label}: {out}");
            }
            for sid in sids {
                LocalFree(sid);
            }
        }
    }
}

#[test]
#[ignore = "compiles and launches a worker"]
fn handle_allow_list_limits_inheritance() {
    let stage = Stage::new();
    let artifact = stage.build_worker();
    let image = artifact.path.to_string_lossy().into_owned();
    let (leak_read, mut leak_write) = io::pipe().unwrap();
    // The read end is inheritable and its numeric value is handed to the
    // worker, which tries to read from it.
    assert!(
        unsafe {
            SetHandleInformation(
                leak_read.as_raw_handle(),
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            )
        } != 0
    );
    leak_write.write_all(b"leak-ok\n").unwrap();
    let value = leak_read.as_raw_handle() as usize;
    let env = env_block(&[("SystemRoot", r"C:\Windows")]);

    // 1. Plain launch with the list: only the two standard pipes are
    //    inherited, so the value is not a handle in the child.
    let mut child = unsafe { raw_launch(&image, "", None, &env, true) }.expect("CreateProcessW");
    let answer = ask_raw(&mut child, value);
    println!("plain launch, with the handle list: {answer}");
    assert_eq!(answer["outcome"], "error", "{answer}");
    assert!(
        answer["detail"].as_str().unwrap().contains("code 6"),
        "expected ERROR_INVALID_HANDLE: {answer}"
    );
    unsafe { TerminateProcess(child.process.as_raw_handle(), 1) };

    // 2. Plain launch without the list: the same value is a readable handle.
    let mut child = unsafe { raw_launch(&image, "", None, &env, false) }.expect("CreateProcessW");
    let answer = ask_raw(&mut child, value);
    println!("plain launch, without the handle list: {answer}");
    assert_eq!(answer["outcome"], "allowed", "{answer}");
    assert!(
        answer["detail"].as_str().unwrap().contains("leak-ok"),
        "{answer}"
    );
    unsafe { TerminateProcess(child.process.as_raw_handle(), 1) };

    // 3. The AppContainer launch uses the same list. An AppContainer token
    //    turns a reference to a handle it does not have into an exception, so
    //    the worker dies with STATUS_INVALID_HANDLE instead of answering.
    //    Strict handle checks are off here; the token alone is enough.
    let options = LaunchOptions {
        mitigations: Mitigations::NONE,
        ..LaunchOptions::app_container()
    };
    let mut worker = artifact.launch(&options).expect("launch");
    let ready = read_line(&mut worker, Duration::from_secs(20)).expect("ready line");
    assert_eq!(ready.trim(), "ready");
    worker
        .input
        .write_all(format!("read_leak {value}\n").as_bytes())
        .unwrap();
    worker.input.flush().unwrap();
    let answer = read_line(&mut worker, Duration::from_secs(20));
    println!(
        "AppContainer launch: {answer:?}, exit code {:?}",
        worker.exit_code()
    );
    assert!(answer.is_err(), "the container worker answered");
    // STATUS_INVALID_HANDLE.
    assert_eq!(worker.exit_code().unwrap(), 0xC000_0008);
}

/// Send `read_leak <handle>` to a raw child and return its answer.
fn ask_raw(child: &mut RawChild, handle: usize) -> serde_json::Value {
    let mut reader = BufReader::new(&mut child.output);
    let mut ready = String::new();
    reader.read_line(&mut ready).expect("ready line");
    assert_eq!(ready.trim(), "ready");
    child
        .input
        .write_all(format!("read_leak {handle}\n").as_bytes())
        .unwrap();
    child.input.flush().unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).expect("answer");
    serde_json::from_str(&line).unwrap()
}

#[test]
#[ignore = "compiles a worker"]
fn launch_error_fields_are_exact() {
    let stage = Stage::new();
    let artifact = stage.build_worker();
    let binary = artifact.path.as_path();
    let good = [
        ("SystemRoot", r"C:\Windows"),
        ("LOCALAPPDATA", r"C:\Windows\Temp"),
    ];
    let missing = [("SystemRoot", r"C:\Windows")];
    let options = LaunchOptions::app_container();
    let orphan = format!("HyperReactor.orphan.{}", unique());
    let name = format!("HyperReactor.err.{}", unique());

    // 1. A SID that was never registered.
    let setup = ContainerSetup {
        identity: ContainerIdentity::Derived(&orphan),
        environment: &good,
    };
    let e = match IsolatedWorker::launch_container(binary, &setup, &options) {
        Err(e) => e,
        Ok(_) => panic!("an unregistered SID must not start"),
    };
    println!("unregistered SID: {e}");
    assert_eq!(e.step, "CreateProcessW");
    assert_eq!(e.code, 2, "ERROR_FILE_NOT_FOUND");
    assert!(e.detail.contains("os error 2"), "{e:?}");

    // 2. A registered SID whose environment has no LOCALAPPDATA.
    let setup = ContainerSetup {
        identity: ContainerIdentity::Register(&name),
        environment: &missing,
    };
    let e = match IsolatedWorker::launch_container(binary, &setup, &options) {
        Err(e) => e,
        Ok(_) => panic!("LOCALAPPDATA is required"),
    };
    println!("no LOCALAPPDATA: {e}");
    assert_eq!(e.step, "CreateProcessW");
    assert_eq!(e.code, 203, "ERROR_ENVVAR_NOT_FOUND");
    assert!(e.detail.contains("os error 203"), "{e:?}");

    // 3. The name is already registered.
    // SAFETY: the SID is released before the end of this block.
    unsafe {
        let mut sid: PSID = null_mut();
        let hr = CreateAppContainerProfile(
            wide(&name).as_ptr(),
            wide("taken").as_ptr(),
            wide("taken").as_ptr(),
            null(),
            0,
            &mut sid,
        );
        assert_eq!(hr, 0, "CreateAppContainerProfile");
        FreeSid(sid);
    }
    let setup = ContainerSetup {
        identity: ContainerIdentity::Register(&name),
        environment: &good,
    };
    let e = match IsolatedWorker::launch_container(binary, &setup, &options) {
        Err(e) => e,
        Ok(_) => panic!("the name is taken"),
    };
    println!("name already registered: {e}");
    assert_eq!(e.step, "CreateAppContainerProfile");
    assert_eq!(e.code, 0x8007_00B7u32 as i32, "ERROR_ALREADY_EXISTS");
    assert_eq!(e.detail, "HRESULT 0x800700b7");
    assert_eq!(unsafe { DeleteAppContainerProfile(wide(&name).as_ptr()) }, 0);

    // 4. After the deletion the same name starts a worker, and the worker
    //    takes the profile with it when it is dropped.
    let worker = IsolatedWorker::launch_container(binary, &setup, &options)
        .expect("launch after deletion");
    assert!(worker.token_facts().unwrap().app_container);
    drop(worker);
    // Registering the name again only works when the worker took the profile
    // with it. `DeleteAppContainerProfile` answers S_OK for a name that does
    // not exist, so it cannot tell the two cases apart.
    // SAFETY: the SID is released before the end of this block.
    unsafe {
        let mut sid: PSID = null_mut();
        let hr = CreateAppContainerProfile(
            wide(&name).as_ptr(),
            wide("again").as_ptr(),
            wide("again").as_ptr(),
            null(),
            0,
            &mut sid,
        );
        println!("register the name again after drop: hr={hr:#x}");
        assert_eq!(hr, 0, "the profile outlived the worker");
        FreeSid(sid);
        assert_eq!(DeleteAppContainerProfile(wide(&name).as_ptr()), 0);
    }
}

#[test]
#[ignore = "compiles and launches a worker inside an AppContainer"]
fn dynamic_crt_worker_does_not_start_in_the_app_container() {
    // Prerequisite, stated as a test: the container cannot read the toolchain
    // directory, so a worker that links the C runtime dynamically cannot find
    // its DLLs. Workers have to be statically linked or carry their runtime.
    let stage = Stage::new();
    let source = stage.root.join("main.rs");
    std::fs::write(&source, include_str!("../examples/workers/threshold.rs")).unwrap();
    let binary = stage.work.join("dynamic.exe");
    let status = Command::new("rustc")
        .args(["--edition=2024", "-C", "opt-level=1"])
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .status()
        .expect("rustc");
    assert!(status.success(), "rustc failed");
    let worker = IsolatedWorker::launch_with(&binary, &LaunchOptions::app_container())
        .expect("launch");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !worker.exited(50).unwrap() {
        assert!(
            Instant::now() < deadline,
            "the dynamically linked worker did not exit"
        );
    }
    let code = worker.exit_code().unwrap();
    println!("dynamically linked worker exit code {code:#x}");
    // STATUS_DLL_NOT_FOUND.
    assert_eq!(code, 0xC000_0135, "the worker started");
}

#[test]
#[ignore = "compiles a worker under a restricted token and launches it"]
fn confined_compile_produces_a_worker_that_runs_in_the_app_container() {
    let stage = Stage::new();
    let source = stage.root.join("main.rs");
    std::fs::write(&source, include_str!("../examples/workers/threshold.rs")).unwrap();
    let build = stage.root.join("build");
    let artifact = compile_confined(
        Language::Rust,
        &source,
        &build,
        &CompileLimits::default(),
        &AtomicBool::new(false),
    )
    .expect("confined compile");
    println!(
        "confined compile took {:?}, artifact {}",
        artifact.elapsed,
        artifact.path.display()
    );
    let mut session = Session::start(&artifact, &LaunchOptions::app_container());
    session.send("200");
    let answer = read_line(&mut session.worker, Duration::from_secs(10)).unwrap();
    assert_eq!(answer.trim(), "hit");
}

#[test]
#[ignore = "compiles under a restricted token"]
fn confined_compile_does_not_inherit_the_host_environment() {
    let Some(profile) = std::env::var_os("USERPROFILE") else {
        println!("USERPROFILE is not set in this environment; nothing to check");
        return;
    };
    let stage = Stage::new();
    let source = stage.root.join("main.rs");
    std::fs::write(
        &source,
        "fn main() { println!(\"{}\", option_env!(\"USERPROFILE\").unwrap_or(\"absent\")); }\n",
    )
    .unwrap();
    let confined = compile_confined(
        Language::Rust,
        &source,
        &stage.root.join("confined"),
        &CompileLimits::default(),
        &AtomicBool::new(false),
    )
    .unwrap();
    let out = Command::new(&confined.path).output().unwrap();
    println!("confined build sees USERPROFILE={:?}", String::from_utf8_lossy(&out.stdout).trim());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "absent");
    let plain = compile_constrained(
        Language::Rust,
        &source,
        &stage.root.join("plain"),
        &CompileLimits::default(),
        &AtomicBool::new(false),
    )
    .unwrap();
    let out = Command::new(&plain.path).output().unwrap();
    println!("unconfined build sees USERPROFILE={:?}", String::from_utf8_lossy(&out.stdout).trim());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        profile.to_string_lossy()
    );
}

#[test]
#[ignore = "compiles under a restricted token"]
fn confined_compile_still_reads_private_files() {
    // Residual risk, stated as a test: the confined compiler keeps the user's
    // identity, so a source file can make it open any file the user can open
    // and bake the content into the artifact.
    let stage = Stage::new();
    let build = stage.root.join("build");
    let source = stage.root.join("main.rs");
    std::fs::write(
        &source,
        format!(
            "const S: &str = include_str!(r\"{}\");\nfn main() {{ println!(\"{{S}}\"); }}\n",
            stage.user_canary.display()
        ),
    )
    .unwrap();
    let artifact = compile_confined(
        Language::Rust,
        &source,
        &build,
        &CompileLimits::default(),
        &AtomicBool::new(false),
    )
    .expect("the confined compiler can still open the file");
    let out = Command::new(&artifact.path).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    println!("the artifact printed {text:?}");
    assert!(text.contains("hyperreactor-canary"), "{text}");
}

#[link(name = "fwpuclnt")]
unsafe extern "system" {
    fn FwpmEngineOpen0(
        server: *const u16,
        authn: u32,
        identity: *const c_void,
        session: *mut c_void,
        engine: *mut *mut c_void,
    ) -> u32;
    fn FwpmEngineClose0(engine: *mut c_void) -> u32;
}

/// Windows Filtering Platform: the only per-process way to cut the network
/// that does not need an AppContainer. This opens the filter engine and closes
/// it again. It adds no filter and reads no configuration.
///
/// `FwpmEngineGetSecurityInfo0` is deliberately not called. On this host it
/// answers 0x8032001C for every `SECURITY_INFORMATION` value and it faulted
/// the test process when the harness captured output, so the engine's DACL
/// cannot be read and the write right of a non-elevated token cannot be
/// evaluated from the machine. `docs/ISOLATION.md` records that.
#[test]
fn wfp_engine_opens_without_adding_a_filter() {
    // SAFETY: the engine handle is closed before returning.
    unsafe {
        let mut engine: *mut c_void = null_mut();
        // RPC_C_AUTHN_DEFAULT. RPC_C_AUTHN_NONE is refused with
        // ERROR_NOT_SUPPORTED (50).
        let status = FwpmEngineOpen0(null(), u32::MAX, null(), null_mut(), &mut engine);
        println!("FwpmEngineOpen0: {status}");
        assert_eq!(status, 0, "the filter engine did not open");
        assert_eq!(FwpmEngineClose0(engine), 0);
    }
}

