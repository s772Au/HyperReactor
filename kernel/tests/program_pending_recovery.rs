//! Real Program device-backed effect pending across a hard child-process kill.
//! Durable archive/checkpoint are reopened by a fresh Host; old work is reported
//! once and never reissued, and a later explicit delivery starts new work only.
use hyperreactor_kernel::{
    security::{Mode, Policy as SecurityPolicy, Rule}, tools::Action, Rights, Ring,
    contract::{TriggerConfig, Status, config::{ExternalSpec, ProgramRef, RenewMode, SourceKind, TargetKind}},
    entries::Access,
    host::{Host, HostDeps, ManualClock, config::{HostConfig, ArchiveMode, CheckpointMode}, program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec}, testing::{RecordingDevice, RecordingOutput, scene}},
    obs::EventKind,
    programs::{Limits, Policy},
    triggers::Event,
};
use serde_json::json;
use std::{path::{Path, PathBuf}, sync::Arc, time::{Duration, Instant}};
const NOW: u64 = 7_000_000;
fn open_policy() -> SecurityPolicy { let mut p = SecurityPolicy::default(); for r in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] { p.set(r, Mode::Off); } p }
fn config(dir: &Path) -> HostConfig {
    let mut c = HostConfig::default(); c.tools.enabled = false; c.concurrency.slots = 8; c.security.policy = open_policy();
    c.archive.path = Some(dir.join("archive.sqlite").to_string_lossy().into_owned()); c.archive.mode = Some(ArchiveMode::Durable);
    c.checkpoint.mode = CheckpointMode::Durable; c.checkpoint.path = Some(dir.join("state.json").to_string_lossy().into_owned()); c
}
fn registry() -> ProgramRegistry {
    let body = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        ctx.act(Action::Click { x: 31, y: 42 }).map_err(|e| format!("{e:?}"))?;
        // Only reached if a fresh parent explicitly supplies a receipt; the
        // killed child remains blocked in ctx.act while its click is pending.
        Ok(())
    });
    let limits = Limits { concurrency: 2.try_into().unwrap(), pending_per_trigger: 4.try_into().unwrap(), default: Policy::Ordered, rights: Rights::ALL };
    let mut r = ProgramRegistry::new();
    r.install(ProgramSpec::new(90, limits).entry(EntrySpec { name: "run".into(), access: Access::Concurrent(1.try_into().unwrap()), default: Policy::Ordered, rights: Rights::ALL, body: Body::Thread(body) }));
    r
}
fn trigger() -> TriggerConfig {
    let mut c = TriggerConfig::default(); c.source.kind = SourceKind::External; c.source.external = Some(ExternalSpec { channel: "go".into() });
    c.target.kind = TargetKind::Program; c.target.program = Some(ProgramRef { id: 90, version: None, function: "run".into() });
    c.limits.max_fires = Some(4); c.limits.expires_at_us = Some(NOW + 500_000_000); c.lifecycle.renew_mode = RenewMode::Auto; c
}
fn open(dir: &Path, device: Arc<RecordingDevice>) -> Host {
    let mut deps = HostDeps::new(device); deps.output = Arc::new(RecordingOutput::new()); deps.programs = registry(); deps.clock = Arc::new(ManualClock::new(NOW));
    Host::try_new(config(dir), deps).expect("open durable Host")
}
fn wait_scene(host: &mut Host) { for i in 0..800 { host.step(NOW + 1 + i * 10); if host.scene().observed { break; } std::thread::sleep(Duration::from_millis(1)); } assert!(host.scene().observed, "scene observed"); }
fn event_line(e: &hyperreactor_kernel::obs::ObsEvent) -> String { format!("kind={} round={:?} data={}", e.kind.as_str(), e.round, e.data) }

