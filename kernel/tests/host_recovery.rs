//! P08 configuration-level recovery tests: durable host open, checkpoint_now,
//! fail-closed restart, pause/resume, revoked authority and macro retirement.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{ExternalSpec, ProgramRef, RenewMode, SourceKind, TargetKind, Ring as TriggerRing},
        perm::Level,
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::{HostConfig, ArchiveMode, CheckpointMode, RecoveryRestartMode},
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, RecordingOutput, scene},
    },
    macros::{MacroBudget, MacroDef, Principal as MacroPrincipal, Step, StepBody, ReturnStep, ValueTemplate, ValueType, RightsSpec, EffectScope, MacroLifetime},
    programs::{Limits, Policy},
    triggers::Event,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use std::time::Duration;

const NOW: u64 = 5_000_000;
static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hr-recovery-{}-{}-{}", std::process::id(), label, NEXT_DIR.fetch_add(1, Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
fn durable_config(dir: &Path) -> HostConfig {
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 8;
    config.archive.path = Some(dir.join("archive.sqlite").to_string_lossy().into_owned());
    config.archive.mode = Some(ArchiveMode::Durable);
    config.checkpoint.mode = CheckpointMode::Durable;
    config.checkpoint.path = Some(dir.join("state.json").to_string_lossy().into_owned());
    config
}
fn limits() -> Limits { Limits { concurrency: 4.try_into().unwrap(), pending_per_trigger: 8.try_into().unwrap(), default: Policy::Ordered, rights: Rights::ALL } }
fn registry(counter: Arc<AtomicU64>) -> ProgramRegistry {
    let body = Arc::new(move |ctx: &mut ProgramCtx| { counter.fetch_add(1, Ordering::SeqCst); ctx.reply(json!({"ok": true})); Ok(()) });
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(77, limits()).entry(EntrySpec { name: "run".to_owned(), access: Access::Concurrent(1.try_into().unwrap()), default: Policy::Ordered, rights: Rights::ALL, body: Body::Thread(body) }));
    registry
}
fn program_trigger(max_fires: u32) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: "go".to_owned() });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef { id: 77, version: None, function: "run".to_owned() });
    config.limits.max_fires = Some(max_fires);
    config.limits.expires_at_us = Some(NOW + 500_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}
struct Rig { host: Host, counter: Arc<AtomicU64> }
fn host_at(config: HostConfig, registry: ProgramRegistry) -> Rig {
    let counter = Arc::new(AtomicU64::new(0));
    let _ = counter; // counter is provided by caller's registry closure
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/recovery", 1, 1)));
    let output = Arc::new(RecordingOutput::new());
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device);
    deps.output = output;
    deps.programs = registry;
    deps.clock = clock;
    let host = Host::try_new(config, deps).expect("host start");
    Rig { host, counter: Arc::new(AtomicU64::new(0)) }
}
fn rig(dir: &Path, registry: ProgramRegistry) -> Rig { host_at(durable_config(dir), registry) }
fn echo_macro(id: &str, version: u32) -> MacroDef {
    MacroDef {
        id: id.to_owned(), version, name: id.to_owned(), description: String::new(), owner: "T1".to_owned(), ring: TriggerRing::Supervisor,
        params: Vec::new(), returns: ValueType::Text,
        steps: vec![Step { id: "done".to_owned(), after: Vec::new(), output: None, rights: RightsSpec::default(), body: StepBody::Return(ReturnStep { value: ValueTemplate::new(json!("ok")) }) }],
        effects: EffectScope::default(), data_scope: Default::default(),
        budget: MacroBudget { max_model_rounds: 0, max_program_calls: 0, max_effects: 0, max_wall_ms: 1_000, max_steps: 1 },
        lifetime: MacroLifetime::default(), required_rights: RightsSpec::default(),
    }
}
fn write_checkpoint_text(dir: &Path, text: &str) { std::fs::write(dir.join("state.json"), text).unwrap(); }

