//! P08 configuration-level recovery tests: durable host open, checkpoint_now,
//! fail-closed restart, pause/resume, revoked authority and macro retirement.
use hyperreactor_kernel::{
    Rights, Ring,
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
struct Rig {
    host: Host,
}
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
    Rig { host }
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
    open_durable_host(durable_config(dir)).expect("reopen checkpoint")
}
fn open_durable_host(config: HostConfig) -> Result<Host, String> {
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/recovery", 1, 1)));
    let mut deps = HostDeps::new(device);
    deps.output = Arc::new(RecordingOutput::new());
    deps.programs = registry(Arc::new(AtomicU64::new(0)));
    deps.clock = Arc::new(ManualClock::new(NOW));
    Host::try_new(config, deps)
}

#[test]
#[cfg(feature = "sqlite")]
fn archive_watermark_includes_commits_without_a_live_trigger_head() {
    use hyperreactor_kernel::{
        host::recovery::inspect_recovery_checkpoint, inference::Protocol, prompt::CachePoint,
    };
    let dir = temp_dir("archive-watermark");
    let mut host = reopen(&dir);
    assert_eq!(host.archive().durable_node_max().unwrap(), 0);
    let point = |mark| CachePoint::committed(vec![json!({"mark":mark})], vec![], Protocol::Functions).unwrap();
    let first = host.archive_mut().save(None, &point(1)).unwrap();
    host.checkpoint_now().unwrap();
    drop(host);
    let archive = dir.join("archive.sqlite");
    assert!(!dir.join("archive.sqlite-wal").exists());
    let earlier = std::fs::read(&archive).unwrap();
    let mut host = reopen(&dir);
    let last = host.archive_mut().save(None, &point(2)).unwrap();
    assert!(last > first);
    host.checkpoint_now().unwrap();
    let bytes = std::fs::read(dir.join("state.json")).unwrap();
    let state: Value = serde_json::from_slice(&bytes).unwrap();
    let saved = &state["payload"]["archive"];
    assert_eq!(saved["heads"], json!([]));
    assert_eq!(saved["visible_version"], last);
    drop(host);
    let check = inspect_recovery_checkpoint(&durable_config(&dir), &[]).unwrap().unwrap();
    assert_eq!(check.report.archive_visible_version, last);
    let host = reopen(&dir);
    assert_eq!(host.archive().durable_node_max().unwrap(), last);
    drop(host);
    // Every save advances the item-label revision too. Simulate the older
    // checkpoint format without that optional evidence so only the watermark
    // can distinguish these two files. Neither has a mapped Trigger head.
    assert!(!dir.join("archive.sqlite-wal").exists());
    std::fs::write(&archive, earlier).unwrap();
    let mut legacy = hyperreactor_kernel::checkpoint::decode_envelope(&bytes).unwrap().payload;
    legacy.archive.item_labels = None;
    let write_state = |payload: hyperreactor_kernel::checkpoint::CheckpointPayload| {
        let bytes = serde_json::to_vec(&payload.seal().unwrap()).unwrap();
        std::fs::write(dir.join("state.json"), bytes).unwrap();
    };
    write_state(legacy.clone());
    for error in [
        inspect_recovery_checkpoint(&durable_config(&dir), &[]).err().unwrap(),
        open_durable_host(durable_config(&dir)).err().unwrap(),
    ] {
        assert!(error.contains("archive durable node max"), "{error}");
    }
    // Older checkpoints recorded zero even for a nonempty archive.
    legacy.archive.visible_version = 0;
    write_state(legacy);
    let check = inspect_recovery_checkpoint(&durable_config(&dir), &[]).unwrap().unwrap();
    assert_eq!(check.report.archive_visible_version, first);
    drop(reopen(&dir));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn builtin_tool_check_and_restart_agree_on_binding_identity_and_legacy_snapshots() {
    use hyperreactor_kernel::{checkpoint::CheckpointEnvelope, host::recovery::inspect_recovery_checkpoint};
    let dir = temp_dir("tool-bindings");
    let mut config = durable_config(&dir);
    config.tools.enabled = true;
    let mut host = open_durable_host(config.clone()).unwrap();
    let any = host.tool_handle("any").unwrap();
    host.checkpoint_now().unwrap();
    drop(host);
    let raw = std::fs::read_to_string(dir.join("state.json")).unwrap();
    let saved = serde_json::from_str::<CheckpointEnvelope>(&raw).unwrap().payload;
    assert_eq!(saved.host.builtin_tools.len(), 2);
    assert!(inspect_recovery_checkpoint(&config, &[]).unwrap().is_some());
    for mismatch in ["generation", "kernel", "program", "slot", "name", "configured_slot"] {
        let mut cp = saved.clone();
        let mut current = config.clone();
        let tool = cp.host.builtin_tools.get_mut("any").unwrap();
        match mismatch {
            "generation" => tool.generation += 1,
            "kernel" => tool.kernel += 1,
            "slot" => tool.slot += 1,
            "program" => {
                let slot = cp.kernel.slots.iter_mut().find(|s| s.slot == any.slot()).unwrap();
                slot.config["target"]["program"]["id"] = json!(hyperreactor_kernel::host::program::TRACK_PROGRAM);
            }
            "name" => {
                let entry = cp.host.builtin_tools.remove("any").unwrap();
                cp.host.builtin_tools.insert("unknown".into(), entry);
            }
            "configured_slot" => current.tools.any_slot = Some(1),
            _ => unreachable!(),
        }
        let text = serde_json::to_string(&cp.seal().unwrap()).unwrap();
        write_checkpoint_text(&dir, &text);
        let inspect = inspect_recovery_checkpoint(&current, &[]).err().expect(mismatch);
        let restart = open_durable_host(current).err().expect(mismatch);
        assert!(inspect.contains("tool binding"), "{mismatch}: {inspect}");
        assert!(restart.contains("tool binding"), "{mismatch}: {restart}");
        assert_eq!(std::fs::read_to_string(dir.join("state.json")).unwrap(), text);
    }
    write_checkpoint_text(&dir, &raw);
    // Keep both service slot numbers stable but change the kernel capacity.
    // The read-only check must predict the real host's refusal.
    let mut resized = config.clone();
    resized.tools.any_slot = Some(saved.host.builtin_tools["any"].slot);
    resized.tools.track_slot = Some(saved.host.builtin_tools["track"].slot);
    resized.concurrency.slots += 1;
    assert!(open_durable_host(resized.clone()).err().unwrap().contains("slot capacity"));
    assert!(inspect_recovery_checkpoint(&resized, &[]).err().is_some_and(|e| e.contains("slot capacity")));
    let mut disabled = config.clone();
    disabled.tools.enabled = false;
    let host = open_durable_host(disabled).unwrap();
    assert!(host.tool_handle("any").is_none() && host.tool_handle("track").is_none());
    drop(host);

    let mut legacy = saved;
    legacy.host.builtin_tools.clear();
    let raw = serde_json::to_string(&legacy.seal().unwrap()).unwrap();
    assert!(!raw.contains("builtin_tools"));
    write_checkpoint_text(&dir, &raw);
    assert!(inspect_recovery_checkpoint(&config, &[]).unwrap().is_some());
    let host = open_durable_host(config).unwrap();
    assert!(host.tool_handle("any").is_none() && host.tool_handle("track").is_none());
    assert_eq!(host.kernel().state(any).unwrap().status(), hyperreactor_kernel::contract::Status::Paused);
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn builtin_tool_validation_precedes_kernel_replacement() {
    use hyperreactor_kernel::{checkpoint::CheckpointEnvelope, host::recovery::restore_on_start};
    let dir = temp_dir("tool-rejected-restore");
    let mut config = durable_config(&dir);
    config.tools.enabled = true;
    let mut host = open_durable_host(config).unwrap();
    let any = host.tool_handle("any").unwrap();
    let before = host.kernel().state(any).unwrap().status();
    host.checkpoint_now().unwrap();
    let raw = std::fs::read_to_string(dir.join("state.json")).unwrap();
    let mut saved = serde_json::from_str::<CheckpointEnvelope>(&raw).unwrap().payload;
    saved.host.builtin_tools.get_mut("any").unwrap().generation += 1;
    let err = restore_on_start(&mut host, saved.seal().unwrap()).unwrap_err();
    assert!(err.contains("tool binding"));
    assert_eq!(host.tool_handle("any"), Some(any));
    assert_eq!(host.kernel().state(any).unwrap().status(), before);
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn builtin_tool_restart_does_not_adopt_a_recycled_slot_or_custom_alias() {
    let dir = temp_dir("tool-reuse");
    let mut config = durable_config(&dir);
    config.tools.enabled = true;
    let mut host = open_durable_host(config.clone()).unwrap();
    let any = host.tool_handle("any").unwrap();
    let track = host.tool_handle("track").unwrap();
    let target = host.kernel().config(any).unwrap().clone();
    assert!(host.kernel_mut().revoke(None, any, Rights::RUN, |_, _, _| true));
    let replacement = host.register(any.slot(), Ring::System, Rights::ALL, target, NOW).unwrap();
    assert_ne!(replacement, any);
    host.bind_tool_handle("custom", track);
    host.checkpoint_now().unwrap();
    drop(host);
    let host = open_durable_host(config).unwrap();
    assert_eq!(host.tool_handle("track"), Some(track));
    assert_eq!(host.tool_handle("any"), None);
    assert_eq!(host.tool_handle("custom"), None);
    assert_eq!(host.contract_trigger_at(any.slot()).unwrap().0, replacement);
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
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
fn resume_all_consumes_each_recovery_pause_only_once() {
    use hyperreactor_kernel::contract::{ConfigVersion, Status};

    let dir = temp_dir("resume-once");
    let counter = Arc::new(AtomicU64::new(0));
    let mut host = rig(&dir, registry(counter.clone())).host;
    let worker = host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(program_trigger(4)),
            NOW,
        )
        .unwrap();
    host.checkpoint_now().unwrap();
    drop(host);

    let mut host = rig(&dir, registry(counter.clone())).host;
    assert_eq!(host.resume_all_recovered(), 1);
    let again = host.resume_all_recovered();
    let mut paused = program_trigger(4);
    paused.lifecycle.enabled = false;
    host.kernel_mut()
        .replace_config(
            worker,
            Arc::new(paused.clone()),
            ConfigVersion::new(2).unwrap(),
            NOW,
        )
        .unwrap();
    let after_pause = host.resume_all_recovered();
    let single = host.resume_recovered(worker);
    // This generation never belonged to the restart report.
    let fresh = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(paused), NOW)
        .unwrap();
    let unrelated = host.resume_recovered(fresh);
    let sent = host.deliver(
        Event::ExternalChannel {
            channel: "go".to_owned(),
        },
        NOW + 1,
    );
    for i in 0..20 {
        host.step(NOW + 2 + i);
        if host.rounds().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let states = [worker, fresh].map(|h| host.kernel().state(h).unwrap().status());
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
    assert_eq!(sent, 0, "a repeated recovery request enabled paused work");
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    assert_eq!((again, after_pause), (0, 0));
    assert!(single.is_err() && unrelated.is_err());
    assert_eq!(states, [Status::Paused; 2]);
}

#[test]
fn interrupted_last_fire_is_not_a_resumable_trigger() {
    check_interrupted_limit(false, false);
}

#[test]
fn interrupted_once_is_not_a_resumable_trigger() {
    check_interrupted_limit(true, false);
}

#[test]
fn interrupted_last_fire_of_a_confirmation_releases_its_slot() {
    check_interrupted_limit(false, true);
}

#[test]
fn interrupted_once_confirmation_releases_its_slot() {
    check_interrupted_limit(true, true);
}

fn check_interrupted_limit(once: bool, confirmation: bool) {
    use hyperreactor_kernel::contract::Status;

    let dir = temp_dir("interrupted-limit");
    let counter = Arc::new(AtomicU64::new(0));
    let mut host = rig(&dir, registry(counter.clone())).host;
    let mut config = program_trigger(if once { 4 } else { 1 });
    config.lifecycle.grace = confirmation;
    if once {
        config.lifecycle.renew_mode = RenewMode::Once;
    }
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let event = || Event::ExternalChannel {
        channel: "go".to_owned(),
    };
    let last = host
        .kernel_mut()
        .trigger(handle, event(), NOW, || true)
        .unwrap();
    assert_eq!(last.is_grace(), confirmation);
    assert_eq!(host.kernel().state(handle).unwrap().fires(), 1);
    host.checkpoint_now().unwrap();
    drop(last);
    drop(host);
    let mut host = rig(&dir, registry(counter)).host;
    let listed = host.recovery_report().unwrap().paused_triggers.len();
    let resumed = host.resume_all_recovered();
    let single = host.resume_recovered(handle);
    assert_eq!(host.deliver(event(), NOW + 1), 0);
    let status = host.kernel().state(handle).map(|s| s.status());
    let occupied = host.kernel().live_instances();
    host.checkpoint_now().unwrap();
    drop(host);
    let mut again = rig(&dir, registry(Arc::new(AtomicU64::new(0)))).host;
    let second = (
        again.resume_all_recovered(),
        again.kernel().live_instances(),
    );
    drop(again);
    let _ = std::fs::remove_dir_all(dir);
    assert_eq!((listed, resumed, single.is_ok()), (0, 0, false));
    assert_eq!(occupied, 0);
    assert_eq!(second, (0, 0));
    assert_eq!(status, (!once).then_some(Status::Exhausted));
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
fn durable_restart_preserves_only_committed_children_and_their_authority() {
    use hyperreactor_kernel::{contract::Status, timing::Window};
    for committed in [false, true] {
        let dir = temp_dir("child-commit");
        let mut host = reopen(&dir);
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::External;
        config.source.external = Some(ExternalSpec { channel: "ask".into() });
        config.limits.max_fires = Some(4);
        config.lifecycle.renew_mode = RenewMode::Auto;
        let parent = host.register(0, Ring::System, Rights::ALL, Arc::new(config), NOW).unwrap();
        let event = Event::ExternalChannel { channel: "ask".into() };
        let mut turn = host.kernel_mut().trigger(parent, event, NOW, || true).unwrap();
        let command = r#"new self {"source":{"kind":"external","external":{"channel":"child"}}}"#;
        host.harness_mut().tg(&mut turn, command, NOW).unwrap();
        let child = host.harness().resolve("T2").unwrap();
        host.allow_root(parent, child, "delete").unwrap();
        #[cfg(feature = "sqlite")]
        let parent_head = host.archive().head(Some(parent));
        let mut child_point = None;
        if committed {
            let kernel = host.kernel_mut();
            let stream = kernel.open_stream(turn, NOW).unwrap();
            kernel.close_stream(stream, NOW).unwrap();
            let mut turn = kernel.collect_stream(stream, &mut Window::new(1)).unwrap().unwrap();
            child_point = Some(kernel.commit_branch(&mut turn, vec![json!({"role":"assistant","content":"ok"})]).unwrap());
            kernel.finish(turn, hyperreactor_kernel::Decision::Renew);
        }
        #[cfg(feature = "sqlite")]
        if let Some(point) = &child_point {
            assert!(host.archive().node_of(point).is_none());
            assert!(hyperreactor_kernel::host::recovery::build_payload(&host, NOW, 1).is_err());
        }
        host.checkpoint_now().unwrap();
        #[cfg(feature = "sqlite")]
        let child_node = child_point.as_ref().map(|point| host.archive().node_of(point).unwrap());
        #[cfg(feature = "sqlite")]
        assert_eq!(host.archive().head(Some(parent)), parent_head, "saving a child must not select a parent head");
        drop(child_point);
        drop(host);
        // A second save and restart must not reintroduce a rejected child.
        for _ in 0..2 {
            let mut host = reopen(&dir);
            #[cfg(feature = "sqlite")]
            if let Some(expected) = child_node {
                let payload = hyperreactor_kernel::host::recovery::build_payload(&host, NOW, 1).unwrap();
                let slot = payload.kernel.slots.iter().find(|slot| slot.slot == child.slot()).unwrap();
                let recipe = slot.recipe.as_ref().unwrap();
                assert_eq!(recipe.prefix_node, Some(expected));
                assert!(recipe.fresh_items.is_none());
            }
            let expected = if committed { Status::Paused } else { Status::Revoked };
            assert_eq!(host.kernel().state(child).unwrap().status(), expected);
            assert_eq!(host.harness().has(parent, child, "delete"), committed);
            assert_eq!(host.harness().resolve("T2").is_ok(), committed);
            assert_eq!(host.resume_recovered(child).is_ok(), committed);
            host.resume_recovered(parent).unwrap();
            host.checkpoint_now().unwrap();
        }
        let _ = std::fs::remove_dir_all(dir);
    }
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

fn receipt_policy() -> hyperreactor_kernel::security::Policy {
    let mut policy = hyperreactor_kernel::security::Policy::default();
    for rule in [
        hyperreactor_kernel::security::Rule::TargetIdentity,
        hyperreactor_kernel::security::Rule::HitTestMissing,
        hyperreactor_kernel::security::Rule::HitTestFailed,
        hyperreactor_kernel::security::Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, hyperreactor_kernel::security::Mode::Off);
    }
    policy
}

fn receipt_registry(entries: &[(&str, u64, Arc<AtomicU64>)]) -> ProgramRegistry {
    let limits = || Limits {
        concurrency: 4.try_into().unwrap(),
        pending_per_trigger: 8.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    };
    let mut spec = ProgramSpec::new(78, limits());
    for (name, count, done) in entries {
        let count = *count;
        let done = done.clone();
        let body = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
            for index in 0..count {
                ctx.act(hyperreactor_kernel::tools::Action::Click { x: 10 + (index % 200) as i32, y: 20 })
                    .map_err(|error| format!("{error:?}"))?;
            }
            done.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        spec = spec.entry(EntrySpec {
            name: (*name).to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(body),
        });
    }
    let mut registry = ProgramRegistry::new();
    registry.install(spec);
    registry
}

fn receipt_trigger(channel: &str, function: &str, max_fires: u32) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: channel.to_owned() });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef { id: 78, version: None, function: function.to_owned() });
    config.limits.max_fires = Some(max_fires);
    config.limits.expires_at_us = Some(NOW + 5_000_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn open_receipt_host(dir: &Path, device: Arc<RecordingDevice>, registry: ProgramRegistry) -> Host {
    let mut config = durable_config(dir);
    config.security.policy = receipt_policy();
    let mut deps = HostDeps::new(device);
    deps.output = Arc::new(RecordingOutput::new());
    deps.programs = registry;
    deps.clock = Arc::new(ManualClock::new(NOW));
    Host::try_new(config, deps).expect("open durable receipt Host")
}

fn receipt_handle(envelope: &hyperreactor_kernel::checkpoint::CheckpointEnvelope) -> hyperreactor_kernel::checkpoint::HandleCheckpoint {
    let slot = envelope.payload.kernel.slots.iter().find(|slot| slot.slot == 0).expect("slot 0 checkpoint");
    hyperreactor_kernel::checkpoint::HandleCheckpoint {
        kernel: envelope.payload.kernel.kernel_id,
        slot: slot.slot,
        generation: slot.generation,
    }
}

fn synthetic_receipt(handle: &hyperreactor_kernel::checkpoint::HandleCheckpoint, index: u64) -> hyperreactor_kernel::checkpoint::DeviceRecord {
    use hyperreactor_kernel::checkpoint::{DeviceActionId, DeviceOutcome, DeviceRecord};
    DeviceRecord {
        id: DeviceActionId { session: 1, stream: (1, index), call: 1 },
        trigger: handle.clone(),
        round: Some(1),
        effect_id: index,
        invocation: None,
        ticket: Some(index + 100),
        outcome: DeviceOutcome::Applied,
        at_us: NOW + index,
    }
}

fn seal_receipt_checkpoint(dir: &Path, envelope: &mut hyperreactor_kernel::checkpoint::CheckpointEnvelope) {
    envelope.checksum = hyperreactor_kernel::checkpoint::payload_checksum(&envelope.payload).unwrap();
    write_checkpoint_text(dir, &serde_json::to_string(envelope).unwrap());
}

fn pump_receipt_done(host: &mut Host, now: &mut u64, done: &AtomicU64, label: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while done.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "timeout waiting {label}: pending={} receipts={}",
            host.pending_device_effects(),
            host.device_receipts().count()
        );
        *now += 1000;
        host.step(*now);
        std::thread::yield_now();
    }
    for _ in 0..3 {
        *now += 1000;
        host.step(*now);
    }
}