#[test]
fn program_pending_kill_worker() {
    let Ok(dir) = std::env::var("HR_PROGRAM_PENDING_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/program-pending", 1, 1))); device.hold_acts(true);
    let mut host = open(&dir, device.clone());
    let h = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger()), NOW).unwrap();
    wait_scene(&mut host);
    host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 50_000);
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.pending_device_effects() == 0 {
        assert!(Instant::now() < deadline, "program click never became device-pending");
        host.step(NOW + 60_000); std::thread::sleep(Duration::from_millis(1));
    }
    // Let the request be fully dispatched and the Program worker wait in ctx.act.
    for _ in 0..20 { host.step(NOW + 70_000); std::thread::sleep(Duration::from_millis(1)); }
    let ev = host.bus().snapshot(0);
    let effects: Vec<String> = ev.iter().filter(|e| matches!(e.kind, EventKind::EffectQueued | EventKind::EffectDispatched | EventKind::EffectApplied | EventKind::EffectRejected | EventKind::EffectUncertain | EventKind::RoundStarted | EventKind::RoundFinished | EventKind::RoundAborted)).map(event_line).collect();
    let round = host.rounds().iter().find(|r| r.id.get() == 1 || r.source == h);
    let ledger = round.map(|r| (r.id.get(), r.ledger.queued, r.ledger.dispatched, r.ledger.applied, r.ledger.rejected, r.ledger.uncertain, r.kind.as_str()));
    let held = device.held_tickets().len();
    assert_eq!(host.pending_device_effects(), 1, "one device-backed Program click is pending");
    assert_eq!(held, 1, "device holds Program click ticket");
    assert_eq!(device.acts().len(), 1, "one physical Program effect reached the device bridge");
    let rev = host.checkpoint_now().expect("checkpoint during pending Program click");
    let debug = json!({"pending_device_effects":host.pending_device_effects(),"held_tickets":held,"device_acts":device.acts().len(),"round_ledger":ledger,"checkpoint_rev":rev,"events":effects});
    std::fs::write(dir.join("debug.json"), serde_json::to_string_pretty(&debug).unwrap()).unwrap();
    std::fs::write(dir.join("worker_ready"), "ready").unwrap();
    loop { std::thread::sleep(Duration::from_millis(50)); }
}

