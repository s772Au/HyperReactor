//! T-MP1: controlled deployment lifecycle of managed programs.
//!
//! On Windows all tests in this file run by default. Tests that compile or
//! launch reviewed Windows workers are `#[cfg(windows)]` and have no `#[ignore]`;
//! they work under a normally writable TEMP with `rustc` on PATH, without an
//! external `icacls`/TEMP override (the formal deploy path Low-labels only its
//! own fresh staging/TrustedLowIntegrity version dirs). Non-Windows omits those
//! worker tests. Assertions and original generous limits are unchanged; eight
//! wall-clock/quota-sensitive cases are documented in docs/MANAGED.md.
//!
//! Fixtures come from `kernel/examples/workers/`. Behaviours the shipped
//! fixtures do not cover (a version marker, a crashing worker, slow and
//! oversized replies, a spinning worker, a failing build) use the small
//! trusted sources defined below.
#[cfg(windows)]
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights, Turn,
    managed::*,
    native::Language,
    programs::{Invocation, Limits, Policy},
    signals::{Poll, Reply},
    triggers::{Event, Source, Target, Trigger},
};
#[cfg(windows)]
use serde_json::{Value, json};
use hyperreactor_kernel::native::{Sha256, hex, sha256, sha256_file};
#[cfg(windows)]
use std::time::Instant;
use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(windows)]
const THRESHOLD: &str = include_str!("../examples/workers/threshold.rs");
#[cfg(windows)]
const THRESHOLD_CPP: &str = include_str!("../examples/workers/threshold.cpp");
#[cfg(windows)]
const NONCOOPERATIVE: &str = include_str!("../examples/workers/noncooperative.rs");

/// Same protocol as `threshold.rs` with a version marker in every reply.
#[cfg(windows)]
const V2: &str = r#"
use std::io::{self,BufRead,Write};
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(n)=line.parse::<u32>() else {break;};
        writeln!(out,"v2:{}",if n>=128 {"hit"}else {"idle"}).unwrap();
        out.flush().unwrap();
    }
}
"#;

/// Exits with code 3 when it receives the event 666.
#[cfg(windows)]
const CRASH: &str = r#"
use std::io::{self,BufRead,Write};
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        if line.trim()=="666" { std::process::exit(3); }
        writeln!(out,"alive:{}",line.trim()).unwrap();
        out.flush().unwrap();
    }
}
"#;

/// Sleeps for as many milliseconds as the event number, then replies in order.
#[cfg(windows)]
const SLOW: &str = r#"
use std::io::{self,BufRead,Write};
use std::time::Duration;
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let n:u64=line.trim().parse().unwrap_or(0);
        std::thread::sleep(Duration::from_millis(n));
        writeln!(out,"done:{n}").unwrap();
        out.flush().unwrap();
    }
}
"#;

/// Replies to event 1 with a 4096-byte line.
#[cfg(windows)]
const TALKATIVE: &str = r#"
use std::io::{self,BufRead,Write};
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        if line.trim()=="1" { writeln!(out,"{}", "x".repeat(4096)).unwrap(); }
        else { writeln!(out,"short").unwrap(); }
        out.flush().unwrap();
    }
}
"#;

/// Never replies to event 1: it spins instead.
#[cfg(windows)]
const SPIN: &str = r#"
use std::io::{self,BufRead,Write};
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        if line.trim()=="1" { loop { std::hint::spin_loop(); } }
        writeln!(out,"ok:{}",line.trim()).unwrap();
        out.flush().unwrap();
    }
}
"#;

/// Tries to reserve 64 MiB for event 1 and reports whether the job allowed it.
#[cfg(windows)]
const HUNGRY: &str = r#"
use std::io::{self,BufRead,Write};
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        if line.trim()=="1" {
            let mut v: Vec<u8> = Vec::new();
            if v.try_reserve_exact(64 << 20).is_err() { writeln!(out,"denied").unwrap(); }
            else { v.resize(64 << 20, 1); writeln!(out,"granted").unwrap(); }
        } else { writeln!(out,"ok").unwrap(); }
        out.flush().unwrap();
    }
}
"#;

#[cfg(windows)]
const BROKEN: &str = "fn main() { let _: u32 = \"not a number\"; }\n";

/// A valid program that takes several seconds to optimise.
#[cfg(windows)]
fn slow_source() -> String {
    let mut source = String::from("fn main(){}\n");
    for i in 0..3000 {
        source.push_str(&format!(
            "#[inline(never)] pub fn f{i}(x: u64) -> u64 {{ let a = x.wrapping_mul({i}).rotate_left({}); let b = f{i}t(a); a ^ b }}\n\
             #[inline(never)] pub fn f{i}t(x: u64) -> u64 {{ x.wrapping_add({i}).rotate_right(7) ^ (x >> 3) }}\n",
            i % 61
        ));
    }
    source
}

#[cfg(windows)]
const BUILD: Duration = Duration::from_secs(120);
#[cfg(windows)]
const CALL: Duration = Duration::from_secs(30);

#[cfg(windows)]
fn limits(cap: usize) -> Limits {
    Limits {
        concurrency: cap.try_into().unwrap(),
        pending_per_trigger: 2.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::FIRE | Rights::RUN | Rights::RENEW,
    }
}

fn root(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    PathBuf::from("target")
        .join("managed-lifecycle")
        .join(format!("{name}-{}-{nanos}", std::process::id()))
}

#[cfg(windows)]
fn deployer(dir: &Path, policy: DeployPolicy) -> Deployer {
    Deployer::new(dir, limits(4), Runtime::TrustedLowIntegrity, 10_000)
        .unwrap()
        .with_policy(policy)
}