#[test]
fn restored_receipt_history_lists_a_pending_ticket_outside_the_256_history_and_evicts_fifo_on_settle() {
    use hyperreactor_kernel::checkpoint::{CheckpointEnvelope, DeviceOutcome, DeviceRecord};
    use hyperreactor_kernel::host::testing::ActScript;
    let dir = temp_dir("receipts-restore");
    let done_base = Arc::new(AtomicU64::new(0));
    {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/receipts", 1, 1)));
        let mut host = open_receipt_host(&dir, device, receipt_registry(&[("one", 1, done_base.clone())]));
        host.register(0, Ring::Reactor, Rights::ALL, Arc::new(receipt_trigger("go", "one", 5)), NOW).unwrap();
        host.checkpoint_now().unwrap();
    }
    let mut envelope: CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    let handle = receipt_handle(&envelope);
    let seeded: Vec<DeviceRecord> = (0..256).map(|index| synthetic_receipt(&handle, index)).collect();
    envelope.payload.pending.device_records = seeded.clone();
    seal_receipt_checkpoint(&dir, &mut envelope);

    let device = Arc::new(RecordingDevice::new(scene("https://example.com/receipts", 1, 1)));
    let done = Arc::new(AtomicU64::new(0));
    let mut host = open_receipt_host(&dir, device.clone(), receipt_registry(&[("one", 1, done.clone())]));
    let mut now = NOW;
    assert_eq!(host.device_receipts().collect::<Vec<_>>(), seeded, "valid 256-record history restores in stored order");
    let restored = host.contract_trigger_at(0).expect("restored slot 0").0;
    assert_eq!(host.kernel().state(restored).unwrap().status(), hyperreactor_kernel::contract::Status::Paused);
    host.deliver(Event::ExternalChannel { channel: "go".into() }, now + 1);
    for _ in 0..5 { now += 10; host.step(now); }
    assert!(device.acts().is_empty() && host.device_receipts().collect::<Vec<_>>() == seeded, "paused delivery changes neither device nor receipts");
    host.resume_recovered(restored).unwrap();
    device.hold_acts(true);
    host.deliver(Event::ExternalChannel { channel: "go".into() }, now + 100);
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        now += 1000;
        host.step(now);
        if device.held_tickets().len() == 1 && host.device_receipts().count() == 257 { break; }
        assert!(
            std::time::Instant::now() < deadline,
            "timeout waiting held pending receipt: held={} receipts={} pending={}",
            device.held_tickets().len(),
            host.device_receipts().count(),
            host.pending_device_effects()
        );
        std::thread::yield_now();
    }
    let ticket = device.held_tickets()[0];
    let during: Vec<DeviceRecord> = host.device_receipts().collect();
    assert_eq!(during.len(), 257, "one pending ticket is listed in addition to the 256 settled history");
    assert_eq!(during[..256], seeded[..], "the pending ticket does not evict or reorder settled history");
    let pending = during[256].clone();
    assert_eq!(pending.outcome, DeviceOutcome::Pending);
    assert_eq!(pending.ticket, Some(ticket.get()));
    assert_eq!(pending.trigger.slot, 0);
    assert_eq!(pending.trigger, handle, "pending attribution names the restored Trigger handle");
    assert!(seeded.iter().all(|record| record.id != pending.id), "pending action id is distinct from history");
    host.checkpoint_now().unwrap();
    let raw: CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(raw.payload.pending.device_records.len(), 257, "checkpoint stores 256 history plus the outstanding pending record");
    assert_eq!(raw.payload.pending.device_records, during);
    assert!(device.answer_held(ticket, ActScript::applied()));
    pump_receipt_done(&mut host, &mut now, &done, "pending receipt settle");
    let after: Vec<DeviceRecord> = host.device_receipts().collect();
    assert_eq!(after.len(), 256, "settling the pending ticket enters history and evicts the oldest record");
    assert_eq!(after[..255], seeded[1..]);
    let settled = &after[255];
    assert_eq!(settled.id, pending.id, "the settled receipt keeps the action id shown while pending");
    assert_eq!(settled.ticket, pending.ticket);
    assert_eq!(settled.outcome, DeviceOutcome::Applied);
    assert_eq!(settled.trigger.slot, 0);
    assert!(settled.id.session > seeded[255].id.session, "new session exceeds restored receipt session");
    assert!(seeded.iter().all(|record| record.id != settled.id));
    host.checkpoint_now().unwrap();
    let sealed: CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(sealed.payload.pending.device_records, after, "checkpoint keeps the bounded post-settle history");
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn restoring_a_pending_record_into_full_history_converts_it_to_uncertain_and_stays_bounded() {
    use hyperreactor_kernel::checkpoint::{CheckpointEnvelope, DeviceActionId, DeviceOutcome, DeviceRecord};
    let dir = temp_dir("receipts-pending-restore");
    let done_base = Arc::new(AtomicU64::new(0));
    {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/receipts", 1, 1)));
        let mut host = open_receipt_host(&dir, device, receipt_registry(&[("one", 1, done_base.clone())]));
        host.register(0, Ring::Reactor, Rights::ALL, Arc::new(receipt_trigger("go", "one", 1)), NOW).unwrap();
        host.checkpoint_now().unwrap();
    }
    let mut envelope: CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    let handle = receipt_handle(&envelope);
    let seeded: Vec<DeviceRecord> = (0..256).map(|index| synthetic_receipt(&handle, index)).collect();
    let pending = DeviceRecord {
        id: DeviceActionId { session: 1, stream: (1, 9000), call: 1 },
        trigger: handle.clone(),
        round: Some(1),
        effect_id: 1,
        invocation: None,
        ticket: Some(9000),
        outcome: DeviceOutcome::Pending,
        at_us: NOW + 9000,
    };
    envelope.payload.pending.device_records = seeded.iter().cloned().chain(std::iter::once(pending.clone())).collect();
    assert_eq!(envelope.payload.pending.device_records.len(), 257);
    seal_receipt_checkpoint(&dir, &mut envelope);

    let device = Arc::new(RecordingDevice::new(scene("https://example.com/receipts", 1, 1)));
    let done = Arc::new(AtomicU64::new(0));
    let mut host = open_receipt_host(&dir, device.clone(), receipt_registry(&[("one", 1, done.clone())]));
    let restored: Vec<DeviceRecord> = host.device_receipts().collect();
    assert_eq!(restored.len(), 256, "raw 256 history plus one pending stays bounded at 256 after restore");
    assert_eq!(restored[..255], seeded[1..], "the oldest settled record is dropped when the pending record joins history");
    let tail = &restored[255];
    assert_eq!(tail.outcome, DeviceOutcome::Uncertain, "restored pending is reported uncertain, never replayed");
    assert_eq!(tail.id, pending.id);
    assert_eq!(tail.ticket, pending.ticket);
    assert_eq!(tail.trigger, handle);
    assert_eq!(tail.at_us, pending.at_us);
    let mut now = NOW + 10_000;
    for _ in 0..5 { now += 100; host.step(now); }
    assert!(device.acts().is_empty() && host.device_receipts().collect::<Vec<_>>() == restored, "restored pending evidence produces no device action");
    let restored_trigger = host.contract_trigger_at(0).expect("restored slot 0").0;
    host.resume_recovered(restored_trigger).unwrap();
    assert!(device.acts().is_empty(), "explicit resume alone does not replay the uncertain ticket");
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
}