#[test]
fn real_program_device_click_pending_hard_kill_reopen_dedupes_without_replay() {
    let dir = std::env::temp_dir().join(format!("hr-program-pending-recovery-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut child = std::process::Command::new(&exe).arg("--exact").arg("program_pending_kill_worker").arg("--nocapture")
        .env("HR_PROGRAM_PENDING_DIR", &dir).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().expect("spawn Program pending child");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !dir.join("worker_ready").exists() {
        if Instant::now() > deadline { let _ = child.kill(); let out = child.wait_with_output().unwrap(); panic!("Program pending child did not settle: {}", String::from_utf8_lossy(&out.stderr)); }
        if let Ok(Some(status)) = child.try_wait() { let out = child.wait_with_output().unwrap(); panic!("Program pending child exited early {status}: {}", String::from_utf8_lossy(&out.stderr)); }
        std::thread::sleep(Duration::from_millis(20));
    }
    let debug: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("debug.json")).unwrap()).unwrap();
    assert_eq!(debug["pending_device_effects"], json!(1)); assert_eq!(debug["held_tickets"], json!(1)); assert_eq!(debug["device_acts"], json!(1));
    assert_eq!(debug["round_ledger"][1], json!(1)); assert_eq!(debug["round_ledger"][2], json!(1)); assert_eq!(debug["round_ledger"][3], json!(0));
    child.kill().expect("hard kill in-flight Program child"); let status = child.wait().unwrap(); assert!(!status.success(), "child killed");
    // Fresh Host and fresh device over only the durable files left by the dead process.
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/program-pending", 1, 1))); device.hold_acts(true);
    let mut host = open(&dir, device.clone());
    let report = host.recovery_report().expect("recovery report after Program pending kill").clone();
    eprintln!("PROBE245_RECOVERY_REPORT={}", serde_json::to_string(&report).unwrap());
    eprintln!("PROBE245_DEBUG={debug}");
    assert!(report.recovered); assert_eq!(report.restart_policy, "pause");
    let h = host.harness().resolve("T1").unwrap(); assert_eq!(host.kernel().state(h).unwrap().status(), Status::Paused);
    let listed: Vec<_> = report.interrupted.iter().chain(report.abandoned.iter()).chain(report.uncertain.iter()).filter(|i| i.round == Some(1) || i.round_root == Some(1)).collect();
    assert!(!listed.is_empty(), "old Program pending must be reported once in recovery report: {report:?}");
    let ids: Vec<_> = listed.iter().map(|i| i.id.clone()).collect(); for id in &ids { assert_eq!(listed.iter().filter(|i| &i.id == id).count(), 1, "pending listed once: {report:?}"); }
    assert_eq!(report.abandoned.iter().filter(|i| i.kind == "program_request" && i.round == Some(1)).count(), 1, "old Program round reported abandoned once: {report:?}");
    assert_eq!(report.uncertain.len(), 1, "old pending device effect reported uncertain once: {report:?}");
    assert_eq!(report.uncertain[0].kind, "device_effect");
    let uncertain = &report.uncertain[0];
    assert_eq!(uncertain.round, Some(1), "Program pending device effect preserves its round attribution: {uncertain:?}");
    assert_eq!(uncertain.round_root, Some(1), "root attribution preserved: {uncertain:?}");
    assert_eq!(uncertain.epoch, Some(1), "epoch attribution preserved: {uncertain:?}");
    assert_eq!(uncertain.trigger, Some(report.restored_triggers[0].clone()), "trigger attribution matches restored paused Program Trigger: {uncertain:?}");
    assert_eq!(listed.iter().filter(|i| i.id == uncertain.id).count(), 1, "attributed uncertain descriptor still listed once");
    assert!(host.rounds().is_empty(), "old Program round not restored as live"); assert_eq!(host.pending_device_effects(), 0, "old device pending not restored");
    assert_eq!(device.acts().len(), 0, "no old device action replayed"); assert_eq!(device.held_tickets().len(), 0, "no old hold recreated");
    assert_eq!(host.kernel().receipts(h, 0, u64::MAX).count(), 0, "no old receipt reissued");
    let before_fires = host.kernel().state(h).unwrap().fires();
    for i in 0..20 { host.step(NOW + 100_000 + i * 1000); std::thread::sleep(Duration::from_millis(1)); }
    assert_eq!(device.acts().len(), 0, "stepping recovered paused Host must not replay old click");
    assert_eq!(host.kernel().state(h).unwrap().fires(), before_fires, "old Program fires not reissued");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 200_000), 0, "paused trigger ignores delivery"); host.step(NOW + 201_000); assert_eq!(device.acts().len(), 0);
    host.resume_recovered(h).unwrap();
    for i in 0..20 { host.step(NOW + 210_000 + i * 1000); if device.acts().len() > 0 { break; } std::thread::sleep(Duration::from_millis(1)); }
    assert_eq!(device.acts().len(), 0, "explicit resume alone must not replay old pending click");
    // Only a new explicit delivery may start new Program work; it is a new round/effect, not old replay.
    let pre = host.bus().snapshot(0);
    assert!(pre.iter().all(|e| !matches!(e.kind, EventKind::RoundStarted | EventKind::EffectQueued | EventKind::EffectDispatched | EventKind::EffectApplied)), "recovery/resume alone emitted no old effect events");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 300_000), 1, "resumed trigger accepts a new delivery");
    let deadline = Instant::now() + Duration::from_secs(5);
    while device.acts().len() == 0 { assert!(Instant::now() < deadline, "new explicit Program delivery did not act"); host.step(NOW + 301_000); std::thread::sleep(Duration::from_millis(1)); }
    assert_eq!(device.acts().len(), 1, "only the new explicit delivery produced one new held click"); assert_eq!(device.held_tickets().len(), 1);
    let ev = host.bus().snapshot(0);
    let started: Vec<_> = ev.iter().filter(|e| e.kind == EventKind::RoundStarted).collect();
    let dispatched: Vec<_> = ev.iter().filter(|e| e.kind == EventKind::EffectDispatched).collect();
    eprintln!("PROBE245_NEW_ROUND_STARTED={:?}", started.iter().map(|e|(e.round,e.at_us,e.data.clone())).collect::<Vec<_>>());
    eprintln!("PROBE245_NEW_EFFECT_DISPATCHED={:?}", dispatched.iter().map(|e|(e.round,e.at_us,e.data.clone())).collect::<Vec<_>>());
    assert_eq!(started.len(), 1, "only one fresh round after explicit new delivery"); assert!(started[0].at_us >= NOW + 300_000, "fresh round happens after new delivery, not during recovery");
    assert_eq!(dispatched.len(), 1); assert!(dispatched[0].at_us >= NOW + 300_000); assert_eq!(dispatched[0].data["effect_id"], 1, "new round call id starts at 1; old work not replayed");
    assert_eq!(started[0].data["target"], "program");
    assert_eq!(ev.iter().filter(|e| e.kind == EventKind::EffectApplied).count(), 0, "no receipt after hard kill: new pending is unanswered too");
    drop(host); let _ = std::fs::remove_dir_all(&dir);
}