/// Best-effort removal of a test root. This is tidiness, not an assertion: a
/// just-terminated worker or a file scan can hold the executable for a moment.
fn cleanup(dir: &Path) {
    for _ in 0..40 {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

#[cfg(windows)]
struct Rig {
    d: Deployer,
    k: Kernel,
    caller: Option<Turn>,
    endpoint: Option<Handle>,
    ordered: bool,
}

#[cfg(windows)]
impl Rig {
    fn new(dir: &Path, policy: DeployPolicy) -> Self {
        Self::with_ceiling(dir, policy, limits(4))
    }

    fn with_ceiling(dir: &Path, policy: DeployPolicy, ceiling: Limits) -> Self {
        let mut k = Kernel::new(4);
        let base = k.register(0, Rights::ALL).unwrap();
        let caller = k.dispatch(base).unwrap();
        Self {
            d: Deployer::new(dir, ceiling, Runtime::TrustedLowIntegrity, 10_000)
                .unwrap()
                .with_policy(policy),
            k,
            caller: Some(caller),
            endpoint: None,
            ordered: false,
        }
    }

    /// Calls from one source are serialized instead of running in parallel.
    fn ordered(mut self) -> Self {
        self.ordered = true;
        self
    }

    /// Submit, wait for readiness and return the version.
    fn deploy(&mut self, source: &str, language: &str, cap: usize) -> SubmissionId {
        let id = self
            .d
            .submit(source, language, limits(cap), TrustLevel::Trusted)
            .unwrap();
        let status = self.d.wait(id, BUILD).unwrap();
        assert_eq!(status.phase, Phase::Ready, "{status:?}");
        id
    }

    /// Switch to a version and bind the endpoint once.
    fn activate(&mut self, id: SubmissionId) {
        self.d.switch(&mut self.k, id).unwrap();
        if self.endpoint.is_none() {
            let policy = if self.ordered {
                Policy::Ordered
            } else {
                Policy::Parallel
            };
            self.endpoint = Some(
                self.k
                    .register_trigger(
                        1,
                        limits(1).rights,
                        Trigger {
                            target: Target::Program(id.0),
                            source: Source::Signal,
                            expires_us: u64::MAX,
                            max_fires: 1000.try_into().unwrap(),
                            policy: Some(policy),
                        },
                    )
                    .expect("endpoint"),
            );
        }
    }

    /// Let a draining version notice that its queue is empty.
    fn settle(&mut self) {
        assert!(self.d.next(&mut self.k, 1, |_| panic!()).is_none());
    }

    /// Enqueue a call in the kernel without dispatching it to a worker.
    fn enqueue(&mut self, args: impl Into<hyperreactor_kernel::signals::CallArgs>) -> Reply {
        let caller = self.caller.as_ref().unwrap();
        let endpoint = self.endpoint.expect("endpoint");
        let (turn, reply) = self
            .k
            .call(caller, endpoint, args, 1, |_, _| true, || false)
            .expect("call accepted");
        self.k
            .enqueue_program(Invocation { turn, event: 1 })
            .expect("enqueue");
        reply
    }

    fn call(&mut self, args: Value) -> (CallId, Reply) {
        let reply = self.enqueue(args);
        let id = self
            .d
            .next(&mut self.k, 1, |_| panic!("unexpected stale event"))
            .unwrap_or_else(|| {
                panic!(
                    "dispatch failed: active={:?} status={:?} reports={:?}",
                    self.d.active(),
                    self.d.active().and_then(|id| self.d.status(id)),
                    self.d.take_reports()
                )
            });
        (id, reply)
    }

    fn round_trip(&mut self, args: Value) -> Value {
        let (_, reply) = self.call(args);
        self.await_reply(&reply)
    }

    fn await_reply(&mut self, reply: &Reply) -> Value {
        let caller = self.caller.as_ref().unwrap();
        let deadline = Instant::now() + CALL;
        loop {
            self.d.pump(&mut self.k);
            if let Poll::Returned(value) = reply.poll(&self.k, caller) {
                return value;
            }
            assert!(Instant::now() < deadline, "no reply within {CALL:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn poll(&mut self, reply: &Reply) -> Poll {
        reply.poll(&self.k, self.caller.as_ref().unwrap())
    }

    /// Pump until a version reaches a phase. Unlike `Deployer::wait` this also
    /// observes worker exits, which only `pump` detects.
    fn await_phase(&mut self, id: SubmissionId, phase: Phase) {
        let deadline = Instant::now() + BUILD;
        while self.d.status(id).unwrap().phase != phase {
            self.d.pump(&mut self.k);
            assert!(
                Instant::now() < deadline,
                "{id:?} never reached {phase:?}: {:?}",
                self.d.status(id)
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Dispatch a call whose request line is a fixed text.
    fn send(&mut self, text: &'static str) -> (CallId, Reply) {
        let reply = self.enqueue(json!(text));
        let id = self
            .d
            .next_with(
                &mut self.k,
                1,
                |_| panic!(),
                move |_, _| text.as_bytes().to_vec(),
            )
            .expect("dispatch");
        (id, reply)
    }

    /// Pump until a report satisfies `done`; returns every report seen.
    fn pump_until(&mut self, done: impl Fn(&[Report]) -> bool) -> Vec<Report> {
        let deadline = Instant::now() + CALL;
        let mut all = Vec::new();
        loop {
            let reports = self.d.pump(&mut self.k);
            let finished = done(&reports);
            all.extend(reports);
            if finished {
                return all;
            }
            assert!(Instant::now() < deadline, "condition never met: {all:#?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[cfg(windows)]
impl Drop for Rig {
    fn drop(&mut self) {
        self.d.shutdown(&mut self.k);
        if let Some(caller) = self.caller.take() {
            let _ = self.k.finish(caller, Decision::Renew);
        }
    }
}

#[test]
fn sha256_matches_known_vectors() {
    assert_eq!(
        hex(&sha256(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex(&sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        hex(&sha256(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    assert_eq!(
        hex(&sha256(&vec![b'a'; 1_000_000])),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
    let data: Vec<u8> = (0..1000u32).map(|n| (n % 251) as u8).collect();
    let mut streamed = Sha256::new();
    for chunk in data.chunks(7) {
        streamed.update(chunk);
    }
    assert_eq!(streamed.finalize(), sha256(&data));

    let dir = root("sha256");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("artifact.bin");
    std::fs::write(&file, &data).unwrap();
    assert_eq!(sha256_file(&file).unwrap(), sha256(&data));
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn submission_is_validated_before_anything_is_written() {
    let dir = root("reject");
    let mut policy = DeployPolicy::default();
    policy.max_source_bytes = 64;
    let mut d = deployer(&dir, policy);
    let trusted = TrustLevel::Trusted;

    assert_eq!(
        d.submit("", "rust", limits(1), trusted),
        Err(Reject::EmptySource)
    );
    assert_eq!(
        d.submit("fn main(){}", "python", limits(1), trusted),
        Err(Reject::UnsupportedLanguage("python".into()))
    );
    assert_eq!(
        d.submit("fn main(){}", "Rust", limits(1), trusted),
        Err(Reject::UnsupportedLanguage("Rust".into()))
    );
    let big = "fn main(){}\n".repeat(20);
    assert!(matches!(
        d.submit(&big, "rust", limits(1), trusted),
        Err(Reject::SourceTooLarge { max: 64, .. })
    ));
    let over = Limits {
        concurrency: 9.try_into().unwrap(),
        ..limits(1)
    };
    assert_eq!(
        d.submit("fn main(){}", "rust", over, trusted),
        Err(Reject::LimitsAboveCeiling)
    );
    assert_eq!(
        d.submit(
            "fn main(){}",
            "rust",
            Limits {
                rights: Rights::ALL,
                ..limits(1)
            },
            trusted
        ),
        Err(Reject::LimitsAboveCeiling)
    );

    // Untrusted source is refused with a reason, whatever else is wrong with it.
    let untrusted = d
        .submit(THRESHOLD, "rust", limits(1), TrustLevel::Untrusted)
        .unwrap_err();
    assert_eq!(untrusted, Reject::UntrustedSource);
    let message = untrusted.to_string();
    assert!(message.contains("untrusted"), "{message}");
    assert!(message.contains("not verified"), "{message}");
    assert_eq!(
        d.submit("", "python", limits(1), TrustLevel::Untrusted),
        Err(Reject::UntrustedSource)
    );

    // Dependency declarations and second files.
    for (source, expected) in [
        (
            "extern crate serde;\nfn main(){}",
            Reject::DependencyDeclaration {
                line: 1,
                declaration: "extern crate".into(),
            },
        ),
        (
            "use serde::Serialize;\nfn main(){}",
            Reject::DependencyDeclaration {
                line: 1,
                declaration: "use serde".into(),
            },
        ),
        (
            "fn main(){}\n#[link(name = \"kernel32\")]\n",
            Reject::DependencyDeclaration {
                line: 2,
                declaration: "#[link]".into(),
            },
        ),
        (
            "mod helper;\nfn main(){}",
            Reject::NotSingleFile {
                line: 1,
                declaration: "mod".into(),
            },
        ),
        (
            "fn main(){ let _ = include_str!(\"other.rs\"); }",
            Reject::NotSingleFile {
                line: 1,
                declaration: "include_str!".into(),
            },
        ),
    ] {
        assert_eq!(d.submit(source, "rust", limits(1), trusted), Err(expected));
    }
    assert_eq!(
        d.submit(
            "#include \"local.h\"\nint main(){}",
            "cpp",
            limits(1),
            trusted
        ),
        Err(Reject::NotSingleFile {
            line: 1,
            declaration: "#include \"...\"".into(),
        })
    );
    assert_eq!(
        d.submit(
            "#include <windows.h>\nint main(){}",
            "cpp",
            limits(1),
            trusted
        ),
        Err(Reject::DependencyDeclaration {
            line: 1,
            declaration: "#include <windows.h>".into(),
        })
    );

    // Comments and strings are not declarations.
    assert!(validate_source(Language::Rust, "// extern crate serde\nfn main(){}").is_ok());
    assert!(validate_source(Language::Rust, "/* use serde::x; */\nfn main(){}").is_ok());
    assert!(validate_source(Language::Rust, THRESHOLD).is_ok());
    assert!(validate_source(Language::Rust, NONCOOPERATIVE).is_ok());
    assert!(validate_source(Language::Rust, V2).is_ok());
    assert!(validate_source(Language::Cpp, THRESHOLD_CPP).is_ok());
    assert!(
        validate_source(
            Language::Cpp,
            "int main(){ const char* s = \"#include <x.h>\"; }"
        )
        .is_ok()
    );

    // Nothing was accepted and nothing was written.
    assert!(d.versions().is_empty());
    assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn compile_timeout_cleans_the_temporary_directory() {
    let dir = root("timeout");
    let mut policy = DeployPolicy::default();
    policy.compile.timeout = Duration::from_millis(1);
    let mut d = deployer(&dir, policy);
    let id = d
        .submit(THRESHOLD, "rust", limits(1), TrustLevel::Trusted)
        .unwrap();
    let status = d.wait(id, BUILD).unwrap();
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.detail.contains("timed out"), "{}", status.detail);
    assert!(!d.staging_dir(id).exists());
    assert!(!d.artifact_dir(id).exists());
    assert_eq!(d.take_reports().len(), 1);
    drop(d);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn compile_failure_cleans_the_temporary_directory() {
    let dir = root("failure");
    let mut d = deployer(&dir, DeployPolicy::default());
    let id = d
        .submit(BROKEN, "rust", limits(1), TrustLevel::Trusted)
        .unwrap();
    let status = d.wait(id, BUILD).unwrap();
    assert_eq!(status.phase, Phase::Failed);
    assert!(
        status.detail.contains("compiler failed"),
        "{}",
        status.detail
    );
    assert!(!d.staging_dir(id).exists());
    assert!(!d.artifact_dir(id).exists());
    drop(d);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn compile_resource_limits_terminate_the_compiler() {
    let dir = root("compile-limits");
    let mut policy = DeployPolicy::default();
    policy.compile.output_bytes = 1024;
    let mut d = deployer(&dir, policy);
    let id = d
        .submit(THRESHOLD, "rust", limits(1), TrustLevel::Trusted)
        .unwrap();
    let status = d.wait(id, BUILD).unwrap();
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.detail.contains("quota"), "{}", status.detail);
    assert!(!d.staging_dir(id).exists());
    assert!(!d.artifact_dir(id).exists());
    drop(d);
    cleanup(&dir);

    let dir = root("compile-cpu");
    let mut policy = DeployPolicy::default();
    policy.compile.cpu_time = Duration::from_millis(1);
    let mut d = deployer(&dir, policy);
    let id = d
        .submit(THRESHOLD, "rust", limits(1), TrustLevel::Trusted)
        .unwrap();
    let status = d.wait(id, BUILD).unwrap();
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.detail.contains("CPU"), "{}", status.detail);
    assert!(!d.staging_dir(id).exists());
    assert!(!d.artifact_dir(id).exists());
    drop(d);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn cancelled_build_cleans_the_temporary_directory() {
    let dir = root("cancel");
    let mut policy = DeployPolicy::default();
    policy.max_source_bytes = 2 << 20;
    policy.max_deployments = 1;
    let mut d = deployer(&dir, policy);
    let slow = slow_source();
    let id = d
        .submit(&slow, "rust", limits(1), TrustLevel::Trusted)
        .unwrap();
    assert_eq!(
        d.submit(THRESHOLD, "rust", limits(1), TrustLevel::Trusted),
        Err(Reject::TooManyDeployments { limit: 1 })
    );
    assert!(d.cancel_deployment(id));
    let status = d.wait(id, BUILD).unwrap();
    assert_eq!(status.phase, Phase::Cancelled);
    assert!(!d.staging_dir(id).exists());
    assert!(!d.artifact_dir(id).exists());
    assert!(!d.cancel_deployment(id));
    drop(d);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn async_deploy_keeps_old_version_serving_and_rolls_back() {
    let dir = root("switch");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let v1 = rig.deploy(THRESHOLD, "rust", 1);

    // Artifact hash: recorded at build time, equal to a fresh read.
    let status = rig.d.status(v1).unwrap();
    let artifact = status.artifact.clone().unwrap();
    assert_eq!(
        status.sha256.as_deref(),
        Some(hex(&sha256_file(&artifact).unwrap()).as_str())
    );
    assert_eq!(
        sha256_file(&artifact).unwrap(),
        sha256(&std::fs::read(&artifact).unwrap())
    );
    // Success path: the temporary compile directory is gone.
    assert!(!rig.d.staging_dir(v1).exists());
    assert!(rig.d.artifact_dir(v1).exists());

    rig.activate(v1);
    assert_eq!(rig.d.active_revision(), Some(v1.0));
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));

    // The new version is only compiling; the old one keeps serving.
    let v2 = rig
        .d
        .submit(V2, "rust", limits(1), TrustLevel::Trusted)
        .unwrap();
    assert_eq!(rig.d.status(v2).unwrap().phase, Phase::Compiling);
    assert_eq!(
        rig.d.switch(&mut rig.k, v2),
        Err(SwitchError::NotReady(Phase::Compiling))
    );
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));

    // Ready but not switched: still the old version.
    let status = rig.d.wait(v2, BUILD).unwrap();
    assert_eq!(status.phase, Phase::Ready);
    assert_eq!(rig.d.active(), Some(v1));
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Active);
    assert_eq!(rig.round_trip(json!(100)), json!("idle"));

    // Atomic switch: the same trigger now routes to the new version.
    rig.activate(v2);
    assert_eq!(
        rig.k.target(rig.endpoint.unwrap()),
        Some(Target::Program(v2.0))
    );
    let (call, reply) = rig.call(json!(200));
    assert_eq!(rig.d.call_version(call), Some(v2));
    assert_eq!(rig.await_reply(&reply), json!("v2:hit"));

    // Rollback: calls land on the old version again, on its warm worker.
    assert_eq!(rig.d.rollback(&mut rig.k).unwrap(), v1);
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    let status = rig.d.status(v1).unwrap();
    assert_eq!(status.phase, Phase::Active);
    assert_eq!(status.restarts, 0);
    rig.settle();
    assert_eq!(rig.d.status(v2).unwrap().phase, Phase::Ready);

    // And forward again, without a rebuild.
    rig.activate(v2);
    assert_eq!(rig.round_trip(json!(200)), json!("v2:hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn retention_reclaims_unused_versions_unless_pinned() {
    let dir = root("retention");
    let mut policy = DeployPolicy::default();
    policy.keep_recent = 1;
    let mut rig = Rig::new(&dir, policy);
    let v1 = rig.deploy(THRESHOLD, "rust", 1);
    rig.activate(v1);
    let v2 = rig.deploy(THRESHOLD_CPP, "cpp", 1);
    rig.activate(v2);
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    let v3 = rig.deploy(V2, "rust", 1);
    rig.activate(v3);
    assert_eq!(rig.round_trip(json!(200)), json!("v2:hit"));
    rig.settle();

    // One version is kept besides the active one: the most recent.
    assert_eq!(rig.d.gc(&mut rig.k), vec![v1]);
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Retired);
    assert!(!rig.d.artifact_dir(v1).exists());
    assert!(!rig.d.staging_dir(v1).exists());
    assert!(rig.d.artifact_dir(v2).exists());
    assert_eq!(rig.d.status(v2).unwrap().phase, Phase::Ready);

    // A pinned version survives retention.
    assert!(rig.d.pin(v2, true));
    let v4 = rig.deploy(THRESHOLD, "rust", 1);
    rig.activate(v4);
    rig.settle();
    assert!(rig.d.gc(&mut rig.k).is_empty());
    assert!(rig.d.artifact_dir(v2).exists());
    assert!(rig.d.pin(v2, false));
    assert_eq!(rig.d.gc(&mut rig.k), vec![v2]);
    assert!(!rig.d.artifact_dir(v2).exists());

    // Rollback skips reclaimed versions.
    assert_eq!(rig.d.rollback(&mut rig.k).unwrap(), v3);
    assert_eq!(rig.round_trip(json!(200)), json!("v2:hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn crash_rolls_back_to_the_previous_healthy_version() {
    let dir = root("crash-rollback");
    let mut policy = DeployPolicy::default();
    policy.crash = CrashPolicy::Rollback;
    let mut rig = Rig::new(&dir, policy);
    let v1 = rig.deploy(THRESHOLD, "rust", 1);
    rig.activate(v1);
    let v2 = rig.deploy(CRASH, "rust", 1);
    rig.activate(v2);
    assert_eq!(rig.round_trip(json!(1)), json!("alive:1"));

    let (_, reply) = rig.call(json!(666));
    let reports = rig.pump_until(|r| {
        r.iter().any(|r| {
            matches!(
                r,
                Report::Crashed {
                    action: CrashAction::RolledBack(_),
                    ..
                }
            )
        })
    });
    assert!(reports.contains(&Report::Crashed {
        id: v2,
        exit_code: Some(3),
        action: CrashAction::RolledBack(v1),
    }));
    assert_eq!(rig.poll(&reply), Poll::Cancelled);
    assert_eq!(rig.d.status(v2).unwrap().phase, Phase::Unhealthy);
    assert_eq!(rig.d.active(), Some(v1));
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn crash_restarts_the_version_and_tampered_artifacts_are_refused() {
    let dir = root("crash-restart");
    let mut policy = DeployPolicy::default();
    policy.crash = CrashPolicy::Restart;
    let mut rig = Rig::new(&dir, policy);
    let v1 = rig.deploy(CRASH, "rust", 1);
    rig.activate(v1);
    assert_eq!(rig.round_trip(json!(1)), json!("alive:1"));

    let (_, reply) = rig.call(json!(666));
    let reports = rig.pump_until(|r| {
        r.iter().any(|r| {
            matches!(
                r,
                Report::Crashed {
                    action: CrashAction::Restarted,
                    ..
                }
            )
        })
    });
    assert!(reports.contains(&Report::Crashed {
        id: v1,
        exit_code: Some(3),
        action: CrashAction::Restarted,
    }));
    assert_eq!(rig.poll(&reply), Poll::Cancelled);
    let status = rig.d.wait(v1, BUILD).unwrap();
    assert_eq!(status.phase, Phase::Active);
    assert_eq!(status.restarts, 1);
    assert_eq!(rig.round_trip(json!(7)), json!("alive:7"));

    // A relaunch verifies the artifact hash again.
    let v2 = rig.deploy(V2, "rust", 1);
    rig.activate(v2);
    rig.settle();
    assert!(rig.d.hard_stop(&mut rig.k, v1));
    rig.pump_until(|r| {
        r.iter()
            .any(|r| matches!(r, Report::Terminated { id, .. } if *id == v1))
    });
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Unhealthy);
    let artifact = rig.d.status(v1).unwrap().artifact.unwrap();
    let mut bytes = std::fs::read(&artifact).unwrap();
    bytes.push(0);
    std::fs::write(&artifact, bytes).unwrap();

    assert_eq!(rig.d.rollback(&mut rig.k).unwrap(), v1);
    let status = rig.d.wait(v1, BUILD).unwrap();
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.detail.contains("hash mismatch"), "{}", status.detail);
    assert_eq!(rig.d.active(), None);
    rig.activate(v2);
    assert_eq!(rig.round_trip(json!(200)), json!("v2:hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn watchdog_isolates_only_the_timed_out_call() {
    let dir = root("watchdog");
    let mut policy = DeployPolicy::default();
    policy.watchdog = Watchdog {
        call_timeout: Duration::from_millis(250),
        // The late reply must arrive long before the worker counts as hung.
        hang_grace: Some(Duration::from_secs(30)),
        on_timeout: TimeoutAction::IsolateCall,
    };
    let mut rig = Rig::new(&dir, policy);
    let v1 = rig.deploy(SLOW, "rust", 2);
    rig.activate(v1);

    // A finishes at ~50 ms. B waits behind it and finishes at ~450 ms, after
    // its 250 ms budget. A sleep never runs short, so the margins only widen
    // under load.
    let (a, reply_a) = rig.call(json!(50));
    let (b, reply_b) = rig.call(json!(400));
    let reports = rig.pump_until(|r| {
        r.iter()
            .any(|r| matches!(r, Report::LateReply { call, .. } if *call == b))
    });
    assert!(reports.contains(&Report::Completed { id: v1, call: a }));
    assert!(reports.contains(&Report::CallIsolated {
        id: v1,
        call: b,
        reason: IsolateReason::TimedOut,
    }));
    assert_eq!(rig.poll(&reply_a), Poll::Returned(json!("done:50")));
    assert_eq!(rig.poll(&reply_b), Poll::Cancelled);
    // The shared process was not stopped and still serves.
    assert!(!rig.d.worker().unwrap().exited(0).unwrap());
    assert_eq!(rig.round_trip(json!(0)), json!("done:0"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn watchdog_restarts_a_hung_worker() {
    let dir = root("hung");
    let mut policy = DeployPolicy::default();
    policy.watchdog = Watchdog {
        call_timeout: Duration::from_millis(200),
        hang_grace: Some(Duration::from_millis(100)),
        on_timeout: TimeoutAction::IsolateCall,
    };
    let mut rig = Rig::new(&dir, policy);
    let v1 = rig.deploy(NONCOOPERATIVE, "rust", 1);
    rig.activate(v1);

    // The fixture answers once, then parks forever without reading its input.
    let (_, first) = rig.send("start");
    assert_eq!(rig.await_reply(&first), json!("running"));
    let (second_call, second) = rig.send("again");
    let reports = rig.pump_until(|r| r.iter().any(|r| matches!(r, Report::Hung { .. })));
    assert!(reports.contains(&Report::CallIsolated {
        id: v1,
        call: second_call,
        reason: IsolateReason::TimedOut,
    }));
    assert_eq!(rig.poll(&second), Poll::Cancelled);
    rig.await_phase(v1, Phase::Active);
    let (_, again) = rig.send("start");
    assert_eq!(rig.await_reply(&again), json!("running"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn cancelling_one_call_keeps_the_shared_service() {
    let dir = root("call-cancel");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let v1 = rig.deploy(THRESHOLD, "rust", 2);
    rig.activate(v1);

    let (a, reply_a) = rig.call(json!(200));
    let (b, reply_b) = rig.call(json!(100));
    assert!(rig.d.cancel(&mut rig.k, a));
    assert!(!rig.d.cancel(&mut rig.k, a));
    let reports = rig.pump_until(|r| {
        r.iter()
            .any(|r| matches!(r, Report::Completed { call, .. } if *call == b))
    });
    assert!(reports.contains(&Report::CallIsolated {
        id: v1,
        call: a,
        reason: IsolateReason::Cancelled,
    }));
    assert!(reports.contains(&Report::LateReply { id: v1, call: a }));
    assert_eq!(rig.poll(&reply_a), Poll::Cancelled);
    assert_eq!(rig.poll(&reply_b), Poll::Returned(json!("idle")));
    // The process is untouched and keeps serving later calls.
    assert!(!rig.d.worker().unwrap().exited(0).unwrap());
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn a_buffered_fifo_answer_cannot_complete_a_revoked_call() {
    let dir = root("fifo-revoked");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let id = rig.deploy(THRESHOLD, "rust", 2);
    rig.activate(id);
    let (call, reply) = rig.call(json!(200));
    let endpoint = rig.endpoint.unwrap();
    assert!(rig.k.revoke(None, endpoint, Rights::RUN, |_, _, _| true));
    // Let the fast worker queue its reply before the first pump can sweep
    // the cancellation. The same assertions hold if the reply arrives later.
    std::thread::sleep(Duration::from_millis(100));
    let reports = rig.pump_until(|batch| batch.iter().any(|r| matches!(r,
        Report::LateReply { call: c, .. } | Report::Completed { call: c, .. } if *c == call
    )));
    assert!(!reports.contains(&Report::Completed { id, call }), "{reports:?}");
    let isolated = Report::CallIsolated { id, call, reason: IsolateReason::Revoked };
    assert_eq!(reports.iter().filter(|r| **r == isolated).count(), 1);
    assert_eq!(reports.iter().filter(|r| **r == Report::LateReply { id, call }).count(), 1);
    assert_eq!(rig.poll(&reply), Poll::Cancelled);
    assert_eq!(rig.d.status(id).unwrap().inflight, 0);
    assert!(!rig.d.worker().unwrap().exited(0).unwrap());
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn revoking_run_terminates_an_exclusive_worker() {
    let dir = root("exclusive");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let v1 = rig.deploy(NONCOOPERATIVE, "rust", 1);
    rig.d.switch(&mut rig.k, v1).unwrap();
    let h = rig
        .k
        .register_trigger(
            1,
            limits(1).rights,
            Trigger {
                target: Target::Program(v1.0),
                source: Source::Once { at_us: 0 },
                expires_us: u64::MAX,
                max_fires: 1.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    let turn = rig
        .k
        .trigger(h, Event::Timer, 0, || unreachable!())
        .unwrap();
    rig.k
        .enqueue_program(Invocation { turn, event: 1 })
        .unwrap();
    let call = rig
        .d
        .next_with(&mut rig.k, 0, |_| panic!(), |_, _| b"start".to_vec())
        .unwrap();
    rig.d.bind_exclusive(&mut rig.k, call).unwrap();

    // Revoking FIRE alone does not stop the process.
    assert!(rig.k.revoke(None, h, Rights::FIRE, |_, _, _| true));
    assert!(!rig.d.worker().unwrap().exited(0).unwrap());

    // Revoking RUN terminates the exclusive job; the exit is confirmed.
    assert!(rig.k.revoke(None, h, Rights::RUN, |_, _, _| true));
    let reports = rig.pump_until(|r| {
        r.iter()
            .any(|r| matches!(r, Report::Terminated { id, .. } if *id == v1))
    });
    assert!(reports.contains(&Report::Terminated {
        id: v1,
        exit_code: Some(1),
    }));
    // The worker may be killed before its last reply is read; it must never be
    // mistaken for output without a call in flight.
    assert!(!reports.iter().any(|r| matches!(r, Report::Fault { .. })));
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Unhealthy);
    // A revoked exclusive instance is not brought back.
    assert_eq!(rig.d.active(), None);
    assert!(rig.d.next(&mut rig.k, 1, |_| panic!()).is_none());
    assert_eq!(rig.d.status(v1).unwrap().restarts, 0);
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn a_periodic_trigger_that_owns_its_version_can_bind_an_exclusive_instance() {
    // The revision is bound to this one Trigger only. Exclusivity is a property
    // of who can be affected by terminating the worker, not of the source
    // kind: revoking RUN of this Trigger cancels exactly its own calls.
    let dir = root("exclusive-periodic");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let v1 = rig.deploy(NONCOOPERATIVE, "rust", 1);
    rig.d.switch(&mut rig.k, v1).unwrap();
    let h = rig
        .k
        .register_trigger(
            1,
            limits(1).rights,
            Trigger {
                target: Target::Program(v1.0),
                source: Source::Periodic {
                    first_us: 0,
                    period_us: std::num::NonZeroU64::new(100).unwrap(),
                },
                expires_us: u64::MAX,
                max_fires: 10.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    let turn = rig
        .k
        .trigger(h, Event::Timer, 0, || unreachable!())
        .unwrap();
    rig.k
        .enqueue_program(Invocation { turn, event: 1 })
        .unwrap();
    let call = rig
        .d
        .next_with(&mut rig.k, 0, |_| panic!(), |_, _| b"start".to_vec())
        .unwrap();
    assert_eq!(rig.d.last_event(), Some(1), "the dequeued invocation is identified by its event");
    rig.d.bind_exclusive(&mut rig.k, call).expect("one bound periodic Trigger may own the instance");

    // Revoking FIRE alone keeps the process and the call.
    assert!(rig.k.revoke(None, h, Rights::FIRE, |_, _, _| true));
    assert!(!rig.d.worker().unwrap().exited(0).unwrap());
    // Revoking RUN terminates the exclusive job and confirms the OS exit.
    assert!(rig.k.revoke(None, h, Rights::RUN, |_, _, _| true));
    let reports = rig.pump_until(|r| {
        r.iter()
            .any(|r| matches!(r, Report::Terminated { id, exit_code: Some(_) } if *id == v1))
    });
    let terminated = reports
        .iter()
        .find_map(|report| match report {
            Report::Terminated { id, exit_code } if *id == v1 => Some(*exit_code),
            _ => None,
        })
        .flatten()
        .expect("the OS exit code was observed");
    assert_ne!(terminated, 0, "the parked worker did not exit on its own");
    assert!(!reports.iter().any(|r| matches!(r, Report::Fault { .. })));
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Unhealthy);
    assert_eq!(rig.d.active(), None);
    assert_eq!(rig.d.status(v1).unwrap().restarts, 0);
    drop(rig);
    cleanup(&dir);
}

/// The dedicated binding belongs to the same still-live periodic Trigger for
/// every later call: the second call is not refused as if another owner were
/// asking. Revoking RUN afterwards still terminates and confirms the OS exit
/// through the stop handle installed by the first binding.
#[cfg(windows)]
#[test]
fn a_periodic_trigger_completes_repeated_exclusive_calls_on_the_same_dedicated_binding() {
    let dir = root("exclusive-repeat");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let v1 = rig.deploy(THRESHOLD, "rust", 2);
    rig.d.switch(&mut rig.k, v1).unwrap();
    let h = rig
        .k
        .register_trigger(
            1,
            limits(1).rights,
            Trigger {
                target: Target::Program(v1.0),
                source: Source::Periodic {
                    first_us: 0,
                    period_us: std::num::NonZeroU64::new(100).unwrap(),
                },
                expires_us: u64::MAX,
                max_fires: 10.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();

    // First call: the first binding installs the stop handle.
    let turn = rig.k.trigger(h, Event::Timer, 0, || unreachable!()).unwrap();
    rig.k.enqueue_program(Invocation { turn, event: 1 }).unwrap();
    let call1 = rig
        .d
        .next_with(&mut rig.k, 0, |_| panic!(), |_, _| b"200".to_vec())
        .unwrap();
    rig.d.bind_exclusive(&mut rig.k, call1).expect("the first call binds the dedicated worker");
    let reports = rig.pump_until(|r| {
        r.iter()
            .any(|report| matches!(report, Report::Completed { call, .. } if *call == call1))
    });
    assert!(reports.iter().any(|report| matches!(report, Report::Completed { id, call, .. } if *id == v1 && *call == call1)));

    // Second call of the same live periodic Trigger on the same dedicated worker.
    let turn = rig.k.trigger(h, Event::Timer, 100, || unreachable!()).unwrap();
    rig.k.enqueue_program(Invocation { turn, event: 2 }).unwrap();
    let call2 = rig
        .d
        .next_with(&mut rig.k, 100, |_| panic!(), |_, _| b"100".to_vec())
        .expect("the second call is dequeued");
    let second = rig.d.bind_exclusive(&mut rig.k, call2);
    assert!(
        second.is_ok() || second.as_ref().is_err_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists),
        "a later call of the same dedicated Trigger is benign: {:?}",
        second.as_ref().map_err(|error| error.kind())
    );
    let reports = rig.pump_until(|r| {
        r.iter()
            .any(|report| matches!(report, Report::Completed { call, .. } if *call == call2))
    });
    assert!(reports.iter().any(|report| matches!(report, Report::Completed { id, call, .. } if *id == v1 && *call == call2)));

    // The first binding's stop handle is still the kill switch for both calls.
    assert!(rig.k.revoke(None, h, Rights::RUN, |_, _, _| true));
    let reports = rig.pump_until(|r| {
        r.iter()
            .any(|report| matches!(report, Report::Terminated { id, .. } if *id == v1))
    });
    assert!(
        reports.iter().any(|report| matches!(report, Report::Terminated { id, exit_code: Some(_) } if *id == v1)),
        "the repeated exclusive owner's worker is terminated with an OS exit code: {reports:?}"
    );
    assert!(!reports.iter().any(|report| matches!(report, Report::Fault { .. })), "no protocol fault on termination");
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Unhealthy);
    assert_eq!(rig.d.active(), None);
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn configured_exclusive_calls_bind_before_dispatch_or_leave_the_shared_worker_untouched() {
    use hyperreactor_kernel::{
        Ring,
        contract::{ConfigVersion, TriggerConfig, config::{ProgramRef, RenewMode, RpmClass, SourceKind, TargetKind}},
        entries::{Access, Entry},
    };

    for (shared, parked) in [(true, true), (true, false), (false, false)] {
        let dir = root("configured-exclusive");
        let mut rig = Rig::new(&dir, DeployPolicy::default());
        let id = rig.deploy(THRESHOLD, "rust", 2);
        rig.d.switch(&mut rig.k, id).unwrap();
        let rights = limits(1).rights;
        rig.k.export(id.0, "run", Entry {
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights,
        }).unwrap();
        let mut config = TriggerConfig::default();
        config.target.kind = TargetKind::Program;
        config.target.program = Some(ProgramRef { id: id.0, version: None, function: "run".into() });
        config.target.exclusive_instance = true;
        config.source.kind = SourceKind::Periodic;
        config.source.first_ms = Some(0);
        config.source.period_ms = Some(1_000);
        config.limits.expires_at_us = Some(60_000_000);
        config.limits.budget.rpm_class = RpmClass::Shared;
        config.lifecycle.renew_mode = RenewMode::Auto;
        let owner = rig.k.register_config(1, Ring::Reactor, rights, config.clone().into(), 0).unwrap();
        let mut prior = None;
        let other = shared.then(|| {
            config.target.exclusive_instance = false;
            if !parked {
                return rig.k.register_config(2, Ring::Reactor, rights, config.into(), 0).unwrap();
            }
            // A target change may already have passed admission, but cannot
            // take effect while a turn for the previous target is still live.
            assert!(rig.k.install_program(42, limits(1)));
            rig.k.export(42, "run", Entry { access: Access::Exclusive, default: Policy::Ordered, rights }).unwrap();
            let mut before = config.clone();
            before.target.program.as_mut().unwrap().id = 42;
            let h = rig.k.register_config(2, Ring::Reactor, rights, before.into(), 0).unwrap();
            prior = rig.k.trigger(h, Event::Timer, 0, || unreachable!());
            assert!(prior.is_some());
            rig.k.replace_config(h, config.into(), ConfigVersion::new(2).unwrap(), 0).unwrap();
            assert_eq!(rig.k.config(h).unwrap().target.program.as_ref().unwrap().id, 42);
            h
        });
        for (event, source) in [(1, owner), (2, other.unwrap_or(owner))] {
            let now = (event - 1) * 1_000_000;
            let turn = rig.k.trigger(source, Event::Timer, now, || unreachable!()).unwrap();
            rig.k.enqueue_program(Invocation { turn, event }).unwrap();
            let mut dropped = Vec::new();
            let call = rig.d.next_with(&mut rig.k, now, |e| dropped.push(e), |_, _| b"200".to_vec());
            if shared && event == 1 {
                assert_eq!(call, None, "an exclusive call must never enter the shared worker queue");
                assert_eq!(dropped, [event]);
                assert_eq!(rig.d.last_event(), None);
                assert_eq!(rig.d.status(id).unwrap().inflight, 0);
                assert!(rig.k.revoke(None, owner, Rights::RUN, |_, _, _| true));
                if let Some(turn) = prior.take() {
                    rig.k.finish(turn, Decision::Renew);
                    assert_eq!(rig.k.config(other.unwrap()).unwrap().target.program.as_ref().unwrap().id, id.0);
                }
                continue;
            }
            assert!(dropped.is_empty());
            let call = call.unwrap();
            rig.pump_until(|reports| reports.iter().any(|r|
                matches!(r, Report::Completed { call: c, .. } if *c == call)));
        }
        if !shared {
            assert!(rig.k.revoke(None, owner, Rights::RUN, |_, _, _| true));
            rig.pump_until(|reports| reports.iter().any(|r|
                matches!(r, Report::Terminated { id: v, exit_code: Some(_) } if *v == id)));
            assert_eq!(rig.d.active(), None);
        }
        drop(rig);
        cleanup(&dir);
    }
}

#[cfg(windows)]
#[test]
fn a_trigger_sharing_the_version_is_not_terminated_for_another_callers_revocation() {
    // Two Triggers on the same revision: neither may bind an exclusive
    // instance, so a revocation cannot kill the shared worker of the other.
    let dir = root("exclusive-shared");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let v1 = rig.deploy(NONCOOPERATIVE, "rust", 2);
    rig.d.switch(&mut rig.k, v1).unwrap();
    let register = |rig: &mut Rig, slot: usize, source: Source| {
        rig.k
            .register_trigger(
                slot,
                limits(1).rights,
                Trigger {
                    target: Target::Program(v1.0),
                    source,
                    expires_us: u64::MAX,
                    max_fires: 10.try_into().unwrap(),
                    policy: None,
                },
            )
            .unwrap()
    };
    let a = register(&mut rig, 1, Source::Once { at_us: 0 });
    let b = register(&mut rig, 2, Source::Once { at_us: 0 });
    let turn = rig.k.trigger(a, Event::Timer, 0, || unreachable!()).unwrap();
    rig.k.enqueue_program(Invocation { turn, event: 1 }).unwrap();
    let call = rig
        .d
        .next_with(&mut rig.k, 0, |_| panic!(), |_, _| b"start".to_vec())
        .unwrap();
    let refused = rig.d.bind_exclusive(&mut rig.k, call).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
    // Revoking A cancels its own turn but never terminates the worker that B
    // still shares.
    assert!(rig.k.revoke(None, a, Rights::RUN, |_, _, _| true));
    let reports = rig.pump_until(|r| {
        r.iter().any(|report| {
            matches!(
                report,
                Report::CallIsolated { .. } | Report::Completed { .. }
            )
        })
    });
    assert!(
        !reports
            .iter()
            .any(|report| matches!(report, Report::Terminated { .. })),
        "a shared worker is not terminated for one caller: {reports:?}"
    );
    assert!(
        rig.d.worker().is_some_and(|worker| !worker.exited(0).unwrap_or(true)),
        "the shared worker is still alive"
    );
    let _ = b;
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn output_quota_terminates_or_restarts_the_worker() {
    let dir = root("quota-output");
    let mut policy = DeployPolicy::default();
    policy.quota.output_bytes_per_call = 64;
    policy.quota.on_exceed = ExceedAction::Terminate;
    let mut rig = Rig::new(&dir, policy);
    let v1 = rig.deploy(TALKATIVE, "rust", 1);
    rig.activate(v1);
    assert_eq!(rig.round_trip(json!(2)), json!("short"));

    let (_, reply) = rig.call(json!(1));
    let reports = rig.pump_until(|r| {
        r.iter()
            .any(|r| matches!(r, Report::Terminated { id, .. } if *id == v1))
    });
    assert!(reports.contains(&Report::QuotaExceeded {
        id: v1,
        kind: QuotaKind::Output,
        action: ExceedAction::Terminate,
    }));
    assert_eq!(rig.poll(&reply), Poll::Cancelled);
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Unhealthy);
    assert_eq!(rig.d.active(), None);
    drop(rig);
    cleanup(&dir);

    let dir = root("quota-output-restart");
    let mut policy = DeployPolicy::default();
    policy.quota.output_bytes_per_call = 64;
    policy.quota.on_exceed = ExceedAction::Restart;
    let mut rig = Rig::new(&dir, policy);
    let v2 = rig.deploy(TALKATIVE, "rust", 1);
    rig.activate(v2);
    let (_, reply) = rig.call(json!(1));
    rig.pump_until(|r| {
        r.iter().any(|r| {
            matches!(
                r,
                Report::Crashed {
                    action: CrashAction::Restarted,
                    ..
                }
            )
        })
    });
    assert_eq!(rig.poll(&reply), Poll::Cancelled);
    rig.await_phase(v2, Phase::Active);
    assert_eq!(rig.round_trip(json!(2)), json!("short"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn cpu_quota_restarts_the_worker() {
    let dir = root("quota-cpu");
    let mut policy = DeployPolicy::default();
    policy.quota.cpu_time = Duration::from_millis(150);
    policy.quota.on_exceed = ExceedAction::Restart;
    let mut rig = Rig::new(&dir, policy);
    let v1 = rig.deploy(SPIN, "rust", 1);
    rig.activate(v1);

    let (_, reply) = rig.call(json!(1));
    let reports = rig.pump_until(|r| {
        r.iter().any(|r| {
            matches!(
                r,
                Report::Crashed {
                    action: CrashAction::Restarted,
                    ..
                }
            )
        })
    });
    assert!(reports.contains(&Report::QuotaExceeded {
        id: v1,
        kind: QuotaKind::Cpu,
        action: ExceedAction::Restart,
    }));
    assert_eq!(rig.poll(&reply), Poll::Cancelled);
    rig.await_phase(v1, Phase::Active);
    assert_eq!(rig.round_trip(json!(2)), json!("ok:2"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn memory_quota_denies_an_oversized_allocation() {
    let dir = root("quota-memory");
    let mut policy = DeployPolicy::default();
    policy.quota.memory_bytes = 16 << 20;
    let mut rig = Rig::new(&dir, policy);
    let v1 = rig.deploy(HUNGRY, "rust", 1);
    rig.activate(v1);
    assert_eq!(rig.round_trip(json!(1)), json!("denied"));
    assert_eq!(rig.round_trip(json!(2)), json!("ok"));
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Active);
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn queued_calls_fail_when_a_crash_rolls_back() {
    let dir = root("queued-crash");
    let mut policy = DeployPolicy::default();
    policy.crash = CrashPolicy::Rollback;
    let mut rig = Rig::new(&dir, policy).ordered();
    let v1 = rig.deploy(THRESHOLD, "rust", 1);
    rig.activate(v1);
    let v2 = rig.deploy(CRASH, "rust", 1);
    rig.activate(v2);

    // Concurrency 1: the first call runs on v2 and kills it, the second waits
    // in v2's kernel queue.
    let (_, reply_first) = rig.call(json!(666));
    let reply_second = rig.enqueue(json!(1));
    let reports = rig.pump_until(|r| {
        r.iter()
            .any(|r| matches!(r, Report::Crashed { id, .. } if *id == v2))
    });
    assert!(reports.contains(&Report::QueueDropped { id: v2, calls: 1 }));
    assert_eq!(rig.poll(&reply_first), Poll::Cancelled);
    assert_eq!(rig.poll(&reply_second), Poll::Cancelled);
    assert_eq!(rig.d.active(), Some(v1));
    assert_eq!(rig.k.bound_triggers(v2.0), 0);

    // No turn is left on the endpoint, so its slot can retire and be reused.
    let endpoint = rig.endpoint.unwrap();
    assert!(rig.k.revoke(None, endpoint, Rights::FIRE, |_, _, _| true));
    rig.endpoint = Some(
        rig.k
            .register_trigger(
                1,
                limits(1).rights,
                Trigger {
                    target: Target::Program(v1.0),
                    source: Source::Signal,
                    expires_us: u64::MAX,
                    max_fires: 1000.try_into().unwrap(),
                    policy: Some(Policy::Ordered),
                },
            )
            .expect("slot retired"),
    );
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn queued_calls_fail_on_hard_stop_and_reclaim() {
    let dir = root("queued-stop");
    let mut rig = Rig::new(&dir, DeployPolicy::default()).ordered();
    let v1 = rig.deploy(SLOW, "rust", 1);
    rig.activate(v1);

    let (_, reply_a) = rig.call(json!(400));
    let reply_b = rig.enqueue(json!(1));
    assert!(rig.d.hard_stop(&mut rig.k, v1));
    let reports = rig.pump_until(|r| {
        r.iter()
            .any(|r| matches!(r, Report::Terminated { id, .. } if *id == v1))
    });
    assert!(reports.contains(&Report::QueueDropped { id: v1, calls: 1 }));
    assert_eq!(rig.poll(&reply_a), Poll::Cancelled);
    assert_eq!(rig.poll(&reply_b), Poll::Cancelled);

    // The trigger is still bound to the stopped version: a later call queues
    // into a version that no longer dispatches and must not wait forever.
    let reply_c = rig.enqueue(json!(2));
    assert!(rig.d.retire(&mut rig.k, v1));
    let reports = rig.d.take_reports();
    assert!(reports.contains(&Report::QueueDropped { id: v1, calls: 1 }));
    assert_eq!(rig.poll(&reply_c), Poll::Cancelled);
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Retired);
    assert!(!rig.d.artifact_dir(v1).exists());
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn isolated_call_without_reply_does_not_block_reclaim() {
    let dir = root("tombstone");
    let mut policy = DeployPolicy::default();
    policy.watchdog = Watchdog {
        call_timeout: Duration::from_secs(30),
        hang_grace: None,
        on_timeout: TimeoutAction::IsolateCall,
    };
    let mut rig = Rig::new(&dir, policy);
    let v1 = rig.deploy(NONCOOPERATIVE, "rust", 1);
    rig.activate(v1);
    let (_, first) = rig.send("start");
    assert_eq!(rig.await_reply(&first), json!("running"));
    let (call, second) = rig.send("again");
    assert!(rig.d.cancel(&mut rig.k, call));
    assert_eq!(rig.poll(&second), Poll::Cancelled);

    let v2 = rig.deploy(V2, "rust", 1);
    rig.activate(v2);
    rig.settle();
    // The isolated call still waits for a reply that never comes, but it holds
    // no turn, so the drained version is idle and can be reclaimed.
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Ready);
    assert!(rig.d.retire(&mut rig.k, v1));
    assert_eq!(rig.d.status(v1).unwrap().phase, Phase::Retired);
    assert!(!rig.d.artifact_dir(v1).exists());
    assert_eq!(rig.round_trip(json!(200)), json!("v2:hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn hang_detection_falls_back_to_the_call_timeout() {
    let dir = root("hang-fallback");
    let mut policy = DeployPolicy::default();
    policy.watchdog = Watchdog {
        call_timeout: Duration::from_millis(200),
        hang_grace: None,
        on_timeout: TimeoutAction::IsolateCall,
    };
    let mut rig = Rig::new(&dir, policy);
    let v1 = rig.deploy(NONCOOPERATIVE, "rust", 1);
    rig.activate(v1);
    let (_, first) = rig.send("start");
    assert_eq!(rig.await_reply(&first), json!("running"));
    let (second_call, second) = rig.send("again");
    let reports = rig.pump_until(|r| r.iter().any(|r| matches!(r, Report::Hung { .. })));
    assert!(reports.contains(&Report::CallIsolated {
        id: v1,
        call: second_call,
        reason: IsolateReason::TimedOut,
    }));
    assert_eq!(rig.poll(&second), Poll::Cancelled);
    rig.await_phase(v1, Phase::Active);
    let (_, again) = rig.send("start");
    assert_eq!(rig.await_reply(&again), json!("running"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn rejected_named_route_leaves_the_new_revision_uninstalled() {
    check_rejected_named_route(false);
}

#[cfg(windows)]
#[test]
fn stopped_named_route_cannot_silently_activate_an_incompatible_revision() {
    check_rejected_named_route(true);
}

#[cfg(windows)]
fn export_entry(k: &mut Kernel, id: SubmissionId, name: &str) -> Target {
    use hyperreactor_kernel::entries::{Access, Entry};
    k.export(
        id.0,
        name,
        Entry {
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights: limits(1).rights,
        },
    )
    .unwrap()
}

#[cfg(windows)]
fn named_endpoint(rig: &mut Rig, first: SubmissionId) -> Handle {
    use hyperreactor_kernel::{
        Ring,
        contract::{
            TriggerConfig,
            config::{ProgramRef, SignalSpec, SourceKind, TargetKind},
        },
    };

    let rights = limits(1).rights;
    let target = export_entry(&mut rig.k, first, "run");
    let mut config = TriggerConfig::default();
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: first.0,
        version: None,
        function: "run".into(),
    });
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec { name: "*".into() });
    config.limits.expires_at_us = Some(60_000_000);
    let h = rig
        .k
        .register_config(1, Ring::Reactor, rights, config.into(), 0)
        .unwrap();
    rig.endpoint = Some(h);
    let caller = rig.caller.as_ref().unwrap().source();
    assert!(rig.k.set_call_grant(caller, target, true));
    h
}

#[cfg(windows)]
#[test]
fn named_route_switch_keeps_the_old_reply_and_requires_a_new_entry_grant() {
    use hyperreactor_kernel::contract::ConfigVersion;
    const WORKER: &str = r#"
use std::io::{self, BufRead};
fn main() {
    println!("ready");
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let parts: Vec<_> = line.splitn(4, ' ').collect();
        assert_eq!(parts[0], "CALL1");
        println!("CALL1 {} v1-{}-{}", parts[1], parts[2], parts[3]);
    }
}
"#;
    let dir = root("named-switch");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    rig.d = deployer(&dir, DeployPolicy::default()).with_call_protocol();
    let first = rig.deploy(WORKER, "rust", 1);
    let second = rig.deploy(&WORKER.replace("v1-", "v2-"), "rust", 1);
    // Install both revisions and publish their immutable entry tables.
    rig.d.switch(&mut rig.k, second).unwrap();
    export_entry(&mut rig.k, second, "run");
    let destination = export_entry(&mut rig.k, second, "reset");
    rig.d.switch(&mut rig.k, first).unwrap();
    export_entry(&mut rig.k, first, "reset");
    let h = named_endpoint(&mut rig, first);
    let (call, reply) = rig.call(json!(5));
    assert_eq!(rig.d.call_version(call), Some(first));
    let mut edit = (**rig.k.config(h).unwrap()).clone();
    edit.target.program.as_mut().unwrap().function = "reset".into();
    rig.k
        .replace_config(h, edit.into(), ConfigVersion::new(2).unwrap(), 1)
        .unwrap();
    rig.d.switch(&mut rig.k, second).unwrap();
    assert_eq!(rig.k.config_version(h), Some(1));
    assert_eq!(rig.await_reply(&reply), json!("v1-run-5"));
    assert_eq!(rig.k.config_version(h), Some(3));
    assert_eq!(rig.k.target(h), Some(destination));

    let caller = rig.caller.as_ref().unwrap();
    assert!(
        rig.k
            .call(caller, h, json!(6), 1, |_, _| true, || false)
            .is_none()
    );
    assert!(rig.k.set_call_grant(caller.source(), destination, true));
    let (call, reply) = rig.call(json!(7));
    assert_eq!(rig.d.call_version(call), Some(second));
    assert_eq!(rig.await_reply(&reply), json!("v2-reset-7"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
fn check_rejected_named_route(stopped: bool) {
    let dir = root("named-route");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let first = rig.deploy(THRESHOLD, "rust", 1);
    rig.d.switch(&mut rig.k, first).unwrap();
    let h = named_endpoint(&mut rig, first);
    let target = rig.k.resolve(first.0, "run").unwrap();
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));

    // Ready workers have no named entries until the host exports them.
    let second = rig.deploy(V2, "rust", 1);
    if stopped {
        assert!(rig.d.hard_stop(&mut rig.k, first));
        rig.pump_until(|reports| {
            reports
                .iter()
                .any(|report| matches!(report, Report::Terminated { id, .. } if *id == first))
        });
    }
    let previous = (!stopped).then_some(first);
    assert_eq!(rig.d.active(), previous);
    rig.d.take_reports();
    assert_eq!(rig.k.program_version(second.0), None);
    assert_eq!(
        rig.d.switch(&mut rig.k, second),
        Err(SwitchError::TriggerRejected)
    );
    assert_eq!(
        rig.k.program_version(second.0),
        None,
        "failed cutover installed a program"
    );
    assert_eq!(rig.d.active(), previous);
    assert_eq!(rig.d.status(second).unwrap().phase, Phase::Ready);
    assert_eq!(rig.k.target(h), Some(target));
    assert_eq!(rig.k.config_version(h), Some(1));
    assert!(
        !rig.d
            .take_reports()
            .iter()
            .any(|r| matches!(r, Report::Activated { .. }))
    );
    if !stopped {
        assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    }

    // Removing the incompatible route makes the same worker usable.
    assert!(rig.k.revoke(None, h, Rights::FIRE, |_, _, _| true));
    rig.endpoint = None;
    rig.activate(second);
    assert_eq!(rig.round_trip(json!(200)), json!("v2:hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn a_new_revision_cannot_move_a_deployment_to_another_kernel() {
    let dir = root("kernel-owner");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let first = rig.deploy(THRESHOLD, "rust", 1);
    rig.activate(first);
    let endpoint = rig.endpoint.unwrap();
    let second = rig.deploy(V2, "rust", 1);
    let mut other = Kernel::new(4);
    rig.d.take_reports();

    assert_eq!(
        rig.d.switch(&mut other, second),
        Err(SwitchError::KernelRejected)
    );
    assert_eq!(rig.d.active(), Some(first));
    assert_eq!(rig.d.status(second).unwrap().phase, Phase::Ready);
    assert_eq!(other.program_version(second.0), None);
    assert_eq!(rig.k.program_version(second.0), None);
    assert_eq!(rig.k.target(endpoint), Some(Target::Program(first.0)));
    assert!(
        !rig.d
            .take_reports()
            .iter()
            .any(|r| matches!(r, Report::Activated { .. }))
    );
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));

    rig.activate(second);
    assert_eq!(rig.round_trip(json!(200)), json!("v2:hit"));
    rig.d.take_reports();
    assert_eq!(
        rig.d.rollback(&mut other),
        Err(RollbackError::KernelRejected)
    );
    assert_eq!(rig.d.active(), Some(second));
    assert_eq!(other.program_version(first.0), None);
    assert_eq!(rig.k.target(endpoint), Some(Target::Program(second.0)));
    assert!(
        !rig.d
            .take_reports()
            .iter()
            .any(|r| matches!(r, Report::Activated { .. } | Report::RolledBack { .. }))
    );
    assert_eq!(rig.d.rollback(&mut rig.k), Ok(first));
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
fn unrelated_invocation(k: &mut Kernel, id: SubmissionId) -> Handle {
    assert!(k.install_program(id.0, limits(1)));
    let h = k
        .register_trigger(
            2,
            limits(1).rights,
            Trigger {
                target: Target::Program(id.0),
                source: Source::External,
                expires_us: u64::MAX,
                max_fires: 4.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    let turn = k.trigger(h, Event::External, 1, || false).unwrap();
    k.enqueue_program(Invocation { turn, event: 41 }).unwrap();
    h
}

#[cfg(windows)]
#[test]
fn failed_install_does_not_own_the_existing_program_queue() {
    let dir = root("uninstalled-queue");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let id = rig.deploy(THRESHOLD, "rust", 1);
    let h = unrelated_invocation(&mut rig.k, id);
    assert_eq!(
        rig.d.switch(&mut rig.k, id),
        Err(SwitchError::KernelRejected)
    );
    assert!(rig.d.retire(&mut rig.k, id));
    assert!(rig.k.pending_invocation(id.0, h, 41));
    let reports = rig.d.pump(&mut rig.k);
    assert!(
        !reports
            .iter()
            .any(|report| matches!(report, Report::QueueDropped { .. }))
    );
    let item = rig.k.next_program(id.0, 2, |_| panic!()).unwrap();
    assert_eq!(item.event, 41);
    rig.k.fail(item.turn);
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn failed_install_does_not_own_the_existing_program_route() {
    let dir = root("uninstalled-route");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let id = rig.deploy(THRESHOLD, "rust", 1);
    let h = unrelated_invocation(&mut rig.k, id);
    assert_eq!(
        rig.d.switch(&mut rig.k, id),
        Err(SwitchError::KernelRejected)
    );
    let next = rig.deploy(V2, "rust", 1);
    rig.activate(next);
    assert_eq!(rig.k.target(h), Some(Target::Program(id.0)));
    assert_eq!(rig.round_trip(json!(200)), json!("v2:hit"));
    let item = rig.k.next_program(id.0, 2, |_| panic!()).unwrap();
    assert_eq!(item.event, 41);
    rig.k.fail(item.turn);
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn foreign_kernel_cannot_feed_a_same_numbered_program_to_the_worker() {
    let dir = root("foreign-queue");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let id = rig.deploy(THRESHOLD, "rust", 1);
    rig.activate(id);
    let mut other = Kernel::new(4);
    let h = unrelated_invocation(&mut other, id);
    assert!(
        rig.d
            .next(&mut other, 1, |_| panic!("foreign cancellation"))
            .is_none()
    );
    assert!(other.pending_invocation(id.0, h, 41));
    assert_eq!(rig.d.status(id).unwrap().inflight, 0);
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    let local = other.next_program(id.0, 2, |_| panic!()).unwrap();
    assert_eq!(local.event, 41);
    other.fail(local.turn);
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn foreign_kernel_cannot_consume_owner_reports_or_replies() {
    let dir = root("foreign-pump");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let id = rig.deploy(THRESHOLD, "rust", 1);
    rig.activate(id);
    let (_, reply) = rig.call(json!(200));
    let mut other = Kernel::new(4);
    assert!(rig.d.pump(&mut other).is_empty());
    let reports = rig.d.take_reports();
    assert!(reports.contains(&Report::Activated { id }));
    assert_eq!(rig.await_reply(&reply), json!("hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn foreign_kernel_cannot_cancel_an_owners_call_or_stop_its_worker() {
    let dir = root("foreign-stop");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let id = rig.deploy(THRESHOLD, "rust", 1);
    rig.activate(id);
    let (call, reply) = rig.call(json!(200));
    let mut other = Kernel::new(4);
    assert_eq!(
        rig.d.bind_exclusive(&mut other, call).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert!(!rig.d.cancel(&mut other, call));
    assert!(!rig.d.hard_stop(&mut other, id));
    rig.d.shutdown(&mut other);
    assert_eq!(rig.d.status(id).unwrap().phase, Phase::Active);
    assert_eq!(rig.await_reply(&reply), json!("hit"));
    assert_eq!(rig.round_trip(json!(4)), json!("idle"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn foreign_kernel_cannot_reclaim_a_ready_worker() {
    let dir = root("foreign-reclaim");
    let mut policy = DeployPolicy::default();
    policy.keep_recent = 0;
    let mut rig = Rig::new(&dir, policy);
    let active = rig.deploy(THRESHOLD, "rust", 1);
    rig.activate(active);
    let spare = rig.deploy(V2, "rust", 1);
    let mut other = Kernel::new(4);
    assert!(!rig.d.retire(&mut other, spare));
    assert!(rig.d.gc(&mut other).is_empty());
    assert_eq!(rig.d.status(spare).unwrap().phase, Phase::Ready);
    assert_eq!(rig.d.gc(&mut rig.k), vec![spare]);
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn failed_install_does_not_own_another_queue_in_the_bound_kernel() {
    let dir = root("uninstalled-in-owner");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let active = rig.deploy(THRESHOLD, "rust", 1);
    rig.activate(active);
    let collision = rig.deploy(V2, "rust", 1);
    let h = unrelated_invocation(&mut rig.k, collision);
    assert_eq!(
        rig.d.switch(&mut rig.k, collision),
        Err(SwitchError::KernelRejected)
    );
    assert!(rig.d.retire(&mut rig.k, collision));
    assert_eq!(rig.d.active(), Some(active));
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    assert!(rig.k.pending_invocation(collision.0, h, 41));
    let item = rig.k.next_program(collision.0, 2, |_| panic!()).unwrap();
    assert_eq!(item.event, 41);
    rig.k.fail(item.turn);
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn switch_rejects_a_trigger_above_the_target_limits() {
    let dir = root("rights");
    let ceiling = Limits {
        rights: Rights::ALL,
        ..limits(4)
    };
    let mut rig = Rig::with_ceiling(&dir, DeployPolicy::default(), ceiling);
    let wide = Limits {
        rights: limits(1).rights | Rights::HID,
        ..limits(1)
    };
    let v1 = rig
        .d
        .submit(THRESHOLD, "rust", wide, TrustLevel::Trusted)
        .unwrap();
    assert_eq!(rig.d.wait(v1, BUILD).unwrap().phase, Phase::Ready);
    rig.d.switch(&mut rig.k, v1).unwrap();
    let endpoint = rig
        .k
        .register_trigger(
            1,
            wide.rights,
            Trigger {
                target: Target::Program(v1.0),
                source: Source::Signal,
                expires_us: u64::MAX,
                max_fires: 1000.try_into().unwrap(),
                policy: Some(Policy::Parallel),
            },
        )
        .expect("endpoint");
    rig.endpoint = Some(endpoint);

    // The next version does not cover HID, so the bound trigger may not move.
    let v2 = rig.deploy(V2, "rust", 1);
    assert_eq!(
        rig.d.switch(&mut rig.k, v2),
        Err(SwitchError::TriggerRejected)
    );
    assert_eq!(rig.k.target(endpoint), Some(Target::Program(v1.0)));
    assert_eq!(rig.d.active(), Some(v1));
    assert_eq!(rig.d.status(v2).unwrap().phase, Phase::Ready);
    assert_eq!(rig.k.bound_triggers(v2.0), 0);
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));

    // A version that covers the trigger's rights can take over.
    let v3 = rig
        .d
        .submit(THRESHOLD, "rust", wide, TrustLevel::Trusted)
        .unwrap();
    assert_eq!(rig.d.wait(v3, BUILD).unwrap().phase, Phase::Ready);
    rig.d.switch(&mut rig.k, v3).unwrap();
    assert_eq!(rig.k.target(endpoint), Some(Target::Program(v3.0)));
    assert_eq!(rig.round_trip(json!(200)), json!("hit"));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn managed_roi_round_trip() {
    use hyperreactor_kernel::{frames::FramePool, roi::Roi};
    const WORKER: &str = r#"
use std::io::{self, BufRead};
use crate::hrt_roi::*;
const _: () = assert!(option_env!("CARGO_MANIFEST_DIR").is_none());
fn main() {
    println!("ready");
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        if !line.starts_with("ROI1 ") { println!("{}", line); continue; }
        let f:Vec<_> = line.splitn(10,' ').collect();
        assert_eq!(&f[3..7], &["1","0","1","2"]);
        assert_eq!(f[8],"123");
        let h:usize = f[2].parse().unwrap();
        unsafe {
            assert!(MapViewOfFile(h,2,0,0,8).is_null());
            let p = MapViewOfFile(h,4,0,0,8);
            assert!(!p.is_null());
            assert_eq!(std::slice::from_raw_parts(p,8), &[4,5,6,7,16,17,18,19]);
            assert_ne!(UnmapViewOfFile(p),0);
            assert_ne!(CloseHandle(h),0);
        }
        let ticket = if f[9]=="false" { "wrong" } else { f[1] };
        println!("ROI1 {} {}", ticket, f[9]);
    }
}
"#;
    let dir = root("roi");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    rig.d = deployer(&dir, DeployPolicy::default()).with_roi_protocol();
    let id = rig.deploy(WORKER, "rust", 1);
    rig.activate(id);
    let mut pool = FramePool::new(Roi::new(0, 0, 3, 2).unwrap(), 2).unwrap();
    pool.try_publish(123, |bytes| {
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = i as u8;
        }
        Ok(())
    })
    .unwrap();
    let frame = |r: &Rig, pool: &FramePool| r.k.frame_ref(r.caller.as_ref().unwrap(), pool).unwrap();
    let crop = |r: &Rig, pool: &FramePool| frame(r, pool).restrict(Roi::new(1, 0, 1, 2).unwrap()).unwrap();
    let denied = rig.enqueue((json!(true), frame(&rig, &pool)));
    let mut dropped = Vec::new();
    assert!(rig.d.next(&mut rig.k, 1, |event| dropped.push(event)).is_none());
    assert_eq!(dropped, [1]);
    assert!(matches!(rig.poll(&denied), Poll::Cancelled));
    assert!(!rig.d.take_reports().iter().any(|r| matches!(r, Report::Fault { .. })));
    let reply = rig.enqueue((json!("two words"), crop(&rig, &pool)));
    rig.d.next(&mut rig.k, 1, |_| {}).unwrap();
    // Keep the reply unpumped. Neither of the two capture slots may be
    // pinned by the worker's outstanding read-only crop.
    for _ in 0..4 {
        assert!(pool.try_publish(123, |pixels| {
            for (i, byte) in pixels.iter_mut().enumerate() { *byte = i as u8; }
            Ok(())
        }).unwrap().is_some());
    }
    assert_eq!(rig.await_reply(&reply), json!("two words"));
    assert_eq!(rig.round_trip(json!(42)), json!(42));
    let _cancelled = rig.enqueue((json!(true), crop(&rig, &pool)));
    let call = rig.d.next(&mut rig.k, 1, |_| {}).unwrap();
    assert!(rig.d.cancel(&mut rig.k, call));
    rig.pump_until(|reports| {
        reports
            .iter()
            .any(|r| matches!(r, Report::LateReply { call: c, .. } if *c == call))
    });
    let revoked = rig.enqueue((json!(true), crop(&rig, &pool)));
    rig.d.next(&mut rig.k, 1, |_| {}).unwrap();
    let issuer = rig.caller.as_ref().unwrap().source();
    assert!(rig.k.revoke(None, issuer, Rights::VIEW, |_, _, _| true));
    assert!(matches!(rig.poll(&revoked), Poll::Cancelled));
    rig.pump_until(|reports| {
        reports
            .iter()
            .any(|r| matches!(r, Report::LateReply { .. }))
    });
    assert!(matches!(rig.poll(&revoked), Poll::Cancelled));
    rig.k.finish(rig.caller.take().unwrap(), Decision::Renew);
    let fresh = rig.k.register(2, Rights::ALL).unwrap();
    rig.caller = Some(rig.k.dispatch(fresh).unwrap());
    let _bad = rig.enqueue((json!(false), crop(&rig, &pool)));
    rig.d.next(&mut rig.k, 1, |_| {}).unwrap();
    rig.pump_until(|reports| reports.iter().any(|r| matches!(r, Report::Fault { detail, .. } if detail == "invalid ROI acknowledgement")));
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn failed_build_and_retirement_leave_foreign_directories_intact() {
    let dir = root("occupied");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let expected = SubmissionId(10_000);
    let temp = rig.d.staging_dir(expected);
    let artifact = rig.d.artifact_dir(expected);
    for path in [&temp, &artifact] {
        std::fs::create_dir(path).unwrap();
        std::fs::write(path.join("marker"), b"prior deployment").unwrap();
    }
    let id = rig.d.submit(THRESHOLD, "rust", limits(1), TrustLevel::Trusted).unwrap();
    assert_eq!(id, expected);
    assert_eq!(rig.d.wait(id, BUILD).unwrap().phase, Phase::Failed);
    assert!(rig.d.retire(&mut rig.k, id));
    for path in [temp, artifact] {
        assert_eq!(std::fs::read(path.join("marker")).unwrap(), b"prior deployment");
    }
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn occupied_artifact_and_reused_staging_survive_cleanup() {
    let dir = root("artifact-conflict");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let expected = SubmissionId(10_000);
    let artifact = rig.d.artifact_dir(expected);
    std::fs::create_dir(&artifact).unwrap();
    std::fs::write(artifact.join("marker"), b"original").unwrap();
    let id = rig.d.submit(THRESHOLD, "rust", limits(1), TrustLevel::Trusted).unwrap();
    assert_eq!(rig.d.wait(id, BUILD).unwrap().phase, Phase::Failed);
    let temp = rig.d.staging_dir(id);
    std::fs::create_dir(&temp).unwrap();
    std::fs::write(temp.join("marker"), b"new owner").unwrap();
    assert!(rig.d.retire(&mut rig.k, id));
    assert_eq!(std::fs::read(artifact.join("marker")).unwrap(), b"original");
    assert_eq!(std::fs::read(temp.join("marker")).unwrap(), b"new owner");
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn ready_reports_staging_cleanup_failure_while_successful() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = root("ready-cleanup-failure");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    let id = rig
        .d
        .submit(THRESHOLD, "rust", limits(1), TrustLevel::Trusted)
        .unwrap();
    let staging = rig.d.staging_dir(id);
    // Hold a file open without delete sharing inside the fresh staging dir
    // while rustc compiles. The successful build must still expose the
    // staging cleanup failure rather than silently dropping it.
    let deadline = Instant::now() + BUILD;
    let mut held = None;
    while held.is_none() {
        if staging.is_dir() {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(staging.join("held-by-test.tmp"))
            {
                Ok(file) => held = Some(file),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
                Err(e) => panic!("could not hold staging file: {e}"),
            }
        }
        assert!(Instant::now() < deadline, "staging dir never appeared: {staging:?}");
        if held.is_none() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let status = rig.d.wait(id, BUILD).unwrap();
    assert_eq!(status.phase, Phase::Ready, "{status:?}");
    assert_eq!(status.sha256.as_deref().map(str::len), Some(64));
    let reports = rig.d.take_reports();
    assert!(
        reports.iter().any(|r| matches!(r, Report::CleanupFailed { id: rid, path } if *rid == id && path == &staging)),
        "Ready success must report staging cleanup failure: {reports:#?}"
    );
    assert!(
        reports.iter().any(|r| matches!(r, Report::Deployed { id: rid, .. } if *rid == id)),
        "build itself still succeeded: {reports:#?}"
    );
    assert!(staging.exists(), "lock kept staging present until released");
    // The fresh Deployer staging is labeled Low by Ownership::create's caller,
    // and a child created inside it during compilation inherits that label.
    for path in [&staging, &staging.join("held-by-test.tmp")] {
        let out = std::process::Command::new("icacls")
            .arg(path)
            .output()
            .expect("icacls available on Windows");
        assert!(out.status.success(), "icacls failed for {path:?}");
        let label = String::from_utf8_lossy(&out.stdout);
        assert!(
            label.contains("Low Mandatory Level"),
            "fresh Deployer staging/child must inherit Low: {path:?}: {label}"
        );
    }
    drop(held);
    drop(rig);
    cleanup(&dir);
}

#[cfg(windows)]
#[test]
fn tagged_worker_routes_out_of_order_and_rejects_duplicate_replies() {
    use hyperreactor_kernel::entries::{Access, Entry};
    let dir = root("tagged-replies");
    let mut rig = Rig::new(&dir, DeployPolicy::default());
    rig.d = deployer(&dir, DeployPolicy::default()).with_call_protocol();
    let id = rig.deploy(r#"
use std::io::{self, BufRead};
fn main() {
    println!("ready");
    let mut input = io::stdin().lock().lines().map_while(Result::ok);
    let mut stale = String::new();
    while let Some(first) = input.next() {
        let a: Vec<_> = first.splitn(4, ' ').collect();
        assert_eq!(a[0], "CALL1");
        if a[2] == "reset" {
            println!("CALL1 {} true", a[1]);
            continue;
        }
        assert_eq!(a[2], "predict");
        let second = input.next().unwrap();
        let b: Vec<_> = second.splitn(4, ' ').collect();
        assert_eq!(b[2], "predict");
        if a[3] == "50" {
            println!("CALL1 {} 999", stale);
        } else {
            println!("CALL1 {} {}", b[1], b[3]);
            println!("CALL1 {} {}", a[1], a[3]);
            stale = a[1].to_owned();
        }
    }
}
"#, "rust", 2);
    rig.d.switch(&mut rig.k, id).unwrap();
    let target = rig.k.export(id.0, "predict", Entry {
        access: Access::Concurrent(limits(2).concurrency),
        default: Policy::Parallel,
        rights: limits(2).rights,
    }).unwrap();
    let reset = rig.k.export(id.0, "reset", Entry {
        access: Access::Exclusive,
        default: Policy::Ordered,
        rights: limits(2).rights,
    }).unwrap();
    let reset_endpoint = rig.k.register_trigger(2, limits(2).rights, Trigger {
        target: reset, source: Source::Signal, expires_us: u64::MAX,
        max_fires: 10.try_into().unwrap(), policy: Some(Policy::Ordered),
    }).unwrap();
    rig.endpoint = rig.k.register_trigger(1, limits(2).rights, Trigger {
        target, source: Source::Signal, expires_us: u64::MAX,
        max_fires: 10.try_into().unwrap(), policy: Some(Policy::Parallel),
    });
    assert!(rig.k.set_call_grant(rig.caller.as_ref().unwrap().source(), target, true));
    let caller = rig.caller.as_ref().unwrap();
    assert!(rig.k.call(caller, reset_endpoint, json!(0), 1, |_, _| true, || false).is_none());
    assert!(rig.k.set_call_grant(caller.source(), reset, true));
    let (_, first) = rig.call(json!(10));
    let (_, second) = rig.call(json!(20));
    let predict = rig.endpoint.replace(reset_endpoint);
    let reset_reply = rig.enqueue(json!(0));
    rig.settle();
    rig.endpoint = predict;
    assert_eq!(rig.await_reply(&second), json!(20));
    assert_eq!(rig.await_reply(&first), json!(10));
    assert!(rig.d.next(&mut rig.k, 1, |_| panic!()).is_some());
    let third = rig.enqueue(json!(30));
    // Even though another execution slot is free, reset holds the instance.
    rig.settle();
    assert_eq!(rig.await_reply(&reset_reply), json!(true));
    let cancel = rig.d.next(&mut rig.k, 1, |_| panic!()).unwrap();
    let late = third;
    assert!(rig.d.cancel(&mut rig.k, cancel));
    let (_, fourth) = rig.call(json!(40));
    assert_eq!(rig.await_reply(&fourth), json!(40));
    assert!(matches!(rig.poll(&late), Poll::Cancelled));
    let (_, fifth) = rig.call(json!(50));
    let (_, sixth) = rig.call(json!(60));
    let deadline = Instant::now() + CALL;
    loop {
        let reports = rig.d.pump(&mut rig.k);
        if reports.iter().any(|report| matches!(report, Report::Fault { detail, .. }
            if detail.contains("CALL1"))) {
            break;
        }
        assert!(Instant::now() < deadline, "no duplicate reply fault");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(matches!(rig.poll(&fifth), Poll::Cancelled));
    assert!(matches!(rig.poll(&sixth), Poll::Cancelled));
    drop(rig);
    cleanup(&dir);
}