fn try_receipt_host(dir: &Path, registry: ProgramRegistry) -> Result<Host, String> {
    let mut config = durable_config(dir);
    config.security.policy = receipt_policy();
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/receipts", 1, 1)));
    let mut deps = HostDeps::new(device);
    deps.output = Arc::new(RecordingOutput::new());
    deps.programs = registry;
    deps.clock = Arc::new(ManualClock::new(NOW));
    Host::try_new(config, deps)
}

#[test]
fn invalid_or_duplicate_device_receipt_identity_checkpoint_fails_closed() {
    use hyperreactor_kernel::checkpoint::{CheckpointEnvelope, DeviceActionId, DeviceOutcome, DeviceRecord};
    let dir = temp_dir("receipts-invalid");
    let done_base = Arc::new(AtomicU64::new(0));
    {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/receipts", 1, 1)));
        let mut host = open_receipt_host(&dir, device, receipt_registry(&[("one", 1, done_base.clone())]));
        host.register(0, Ring::Reactor, Rights::ALL, Arc::new(receipt_trigger("go", "one", 1)), NOW).unwrap();
        host.checkpoint_now().unwrap();
    }
    let base: CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    let handle = receipt_handle(&base);
    let valid = synthetic_receipt(&handle, 1);
    let next_session = base.payload.revision.checked_add(1).unwrap();
    assert!(next_session >= 2, "base checkpoint revision leaves room for prior receipt session 1");
    let attempts: Vec<(&str, Vec<DeviceRecord>)> = vec![
        ("duplicate id", vec![valid.clone(), valid.clone()]),
        ("zero session", vec![DeviceRecord { id: DeviceActionId { session: 0, stream: (1, 1), call: 1 }, ..valid.clone() }]),
        ("future session", vec![DeviceRecord { id: DeviceActionId { session: next_session, stream: (1, 1), call: 1 }, ..valid.clone() }]),
        ("pending without ticket", vec![DeviceRecord { ticket: None, outcome: DeviceOutcome::Pending, ..valid.clone() }]),
        ("applied without ticket", vec![DeviceRecord { ticket: None, outcome: DeviceOutcome::Applied, ..valid.clone() }]),
        ("possible with ticket", vec![DeviceRecord { ticket: Some(7), outcome: DeviceOutcome::Possible, ..valid.clone() }]),
    ];
    for (label, records) in attempts {
        let mut envelope = base.clone();
        envelope.payload.pending.device_records = records;
        seal_receipt_checkpoint(&dir, &mut envelope);
        let bytes = std::fs::read(dir.join("state.json")).unwrap();
        let registry = receipt_registry(&[("one", 1, Arc::new(AtomicU64::new(0)))]);
        let error = match try_receipt_host(&dir, registry) {
            Ok(_) => panic!("{label}: invalid receipt checkpoint must fail closed"),
            Err(error) => error,
        };
        assert!(error.contains("invalid or duplicate device receipt identity"), "{label}: {error}");
        assert_eq!(std::fs::read(dir.join("state.json")).unwrap(), bytes, "{label}: failed startup leaves checkpoint bytes unchanged");
    }
    let mut valid_envelope = base.clone();
    let second = synthetic_receipt(&handle, 2);
    valid_envelope.payload.pending.device_records = vec![valid.clone(), second.clone()];
    seal_receipt_checkpoint(&dir, &mut valid_envelope);
    let host = try_receipt_host(&dir, receipt_registry(&[("one", 1, Arc::new(AtomicU64::new(0)))])).expect("valid receipt checkpoint still opens after rejected attempts");
    assert_eq!(host.device_receipts().collect::<Vec<_>>(), vec![valid, second]);
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn legacy_v1_checkpoint_without_device_records_restores_and_records_new_receipts() {
    use hyperreactor_kernel::checkpoint::{CheckpointEnvelope, DeviceOutcome};
    use hyperreactor_kernel::host::testing::ActScript;
    let dir = temp_dir("receipts-legacy-v1");
    let done_base = Arc::new(AtomicU64::new(0));
    {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/receipts", 1, 1)));
        let mut host = open_receipt_host(&dir, device, receipt_registry(&[("one", 1, done_base.clone())]));
        host.register(0, Ring::Reactor, Rights::ALL, Arc::new(receipt_trigger("go", "one", 5)), NOW).unwrap();
        host.checkpoint_now().unwrap();
    }
    let base: CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    let handle = receipt_handle(&base);
    let old = synthetic_receipt(&handle, 1);
    let mut modern = base.clone();
    modern.payload.pending.device_records = vec![old.clone()];
    modern.checksum = hyperreactor_kernel::checkpoint::payload_checksum(&modern.payload).unwrap();
    let modern_text = serde_json::to_string(&modern).unwrap();
    assert!(modern_text.contains("\"device_records\""), "non-empty history writes the additive receipt field");
    let mut legacy = base.clone();
    legacy.payload.pending.device_records.clear();
    legacy.checksum = hyperreactor_kernel::checkpoint::payload_checksum(&legacy.payload).unwrap();
    let legacy_text = serde_json::to_string(&legacy).unwrap();
    assert!(
        !legacy_text.contains("\"device_records\""),
        "empty history omits the additive field so existing v1 checksums stay valid: {legacy_text}"
    );
    write_checkpoint_text(&dir, &legacy_text);

    let device = Arc::new(RecordingDevice::new(scene("https://example.com/receipts", 1, 1)));
    let done = Arc::new(AtomicU64::new(0));
    let mut host = open_receipt_host(&dir, device.clone(), receipt_registry(&[("one", 1, done.clone())]));
    let report = host.recovery_report().expect("legacy v1 checkpoint without receipts opens").clone();
    assert!(report.recovered, "{report:?}");
    assert_eq!(report.restored_triggers.len(), 1, "restored Trigger list: {:?}", report.restored_triggers);
    assert!(
        host.device_receipts().collect::<Vec<_>>().is_empty(),
        "legacy v1 checkpoint restores with an empty receipt history and never revives omitted records"
    );
    let restored = host.contract_trigger_at(0).expect("restored slot 0").0;
    assert_eq!(host.kernel().state(restored).unwrap().status(), hyperreactor_kernel::contract::Status::Paused);
    let mut now = NOW;
    host.deliver(Event::ExternalChannel { channel: "go".into() }, now + 1);
    for _ in 0..5 { now += 10; host.step(now); }
    assert!(device.acts().is_empty() && host.device_receipts().count() == 0, "paused legacy restore issues no device action and invents no receipt");
    host.resume_recovered(restored).unwrap();
    device.hold_acts(true);
    host.deliver(Event::ExternalChannel { channel: "go".into() }, now + 100);
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        now += 1000;
        host.step(now);
        if device.held_tickets().len() == 1 && host.device_receipts().count() == 1 { break; }
        assert!(
            std::time::Instant::now() < deadline,
            "timeout waiting new legacy receipt: held={} receipts={} pending={}",
            device.held_tickets().len(),
            host.device_receipts().count(),
            host.pending_device_effects()
        );
        std::thread::yield_now();
    }
    let ticket = device.held_tickets()[0];
    assert!(device.answer_held(ticket, ActScript::applied()));
    pump_receipt_done(&mut host, &mut now, &done, "legacy receipt new action");
    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 1, "exactly one new receipt after the legacy restore: {records:?}");
    assert_eq!(records[0].outcome, DeviceOutcome::Applied);
    assert_eq!(records[0].trigger, handle);
    assert_ne!(records[0].id, old.id, "new action allocates a fresh action id rather than reviving the omitted legacy record");
    assert!(records[0].id.session > old.id.session, "new session exceeds the omitted legacy session");
    host.checkpoint_now().unwrap();
    let raw: CheckpointEnvelope = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(raw.payload.pending.device_records, records, "new checkpoint records the new receipt without reviving the legacy record");
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn checkpoint_and_recovery_config_validation_matches_the_documented_contract() {
    use hyperreactor_kernel::host::config::{CheckpointFsync, ConfigError};

    let errors_for = |text: &str| match HostConfig::check(text, NOW) {
        Ok(_) => panic!("the configuration must be refused: {text}"),
        Err(errors) => errors,
    };

    // Defaults are off/pause with FULL fsync and no checkpoint path.
    let (defaults, _) = HostConfig::check(r#"{"device":{"url":"about:blank"}}"#, NOW)
        .expect("an omitted checkpoint section uses the documented defaults");
    assert_eq!(defaults.checkpoint.mode, CheckpointMode::Off);
    assert_eq!(defaults.checkpoint.path, None);
    assert_eq!(defaults.checkpoint.fsync, CheckpointFsync::Full);
    assert_eq!(defaults.recovery.on_restart, RecoveryRestartMode::Pause);
    assert_eq!(defaults.checkpoint_startup_path().unwrap(), None);

    // An explicit off mode is accepted and ignores a leftover path without I/O.
    let (off, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"checkpoint":{"mode":"off","fsync":"FULL","path":"data/unused.json"},"recovery":{"on_restart":"pause"}}"#,
        NOW,
    )
    .expect("checkpoint.mode=off accepts explicit defaults");
    assert_eq!(off.checkpoint.mode, CheckpointMode::Off);
    assert_eq!(off.checkpoint_startup_path().unwrap(), None);

    // resume_rebased is parsed but refused rather than treated as pause.
    let errors = errors_for(
        r#"{"device":{"url":"about:blank"},"recovery":{"on_restart":"resume_rebased"}}"#,
    );
    assert_eq!(
        errors,
        [ConfigError::new(
            "recovery.on_restart",
            "recovery.on_restart=resume_rebased is not implemented in checkpoint schema v1; use pause"
        )]
    );

    // durable requires a non-blank checkpoint.path.
    for checkpoint in [
        json!({"mode": "durable"}),
        json!({"mode": "durable", "path": "   "}),
    ] {
        let doc = json!({"device": {"url": "about:blank"}, "checkpoint": checkpoint});
        let errors = errors_for(&doc.to_string());
        assert_eq!(
            errors,
            [ConfigError::new(
                "checkpoint.path",
                "checkpoint.path is required when checkpoint.mode=durable"
            )],
            "checkpoint={checkpoint}"
        );
    }

    // durable also requires a durable archive path that survives with it.
    let errors = errors_for(
        r#"{"device":{"url":"about:blank"},"checkpoint":{"mode":"durable","path":"data/state.json"}}"#,
    );
    assert_eq!(
        errors,
        [ConfigError::new(
            "checkpoint.mode",
            "checkpoint.mode=durable requires archive.path with durable archive mode so committed context nodes survive with the checkpoint"
        )]
    );
    let errors = errors_for(
        r#"{"device":{"url":"about:blank"},"archive":{"path":"data/archive.sqlite","mode":"ephemeral"},"checkpoint":{"mode":"durable","path":"data/state.json"}}"#,
    );
    assert_eq!(
        errors,
        [
            ConfigError::new(
                "archive.mode",
                "`ephemeral` cannot be combined with archive.path; remove archive.path or use `durable`"
            ),
            ConfigError::new(
                "checkpoint.mode",
                "checkpoint.mode=durable requires archive.path with durable archive mode so committed context nodes survive with the checkpoint"
            ),
        ]
    );

    // The checkpoint and archive must not share one file.
    let errors = errors_for(
        r#"{"device":{"url":"about:blank"},"archive":{"path":"data/state.json"},"checkpoint":{"mode":"durable","path":"data/state.json"}}"#,
    );
    assert_eq!(
        errors,
        [ConfigError::new(
            "checkpoint.path",
            "checkpoint.path must not be the archive.path file"
        )]
    );

    // A durable archive and a distinct checkpoint path pass and resolve to the
    // trimmed checkpoint path for startup.
    let (durable, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"archive":{"path":"data/archive.sqlite","mode":"durable"},"checkpoint":{"mode":"durable","path":"data/state.json","fsync":"FULL"},"recovery":{"on_restart":"pause"}}"#,
        NOW,
    )
    .expect("the documented durable combination is accepted");
    assert_eq!(durable.checkpoint.mode, CheckpointMode::Durable);
    assert_eq!(durable.checkpoint.fsync, CheckpointFsync::Full);
    assert_eq!(durable.recovery.on_restart, RecoveryRestartMode::Pause);
    assert_eq!(
        durable.checkpoint_startup_path().unwrap(),
        Some(PathBuf::from("data/state.json"))
    );
}