#[test]
fn configuration_off_is_default_and_invalid_durable_recovery_combinations_are_refused() {
    let dir = temp_dir("config");
    let base = durable_config(&dir);
    assert_eq!(HostConfig::default().checkpoint.mode, CheckpointMode::Off);
    base.checkpoint_startup_path().expect("durable is valid");
    let mut missing = base.clone(); missing.checkpoint.path = None; assert!(missing.checkpoint_startup_path().is_err());
    let mut same = base.clone(); same.archive.path = same.checkpoint.path.clone(); assert!(same.checkpoint_startup_path().is_err());
    let mut rebased = base.clone(); rebased.recovery.on_restart = RecoveryRestartMode::ResumeRebased; assert!(rebased.checkpoint_startup_path().is_err());
    let mut off = HostConfig::default(); off.checkpoint.path = Some(dir.join("must-not-exist.json").to_string_lossy().into_owned());
    assert!(off.checkpoint_startup_path().unwrap().is_none());
    assert!(!dir.join("must-not-exist.json").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn checkpoint_roundtrip_pauses_restored_trigger_preserves_authority_and_resumes_only_explicitly() {
    let dir = temp_dir("roundtrip");
    let count = Arc::new(AtomicU64::new(0));
    let count2 = count.clone();
    let reg = registry(count2);
    let mut r = rig(&dir, reg);
    let h = r.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(program_trigger(5)), NOW).unwrap();
    // Execute one round so counters/used limits are non-zero at save time.
    r.host.deliver(Event::ExternalChannel { channel: "go".to_owned() }, NOW + 1);
    for i in 0..100 { r.host.step(NOW + 10 + i * 10); if r.host.kernel().state(h).is_some_and(|s| s.fires() >= 1) { break; } std::thread::sleep(Duration::from_millis(1)); }
    let before = r.host.kernel().state(h).unwrap();
    assert!(before.fires() >= 1, "a program round ran before save");
    // Root authority: grant then revoke; the revoked tombstone must stay dead.
    r.host.allow_root(h, h, "read").unwrap();
    r.host.withdraw_root(h, h, "read");
    assert!(!r.host.harness().has(h, h, "read"));
    // Macro lifecycle: one live approved macro and one retired macro; a grant is revoked.
    r.host.macro_runner_mut().publish_approved(echo_macro("echo", 1), NOW).unwrap();
    r.host.macro_runner_mut().publish_approved(echo_macro("gone", 1), NOW).unwrap();
    let gid = r.host.macro_runner_mut().grant(None, MacroPrincipal::Trigger(h), "echo", 1, Level::Use, NOW).unwrap();
    r.host.macro_runner_mut().grants_mut().revoke(MacroPrincipal::Host, gid).unwrap();
    r.host.macro_runner_mut().retire(None, "gone", 1, NOW + 2).unwrap();
    let rev = r.host.checkpoint_now().expect("explicit checkpoint");
    assert!(rev >= 1, "explicit checkpoint advances the revision");
    let saved = std::fs::read_to_string(dir.join("state.json")).unwrap();
    assert!(!saved.contains("Authorization:") && !saved.contains("api_key"));
    drop(r.host);
    let count3 = Arc::new(AtomicU64::new(0));
    let (_c3clone, _hold) = (count3.clone(), ());
    let r2 = rig(&dir, registry(count3));
    let mut host2 = r2.host;
    let report = host2.recovery_report().expect("recovery report");
    assert!(report.recovered);
    assert_eq!(report.revision, rev);
    assert_eq!(report.paused_triggers.len(), 1);
    assert_eq!(report.paused_triggers[0].slot, h.slot());
    assert_eq!(report.paused_triggers[0].generation, 1);
    assert_eq!(host2.harness().resolve("T1").unwrap(), h, "Handle kernel/slot/generation is stable");
    let restored = host2.kernel().state(h).unwrap();
    assert_eq!(restored.status(), hyperreactor_kernel::contract::Status::Paused);
    assert_eq!(restored.fires(), before.fires());
    assert_eq!(restored.version(), before.version());
    assert!(host2.kernel().config(h).is_some_and(|c| c.limits.max_fires == Some(5)));
    assert!(!host2.harness().has(h, h, "read"), "revoked root authority never revives");
    assert!(host2.macro_runner().get("echo", 1).is_some());
    assert!(host2.macro_runner().get("gone", 1).is_some_and(|m| m.is_retired()));
    let grants = host2.macro_runner().grants();
    let dead = grants.get(gid).expect("revoked tombstone survives");
    assert!(!dead.is_live());
    // Paused: delivering an external event must not start a program round.
    let requests_before = host2.kernel().state(h).unwrap().fires();
    host2.deliver(Event::ExternalChannel { channel: "go".to_owned() }, NOW + 100);
    for i in 0..10 { host2.step(NOW + 110 + i * 10); }
    assert_eq!(host2.kernel().state(h).unwrap().fires(), requests_before, "paused Trigger emits no work");
    // Explicit resume allows the restored definition to run again.
    host2.resume_recovered(h).expect("explicit resume");
    host2.deliver(Event::ExternalChannel { channel: "go".to_owned() }, NOW + 300);
    for i in 0..150 { host2.step(NOW + 310 + i * 10); if host2.kernel().state(h).is_some_and(|s| s.fires() > requests_before) { break; } std::thread::sleep(Duration::from_millis(1)); }
    assert!(host2.kernel().state(h).unwrap().fires() > requests_before, "explicit resume runs the restored Trigger");
    drop(host2);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn corrupt_truncated_bad_checksum_unknown_schema_and_missing_archive_fail_closed() {
    let dir = temp_dir("failclosed");
    let r = rig(&dir, registry(Arc::new(AtomicU64::new(0))));
    let mut host = r.host;
    let h = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(program_trigger(2)), NOW).unwrap();
    let _ = h; host.checkpoint_now().unwrap(); drop(host);
    let valid = std::fs::read_to_string(dir.join("state.json")).unwrap();
    let attempt = |text: &str| -> Result<Host, String> { write_checkpoint_text(&dir, text); let count = Arc::new(AtomicU64::new(0)); Host::try_new(durable_config(&dir), { let device = Arc::new(RecordingDevice::new(scene("https://example.com/recovery", 1, 1))); let mut deps = HostDeps::new(device); deps.output = Arc::new(RecordingOutput::new()); deps.programs = registry(count); deps.clock = Arc::new(ManualClock::new(NOW)); deps }) };
    assert!(attempt("").is_err(), "empty truncation must fail");
    assert!(attempt(&valid[..valid.len() / 2]).is_err(), "truncated JSON must fail");
    let mut bad = valid.clone(); bad = bad.replace("\"revision\":1", "\"revision\":1 ");
    // Flip checksum hex while leaving JSON valid.
    let v: Value = serde_json::from_str(&valid).unwrap(); let mut v2 = v.clone(); let cs = v2["checksum"].as_str().unwrap().to_owned(); let changed = format!("{}x", &cs[..cs.len()-1]); v2["checksum"] = json!(changed); assert!(attempt(&serde_json::to_string(&v2).unwrap()).is_err(), "checksum mismatch must fail");
    let mut v3 = v.clone(); v3["payload"]["schema_version"] = json!(999); assert!(attempt(&serde_json::to_string(&v3).unwrap()).is_err(), "unknown schema must fail");
    // Missing archive reported by checkpoint evidence must fail before archive is recreated.
    write_checkpoint_text(&dir, &valid); std::fs::remove_file(dir.join("archive.sqlite")).unwrap();
    let res = attempt(&valid); assert!(res.is_err(), "missing archive must fail closed");
    let _ = std::fs::remove_dir_all(dir);
}

fn hex_bytes(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() }
fn reopen(dir: &Path) -> Host {
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/recovery", 1, 1)));
    let mut deps = HostDeps::new(device);
    deps.output = Arc::new(RecordingOutput::new());
    deps.programs = registry(Arc::new(AtomicU64::new(0)));
    deps.clock = Arc::new(ManualClock::new(NOW));
    Host::try_new(durable_config(dir), deps).expect("reopen checkpoint")
}

#[test]
fn write_failure_preserves_previous_good_checkpoint_fail_stops_and_same_path_is_exclusive() {
    let dir = temp_dir("writefail");
    let mut host = { let device = Arc::new(RecordingDevice::new(scene("https://example.com/recovery", 1, 1))); let mut deps = HostDeps::new(device); deps.output = Arc::new(RecordingOutput::new()); deps.programs = registry(Arc::new(AtomicU64::new(0))); deps.clock = Arc::new(ManualClock::new(NOW)); Host::try_new(durable_config(&dir), deps).unwrap() };
    let _h = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(program_trigger(3)), NOW).unwrap();
    let good_rev = host.checkpoint_now().unwrap();
    let good_bytes = std::fs::read(dir.join("state.json")).unwrap();
    // A second live Host on the same durable path is refused before it can reset state.
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/recovery", 1, 1)));
    let mut deps = HostDeps::new(device); deps.output = Arc::new(RecordingOutput::new()); deps.programs = registry(Arc::new(AtomicU64::new(0))); deps.clock = Arc::new(ManualClock::new(NOW));
    let second = Host::try_new(durable_config(&dir), deps);
    assert!(second.is_err(), "second owner must be refused");
    // Make the temporary target unwritable (a directory at the tmp filename).
    let tmp = dir.join("state.checkpoint.tmp"); std::fs::create_dir(&tmp).unwrap();
    let failed = host.checkpoint_now();
    assert!(failed.is_err(), "write failure must be reported");
    assert!(host.checkpoint_failed());
    assert!(host.is_estopped());
    let events = host.bus().snapshot(0);
    assert!(events.iter().any(|e| e.kind == hyperreactor_kernel::obs::EventKind::Other("checkpoint.failed".to_owned())), "checkpoint.failed is observable");
    assert_eq!(std::fs::read(dir.join("state.json")).unwrap(), good_bytes, "primary stays the previous good revision");
    drop(host); std::fs::remove_dir(&tmp).unwrap();
    let host2 = reopen(&dir);
    let report = host2.recovery_report().expect("previous good version loads");
    assert_eq!(report.revision, good_rev);
    drop(host2);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn pending_descriptors_are_reported_once_as_interrupted_abandoned_or_uncertain_and_never_restored() {
    let dir = temp_dir("pending");
    let mut host = reopen(&dir);
    let _h = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(program_trigger(3)), NOW).unwrap();
    host.checkpoint_now().unwrap(); drop(host);
    let mut env: hyperreactor_kernel::checkpoint::CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    env.payload.pending.model_rounds.push(hyperreactor_kernel::checkpoint::PendingItem { kind: "model_round".into(), id: "round:501".into(), round: Some(501), trigger: None, ..Default::default() });
    env.payload.pending.program_invocations.push(hyperreactor_kernel::checkpoint::PendingItem { kind: "program_round".into(), id: "round:601".into(), round: Some(601), trigger: None, ..Default::default() });
    env.payload.pending.program_invocations.push(hyperreactor_kernel::checkpoint::PendingItem { kind: "kernel_program_round".into(), id: "round:602".into(), round: Some(602), trigger: None, ..Default::default() });
    env.payload.pending.macro_invocations.push(hyperreactor_kernel::checkpoint::PendingItem { kind: "macro_invocation".into(), id: "invocation#1".into(), round: Some(603), trigger: None, ..Default::default() });
    env.payload.pending.device_effects.push(hyperreactor_kernel::checkpoint::PendingItem { kind: "device_effect".into(), id: "pending:0".into(), round: None, trigger: None, ..Default::default() });
    env.checksum = hyperreactor_kernel::checkpoint::payload_checksum(&env.payload).unwrap();
    write_checkpoint_text(&dir, &serde_json::to_string(&env).unwrap());
    let host2 = reopen(&dir);
    let report = host2.recovery_report().unwrap();
    assert_eq!(report.interrupted.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["round:501"]);
    assert_eq!(report.abandoned.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["round:601", "round:602", "invocation#1"]);
    assert_eq!(report.uncertain.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["pending:0"]);
    assert!(host2.rounds().is_empty(), "no old Round is restored or replayed");
    assert!(host2.pending_device_effects() == 0, "no old device effect is restored");
    drop(host2);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn schema_v0_is_migrated_after_checksum_verification() {
    let dir = temp_dir("v0");
    let mut host = reopen(&dir);
    let _h = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(program_trigger(3)), NOW).unwrap();
    host.checkpoint_now().unwrap(); drop(host);
    let env: hyperreactor_kernel::checkpoint::CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    let mut v = serde_json::to_value(&env).unwrap();
    { let p = v["payload"].as_object_mut().unwrap(); p.insert("schema_version".into(), json!(0)); p.remove("host"); p.remove("pending"); }
    let cs = hex_bytes(&hyperreactor_kernel::native::sha256(&serde_json::to_vec(&v["payload"]).unwrap()));
    v["checksum"] = json!(cs);
    write_checkpoint_text(&dir, &serde_json::to_string(&v).unwrap());
    let host2 = reopen(&dir);
    let report = host2.recovery_report().unwrap();
    assert_eq!(report.schema_version, 1, "migrated to schema v1");
    assert_eq!(host2.checkpoint_revision(), env.payload.revision);
    assert!(host2.rounds().is_empty());
    drop(host2);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn off_mode_checkpoint_now_does_no_io() {
    let dir = temp_dir("off");
    let mut config = HostConfig::default(); config.tools.enabled = false; config.concurrency.slots = 4;
    let path = dir.join("never.json"); config.checkpoint.path = Some(path.to_string_lossy().into_owned());
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/off", 1, 1)));
    let mut deps = HostDeps::new(device); deps.output = Arc::new(RecordingOutput::new()); deps.clock = Arc::new(ManualClock::new(NOW));
    let mut host = Host::try_new(config, deps).unwrap();
    assert!(host.checkpoint_now().is_err());
    host.step(NOW + 1);
    assert!(!path.exists(), "off mode performs no checkpoint I/O");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn durable_resume_keeps_only_the_unstarted_grace_confirmation() {
    use hyperreactor_kernel::{Decision, Outcome, contract::Status};
    let dir = temp_dir("grace");
    let mut host = reopen(&dir);
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: "ask".into() });
    c.limits.max_fires = Some(4);
    c.limits.expires_at_us = Some(NOW + 500_000_000);
    c.lifecycle.renew_mode = RenewMode::Explicit;
    let h = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(c), NOW).unwrap();
    let user = || Event::ExternalChannel { channel: "ask".into() };
    let t = host.kernel_mut().trigger(h, user(), NOW, || true).unwrap();
    assert_eq!(host.kernel_mut().finish(t, Decision::Silent), Outcome::ScheduleGrace);
    host.checkpoint_now().unwrap();
    drop(host);

    let mut host = reopen(&dir);
    assert!(host.recovery_report().unwrap().paused_triggers.iter().any(|p| p.slot == h.slot()));
    assert_eq!(host.resume_all_recovered(), 1);
    assert_eq!(host.kernel().state(h).unwrap().status(), Status::PendingGrace);
    assert!(host.kernel_mut().trigger(h, user(), NOW + 1, || true).is_none());
    let confirmation = host.kernel_mut().trigger(h, Event::Grace, NOW + 2, || true).unwrap();
    assert!(confirmation.is_grace());
    host.checkpoint_now().unwrap();
    drop(confirmation);
    drop(host);

    let mut host = reopen(&dir);
    assert_eq!(host.resume_all_recovered(), 0);
    assert!(host.resume_recovered(h).is_err());
    assert!(host.kernel_mut().trigger(h, user(), NOW + 3, || true).is_none());
    assert!(host.kernel_mut().trigger(h, Event::Grace, NOW + 4, || true).is_none());
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn llm_trigger_definition_and_recipe_restore_paused_without_issuing_a_model_request() {
    let dir = temp_dir("recipe");
    let mut host = reopen(&dir);
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External; c.source.external = Some(ExternalSpec { channel: "ask".into() });
    c.limits.max_fires = Some(2); c.limits.expires_at_us = Some(NOW + 500_000_000); c.lifecycle.renew_mode = RenewMode::Auto;
    let h = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(c), NOW).expect("register model Trigger without transport");
    host.checkpoint_now().unwrap(); drop(host);
    let mut host2 = reopen(&dir);
    let report = host2.recovery_report().unwrap();
    assert!(report.paused_triggers.iter().any(|p| p.slot == h.slot()));
    assert!(host2.kernel().config(h).is_some());
    assert_eq!(host2.kernel().state(h).unwrap().status(), hyperreactor_kernel::contract::Status::Paused);
    host2.deliver(Event::ExternalChannel { channel: "ask".into() }, NOW + 50);
    host2.step(NOW + 60);
    assert_eq!(host2.kernel().state(h).unwrap().fires(), 0, "paused restored model Trigger makes no request");
    host2.resume_recovered(h).unwrap();
    assert_eq!(host2.kernel().state(h).unwrap().status(), hyperreactor_kernel::contract::Status::Running);
    drop(host2); let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn macro_expiry_and_approval_revocation_survive_restart() {
    let dir = temp_dir("macro-expiry");
    let mut host = reopen(&dir);
    let mut ttl = echo_macro("ttl", 1); ttl.lifetime.ttl_ms = Some(1_000);
    host.macro_runner_mut().publish_approved(ttl, NOW).unwrap();
    host.macro_runner_mut().publish_approved(echo_macro("approval", 1), NOW).unwrap();
    // Move the host clock past TTL before taking the checkpoint: the save-time
    // classification must retire it so a restart at an earlier clock cannot revive it.
    host.step(NOW + 2_000_000);
    host.checkpoint_now().unwrap(); drop(host);
    let mut env: hyperreactor_kernel::checkpoint::CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    let entry = env.payload.macros.registry.entries.iter_mut().find(|e| e.def.get("id").and_then(|v| v.as_str()) == Some("approval")).unwrap();
    entry.approval_revoked = true;
    env.checksum = hyperreactor_kernel::checkpoint::payload_checksum(&env.payload).unwrap();
    write_checkpoint_text(&dir, &serde_json::to_string(&env).unwrap());
    let host2 = reopen(&dir);
    assert!(host2.macro_runner().get("ttl", 1).unwrap().is_retired(), "expired macro stays retired at lower restarted clock");
    assert!(host2.macro_runner().get("approval", 1).unwrap().is_approval_revoked(), "approval revocation is durable");
    assert!(!host2.macro_runner().get("ttl", 1).unwrap().is_approval_revoked());
    drop(host2); let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn idle_steps_replace_their_barrier_and_keep_real_envelope_fields() {
    use hyperreactor_kernel::{checkpoint::decode_envelope, host::recovery::state_signature};
    let dir = temp_dir("idle-barrier");
    let mut host = reopen(&dir);
    let mut revision = host.checkpoint_now().unwrap();
    let read = |file: &str| {
        decode_envelope(&std::fs::read(dir.join(file)).unwrap()).unwrap().payload
    };

    for now in [NOW + 10, NOW + 20, NOW + 20] {
        host.step(now);
        assert!(!host.checkpoint_failed());
        let barrier = read("state.checkpoint.prev");
        let mut final_state = read("state.json");
        assert_eq!(barrier.revision, revision + 1);
        assert_eq!(barrier.saved_at_us, now);
        assert!(barrier.pending.step_write_ahead.is_some());
        assert_eq!(final_state.revision, revision + 2);
        assert_eq!(final_state.saved_at_us, now);
        assert!(final_state.pending.step_write_ahead.is_none());
        revision = final_state.revision;
        assert_eq!(host.checkpoint_revision(), revision);

        let digest = state_signature(&final_state).unwrap();
        final_state.revision = 0;
        final_state.saved_at_us = 0;
        assert_eq!(digest, hyperreactor_kernel::checkpoint::payload_checksum(&final_state).unwrap());
        assert_ne!(digest, state_signature(&barrier).unwrap());
    }

    // Explicit saves still advance identical snapshots.
    assert_eq!(host.checkpoint_now().unwrap(), revision + 1);
    drop(host);
    let restored = reopen(&dir);
    let report = restored.recovery_report().unwrap();
    assert_eq!(report.revision, revision + 1);
    assert!(report.uncertain.is_empty());
    drop(restored);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn step_write_ahead_marker_is_reported_once_as_uncertain_and_never_replayed() {
    let dir = temp_dir("write-ahead");
    let mut host = reopen(&dir);
    let _h = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(program_trigger(3)), NOW).unwrap();
    host.checkpoint_now().unwrap(); drop(host);
    let mut env: hyperreactor_kernel::checkpoint::CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    env.payload.pending.step_write_ahead = Some(hyperreactor_kernel::checkpoint::PendingItem { kind: "step_write_ahead".into(), id: "step#99".into(), round: None, trigger: None, ..Default::default() });
    env.checksum = hyperreactor_kernel::checkpoint::payload_checksum(&env.payload).unwrap();
    write_checkpoint_text(&dir, &serde_json::to_string(&env).unwrap());
    let host2 = reopen(&dir);
    let report = host2.recovery_report().unwrap();
    assert_eq!(report.uncertain.iter().filter(|i| i.id == "step#99").count(), 1);
    assert!(host2.rounds().is_empty() && host2.pending_device_effects() == 0);
    drop(host2); let _ = std::fs::remove_dir_all(dir);
}

#[cfg(feature = "sqlite")]
#[test]
fn archive_own_branch_read_revoke_stays_revoked_after_restart_and_old_snapshot_cannot_wash_it() {
    use hyperreactor_kernel::history::Verb;
    let dir = temp_dir("archive-revoke");
    let mut host = reopen(&dir);
    let mut c = TriggerConfig::default(); c.source.kind = SourceKind::External; c.source.external = Some(ExternalSpec { channel: "ask".into() }); c.limits.expires_at_us = Some(NOW + 500_000_000); c.lifecycle.renew_mode = RenewMode::Auto;
    let h = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(c), NOW).unwrap();
    host.allow_root(h, h, "read").unwrap();
    host.checkpoint_now().unwrap(); // revision A: live archive read
    let node = host.archive().head(Some(h)).expect("archive own branch head");
    assert!(host.archive().reaches(h, Ring::Reactor, node, Verb::Read).unwrap());
    host.withdraw_root(h, h, "read");
    assert!(!host.archive().reaches(h, Ring::Reactor, node, Verb::Read).unwrap(), "W6.6 archive revoke removes own-branch Read");
    host.checkpoint_now().unwrap(); // revision B: revoked
    drop(host);
    let r2 = reopen(&dir); let mut host2 = r2;
    assert!(!host2.harness().has(h, h, "read"));
    assert!(!host2.archive().reaches(h, Ring::Reactor, node, Verb::Read).unwrap(), "archive still denies Read after restart");
    host2.step(NOW + 50);
    assert!(!host2.archive().reaches(h, Ring::Reactor, node, Verb::Read).unwrap(), "startup/reconcile does not re-grant a revoked own branch");
    drop(host2);
    // Restore the older revision A (live snapshot) from the previous-good backup.
    let prev = dir.join("state.checkpoint.prev"); assert!(prev.exists(), "previous good checkpoint is retained");
    std::fs::copy(&prev, dir.join("state.json")).unwrap();
    let mut host3 = reopen(&dir);
    assert!(!host3.archive().reaches(h, Ring::Reactor, node, Verb::Read).unwrap(), "old snapshot cannot re-grant archive DB row");
    // The old snapshot's stale Read source must be withdrawn from the harness too.
    assert!(!host3.harness().has(h, h, "read"), "archive-backing revocation withdraws stale snapshot permission");
    host3.step(NOW + 100);
    assert!(!host3.archive().reaches(h, Ring::Reactor, node, Verb::Read).unwrap(), "owned grants are filtered by live archive authority");
    let peer = host3.archive().open_connection().unwrap();
    let principal = host3.archive().principal_for(h, Ring::Reactor).unwrap();
    assert!(!peer.may_read(&principal, node).unwrap(), "real Archive connection refuses revoked Read");
    let rows = peer.select_as(&principal, "SELECT count(*) FROM items", &[]).unwrap();
    assert!(rows.is_empty() || rows[0][0].as_i64() == Some(0), "real Archive SQL select_as returns no content for revoked principal: {rows:?}");
    drop(peer); drop(host3); let _ = std::fs::remove_dir_all(dir);
}

#[cfg(feature = "sqlite")]
#[test]
fn field_restricted_archive_read_and_sql_projection_survive_checkpoint_restart() {
    use hyperreactor_kernel::history::{Archive, Principal as HistoryPrincipal, Scope, Verb};
    use hyperreactor_kernel::inference::Protocol;
    use hyperreactor_kernel::prompt::CachePoint;
    let dir = temp_dir("field-restricted");
    let archive_path = dir.join("archive.sqlite");
    let who = HistoryPrincipal::new("limited", Ring::Reactor, 2).unwrap();
    let node;
    {
        let mut raw = Archive::open(&archive_path).unwrap();
        let point = CachePoint::committed(
            vec![json!({"role":"system","content":"stable-secret"}), json!({"role":"user","content":"private body"})],
            vec![json!(["functions", []])], Protocol::Functions).unwrap();
        node = raw.save(&point).unwrap();
        raw.grant(&HistoryPrincipal::host(), "limited", Verb::Read, Scope::Branch, node, Some(&["role"])).unwrap();
        assert!(!raw.may_read(&who, node).unwrap(), "may_read is only full-row Read; restricted access is projection-scoped");
        let rows = raw.select_as(&who, "SELECT body FROM items WHERE cp = ?1 ORDER BY pos", &[&node.to_string()]).unwrap();
        assert!(!rows.is_empty(), "field-restricted SQL rows visible before restart");
        for row in &rows { let body: Value = serde_json::from_str(row[0].as_str().unwrap()).unwrap_or(Value::Null); assert!(body.get("role").is_some()); assert!(body.get("content").is_none(), "hidden content filtered before restart: {body}"); }
    }
    // Host1 takes a durable checkpoint of the archive evidence (path/max/heads),
    // then exits cleanly; Host2 reopens the same checkpoint and archive.
    { let mut h = reopen(&dir); h.checkpoint_now().unwrap(); }
    let host2 = reopen(&dir);
    let peer = host2.archive().open_connection().unwrap();
    assert!(!peer.may_read(&who, node).unwrap(), "restricted grant is not a full-row read");
    let rows = peer.select_as(&who, "SELECT body FROM items WHERE cp = ?1 ORDER BY pos", &[&node.to_string()]).unwrap();
    assert!(!rows.is_empty(), "restricted projection returns visible rows after restart");
    for row in &rows { let body: Value = serde_json::from_str(row[0].as_str().unwrap()).unwrap_or(Value::Null); if body.is_object() { assert!(body.get("role").is_some(), "visible role field present"); assert!(body.get("content").is_none(), "content field must be filtered after restart: {body}"); } }
    let leak = peer.select_as(&who, "SELECT count(*) FROM items WHERE body GLOB ?1", &["*stable*"]).unwrap();
    assert_eq!(leak[0][0], json!(0), "SQL predicate on hidden content cannot infer it");
    drop(peer); drop(host2); let _ = std::fs::remove_dir_all(dir);
}
