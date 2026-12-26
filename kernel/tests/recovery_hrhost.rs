//! r4 A: real hr-host binary recovery-check subprocess with static config and recovered dynamic Trigger.
use hyperreactor_kernel::{Rights, Ring, history::ContentClass, contract::{TriggerConfig, config::{ExternalSpec, Protocol, SourceKind, TargetKind, BlockKind, BlockSpec}}, host::{Host, HostDeps, ManualClock, config::HostConfig, testing::{RecordingDevice, RecordingOutput, scene}}, security::{Mode, Policy, Rule}, transport::testing::ScriptedTransport};
use serde_json::{Value, json};
use std::{path::Path, process::Command, sync::Arc};
const NOW:u64=1_000_000; const LATE:u64=99_000_000_000_000;
fn open_policy()->Policy{let mut p=Policy::default();for r in [Rule::TargetIdentity,Rule::HitTestMissing,Rule::HitTestFailed,Rule::UnidentifiedTarget]{p.set(r,Mode::Off);}p}
fn write_model(dir:&Path)->String{let p=dir.join("model.json"); std::fs::write(&p, r#"{"scripts":[[{"type":"completed"}]]}"#).unwrap(); p.to_string_lossy().replace('\\',"/")}
fn config_text(dir:&Path)->String{let _=std::fs::create_dir_all(dir.join("browser")); std::fs::write(dir.join("page.html"),"<html><body>probe</body></html>").unwrap(); std::fs::write(dir.join("browser/adapter.mjs"),"// recovery-check does not launch this adapter\n").unwrap(); let arch=dir.join("archive.sqlite").to_string_lossy().replace('\\',"/");let cp=dir.join("state.json").to_string_lossy().replace('\\',"/");let model=write_model(dir);
json!({"device":{"url":"page.html"},"kernel":{"slots":12},"tools":{"enabled":false},"panel":{"port":0},"model":{"kind":"script","path":model},
 "archive":{"mode":"durable","path":arch},"checkpoint":{"mode":"durable","path":cp,"fsync":"FULL"},"recovery":{"on_restart":"pause"},
 "triggers":[{"slot":0,"ring":"system","owner":"host","clearance":2,"content_classes":["security","privacy"],"rights":["fire","renew","commit","inference","hid","tts","view","signal"],
  "root_grants":[{"holder":"self","target":"self","right":"read"},{"holder":"self","target":"self","right":"new"},{"holder":"self","target":"self","right":"renew"}],
  "source":{"kind":"external","external":{"channel":"op"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},
  "input":{"blocks":[{"kind":"text","text":"hr-host operator"}]},"lifecycle":{"renew_mode":"auto"}}]}).to_string()}
fn parse_probe(stdout:&str)->Value{stdout.lines().find_map(|l|l.strip_prefix("hr-host: recovery ")).map(|s|serde_json::from_str(s).expect("probe JSON")).expect("hr-host recovery probe line")}
fn snapshot(dir:&Path)->std::collections::BTreeMap<String,Vec<u8>>{fn walk(base:&Path,dir:&Path,out:&mut std::collections::BTreeMap<String,Vec<u8>>){for e in std::fs::read_dir(dir).unwrap_or_else(|e|panic!("read {}: {e}",dir.display())){let e=e.unwrap();let p=e.path();if e.file_type().unwrap().is_dir(){walk(base,&p,out)}else{out.insert(p.strip_prefix(base).unwrap().to_string_lossy().replace('\\',"/"),std::fs::read(&p).unwrap());}}}let mut out=std::collections::BTreeMap::new();walk(dir,dir,&mut out);out}
fn revision_of(dir:&Path)->u64{let raw=std::fs::read(dir.join("state.json")).expect("checkpoint file after explicit resume");let env=hyperreactor_kernel::checkpoint::decode_envelope(&raw).expect("valid checkpoint envelope");env.payload.revision}
fn run_raw(config:&Path,resume:bool,receipts:bool)->std::process::Output{let mut c=Command::new(env!("CARGO_BIN_EXE_hr-host"));c.arg("--config").arg(config).arg("--recovery-check");if receipts{c.arg("--recovery-receipts");}if resume{c.arg("--recovery-resume");}let out=c.output().expect("spawn real hr-host binary");assert!(out.status.success(),"hr-host probe exits 0: status {:?}\nstdout: {}\nstderr: {}",out.status,String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));out}
fn run_probe(config:&Path,resume:bool)->Value{parse_probe(&String::from_utf8_lossy(&run_raw(config,resume,false).stdout))}
fn synthetic_records(count:usize)->Vec<hyperreactor_kernel::checkpoint::DeviceRecord>{use hyperreactor_kernel::checkpoint::{DeviceActionId,DeviceOutcome,DeviceRecord,HandleCheckpoint};(0..count).map(|i|DeviceRecord{id:DeviceActionId{session:7,stream:(0,i as u64),call:i as u32},trigger:HandleCheckpoint{kernel:0,slot:0,generation:1},round:Some(i as u64+1),effect_id:i as u64+11,invocation:None,ticket:Some(i as u64+101),outcome:if i+1==count{DeviceOutcome::Pending}else{DeviceOutcome::Applied},at_us:i as u64+1000}).collect()}
fn seal_synthetic_records(dir:&Path,records:Vec<hyperreactor_kernel::checkpoint::DeviceRecord>){let path=dir.join("state.json");let env=hyperreactor_kernel::checkpoint::decode_envelope(&std::fs::read(&path).unwrap()).expect("original checkpoint decodes");let mut payload=env.payload;payload.pending.device_records=records;let sealed=payload.seal().expect("synthetic checkpoint seals");std::fs::write(&path,serde_json::to_vec(&sealed).unwrap()).unwrap();}

#[test]
fn real_hr_host_subprocess_reads_recovered_static_and_dynamic_triggers_without_regrant_and_resumes_explicitly() {
    let dir=std::env::temp_dir().join(format!("hr-host-recovery-{}",std::process::id()));let _=std::fs::remove_dir_all(&dir);std::fs::create_dir_all(&dir).unwrap();
    let text=config_text(&dir); let config_path=dir.join("host.json"); std::fs::write(&config_path,&text).unwrap();
    let (mut config,resolved)=HostConfig::check(&text,NOW).expect("formal host config"); config.security.policy=open_policy();
    let mut deps=HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/host-probe",1,1)))); deps.output=Arc::new(RecordingOutput::new()); deps.model=Some(Arc::new(ScriptedTransport::new(vec![]))); deps.clock=Arc::new(ManualClock::new(NOW));
    let mut host=Host::try_new(config,deps).expect("Host1 fresh start"); assert!(host.recovery_report().is_none());
    for trigger in &resolved.triggers { host.register_planned(trigger,NOW).unwrap(); }
    for trigger in &resolved.triggers { for grant in &trigger.grants { let holder=host.harness().resolve(&grant.holder).unwrap(); let target=host.harness().resolve(&grant.target).unwrap(); host.allow_root(holder,target,&grant.op).unwrap(); } }
    let t1=host.harness().resolve("T1").unwrap(); assert!(host.harness().has(t1,t1,"renew"));
    host.withdraw_root(t1,t1,"renew"); assert!(!host.harness().has(t1,t1,"renew"),"root revoked before checkpoint");
    let mut dc=TriggerConfig::default(); dc.source.kind=SourceKind::External; dc.source.external=Some(ExternalSpec{channel:"dyn".into()}); dc.target.kind=TargetKind::Llm; dc.inference.protocol=Protocol::Functions; dc.input.blocks=vec![BlockSpec{kind:BlockKind::Text,text:"dynamic restored child".into(),..Default::default()}]; dc.limits.max_fires=Some(3); dc.limits.expires_at_us=Some(LATE);
    let t2=host.register(1,Ring::Reactor,Rights::ALL,Arc::new(dc),NOW).expect("dynamic Trigger registered outside static config"); assert_eq!(host.harness().resolve("T2").unwrap(),t2); host.set_clearance(t2,1); host.set_content_classes(t2,ContentClass::PRIVACY);
    let rev=host.checkpoint_now().expect("durable checkpoint before hr-host replacement"); assert!(rev>=1); drop(host);
    let before_check=snapshot(&dir); assert_eq!(revision_of(&dir),rev,"fixture saved revision");
    let original_checkpoint=std::fs::read(dir.join("state.json")).unwrap();
    let initial_env=hyperreactor_kernel::checkpoint::decode_envelope(&original_checkpoint).expect("fixture envelope decodes"); assert!(initial_env.payload.pending.device_records.is_empty(),"no device actions means absent/empty persisted records");
    let legacy_raw=run_raw(&config_path,false,false); let paused=parse_probe(&String::from_utf8_lossy(&legacy_raw.stdout));
    assert_eq!(legacy_raw.stdout,format!("hr-host: recovery {}\n",paused).into_bytes(),"no-flag output is the exact legacy one-line JSON bytes");
    let legacy_keys:Vec<_>=paused.as_object().unwrap().keys().cloned().collect(); assert_eq!(legacy_keys,["after","before","read_only","report","resumed"]); assert!(paused.get("persisted_device_receipts").is_none(),"no-flag output never gains the opt-in field");
    assert_eq!(paused["read_only"],json!(true),"default recovery-check advertises read-only inspection: {paused}");
    assert_eq!(snapshot(&dir),before_check,"read-only check must leave EVERY durable/state/archive/artifact byte unchanged and create no lock/tmp files");
    let report=&paused["report"]; assert_eq!(report["recovered"],json!(true)); assert_eq!(report["revision"],json!(rev));
    let before=paused["before"].as_array().unwrap(); assert!(before.iter().any(|r|r["label"]==json!("T1")&&r["status"]==json!("paused")),"static T1 inspected paused: {before:?}"); assert!(before.iter().any(|r|r["label"]==json!("T2")&&r["status"]==json!("paused")),"dynamic T2 inspected paused: {before:?}");
    assert_eq!(paused["resumed"],json!(0)); assert_eq!(paused["after"],paused["before"],"no resume without explicit flag"); assert!(paused.get("permission_checks").is_none()&&paused.get("p05_checks").is_none(),"pure inspect does not pretend to execute Host permission/archive checks");
    let flag_empty_raw=run_raw(&config_path,false,true); let flag_empty=parse_probe(&String::from_utf8_lossy(&flag_empty_raw.stdout));
    assert_eq!(flag_empty["report"],paused["report"]); assert_eq!(flag_empty["before"],paused["before"]); assert_eq!(flag_empty["after"],paused["after"]); assert_eq!(flag_empty["read_only"],json!(true)); assert_eq!(flag_empty["resumed"],json!(0));
    assert_eq!(flag_empty["persisted_device_receipts"],json!({"total":0,"returned":0,"omitted":0,"records":[]}),"flag on absent/empty records reports an explicit empty projection");
    let flag_keys:Vec<_>=flag_empty.as_object().unwrap().keys().cloned().collect(); assert_eq!(flag_keys,["after","before","persisted_device_receipts","read_only","report","resumed"]);
    let paused_again=run_probe(&config_path,false); assert_eq!(paused_again["report"],paused["report"]); assert_eq!(snapshot(&dir),before_check,"repeated read-only check is idempotent and byte-clean"); assert_eq!(revision_of(&dir),rev);
    // Real checkpoint envelope, synthetic typed raw record lists: the display tail is not a validity bound.
    let records257=synthetic_records(257); seal_synthetic_records(&dir,records257.clone()); let synth257_snapshot=snapshot(&dir);
    let state_before=std::fs::metadata(dir.join("state.json")).unwrap().modified().unwrap(); let archive_before=std::fs::metadata(dir.join("archive.sqlite")).unwrap().modified().unwrap();
    assert_eq!(run_raw(&config_path,false,false).stdout,legacy_raw.stdout,"no-flag bytes stay identical even when persisted records exceed 256");
    let flag257=parse_probe(&String::from_utf8_lossy(&run_raw(&config_path,false,true).stdout)); let proj257=&flag257["persisted_device_receipts"];
    assert_eq!(proj257["total"],json!(257)); assert_eq!(proj257["returned"],json!(257)); assert_eq!(proj257["omitted"],json!(0));
    assert_eq!(proj257["records"],serde_json::to_value(&records257).unwrap(),"shape-valid 257 typed raw list (settled-like history plus pending last) is returned in stored order; not a runtime identity-validation claim");
    assert_eq!(proj257["records"][256]["outcome"],json!("pending"),"raw pending evidence is not reclassified"); assert_eq!(proj257["records"][0]["outcome"],json!("applied"));
    for old_key in ["after","before","read_only","report","resumed"]{assert_eq!(flag257[old_key],paused[old_key],"opt-in field preserves old values");}
    assert_eq!(snapshot(&dir),synth257_snapshot,"257-record read-only check leaves bytes unchanged"); assert_eq!(std::fs::metadata(dir.join("state.json")).unwrap().modified().unwrap(),state_before); assert_eq!(std::fs::metadata(dir.join("archive.sqlite")).unwrap().modified().unwrap(),archive_before);
    let records520=synthetic_records(520); seal_synthetic_records(&dir,records520.clone()); let synth520_snapshot=snapshot(&dir);
    let state520_before=std::fs::metadata(dir.join("state.json")).unwrap().modified().unwrap(); let archive520_before=std::fs::metadata(dir.join("archive.sqlite")).unwrap().modified().unwrap();
    let flag520=parse_probe(&String::from_utf8_lossy(&run_raw(&config_path,false,true).stdout)); let proj520=&flag520["persisted_device_receipts"];
    assert_eq!(proj520["total"],json!(520)); assert_eq!(proj520["returned"],json!(512)); assert_eq!(proj520["omitted"],json!(8));
    let tail520:Vec<_>=records520[8..].iter().cloned().collect(); assert_eq!(proj520["records"],serde_json::to_value(&tail520).unwrap(),"tail keeps the last 512 raw entries in stored order"); assert_eq!(proj520["records"][511]["outcome"],json!("pending"));
    assert_eq!(snapshot(&dir),synth520_snapshot,"520-record display-tail read-only check leaves bytes unchanged"); assert_eq!(std::fs::metadata(dir.join("state.json")).unwrap().modified().unwrap(),state520_before); assert_eq!(std::fs::metadata(dir.join("archive.sqlite")).unwrap().modified().unwrap(),archive520_before);
    std::fs::write(dir.join("state.json"),&original_checkpoint).unwrap(); assert_eq!(snapshot(&dir),before_check,"original checkpoint restored byte-exact");
    // Invalid flag usage is typed, exit2, stdout-empty and rejected before any config read.
    for bad_args in [vec!["--config","Z:/does-not-exist/r144-recovery-receipts.json","--recovery-check","--recovery-resume","--recovery-receipts"],vec!["--recovery-receipts"]]{let out=Command::new(env!("CARGO_BIN_EXE_hr-host")).args(&bad_args).output().expect("spawn invalid probe"); assert_eq!(out.status.code(),Some(2),"invalid receipts usage exits config error: {bad_args:?}"); assert!(out.stdout.is_empty(),"invalid usage writes no stdout: {bad_args:?}"); let err=String::from_utf8_lossy(&out.stderr); assert!(err.contains("hr-host: recovery-receipts error")&&err.contains("\"code\":\"invalid_argument\"")&&err.contains("requires --recovery-check without --recovery-resume"),"typed fixed diagnostic: {err}");}
    assert_eq!(snapshot(&dir),before_check,"misuse read nothing and left fixture unchanged");
    let resumed=run_probe(&config_path,true); let after=resumed["after"].as_array().unwrap();
    assert!(after.iter().any(|r|r["label"]==json!("T1")&&r["status"]==json!("running")),"explicit flag resumes static T1: {after:?}"); assert!(after.iter().any(|r|r["label"]==json!("T2")&&r["status"]==json!("running")),"explicit flag resumes dynamic T2: {after:?}");
    assert!(resumed["resumed"].as_u64().unwrap()>=2);
    assert_eq!(resumed["report"]["revision"],json!(rev)); assert!(revision_of(&dir)>rev,"only explicit --recovery-resume advances the durable revision; now {}",revision_of(&dir)); assert_ne!(snapshot(&dir),before_check);
    let checks=resumed["permission_checks"].as_array().expect("explicit restore reports permission checks"); assert!(checks.iter().any(|c|c["label"]==json!("T1")&&c["self_renew"]==json!(false)),"revoked root was not re-granted by hr-host registration: {checks:?}"); assert!(checks.iter().any(|c|c["label"]==json!("T1")&&c["self_read"]==json!(true)),"live root retained from checkpoint");
    let p05=resumed["p05_checks"].as_array().expect("explicit restore reports recovered P05 principals");
    let t1p05=p05.iter().find(|c|c["label"]==json!("T1")).expect("static T1 P05 check"); assert_eq!(t1p05["clearance"],json!(2)); assert_eq!(t1p05["classes"],json!(3)); assert_eq!(t1p05["harness_clearance"],json!(2)); assert_eq!(t1p05["harness_classes"],json!(3));
    let t2p05=p05.iter().find(|c|c["label"]==json!("T2")).expect("dynamic T2 P05 check"); assert_eq!(t2p05["clearance"],json!(1)); assert_eq!(t2p05["classes"],json!(2)); assert_eq!(t2p05["harness_clearance"],json!(1)); assert_eq!(t2p05["harness_classes"],json!(2));
    assert!(resumed["report"]["interrupted"].as_array().unwrap().is_empty()&&resumed["report"]["abandoned"].as_array().unwrap().is_empty(),"no old pending work restored");
    let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn receipts_flag_reports_explicit_zero_projection_when_no_checkpoint_exists_and_creates_nothing() {
    let dir=std::env::temp_dir().join(format!("hr-host-recovery-receipts-none-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let text=config_text(&dir); let config_path=dir.join("host.json"); std::fs::write(&config_path,&text).unwrap();
    let before=snapshot(&dir);
    let legacy_raw=run_raw(&config_path,false,false); let legacy=parse_probe(&String::from_utf8_lossy(&legacy_raw.stdout));
    assert_eq!(legacy_raw.stdout,format!("hr-host: recovery {}\n",legacy).into_bytes()); assert_eq!(legacy["report"],Value::Null); assert!(legacy.get("persisted_device_receipts").is_none());
    let flagged=parse_probe(&String::from_utf8_lossy(&run_raw(&config_path,false,true).stdout));
    assert_eq!(flagged["read_only"],json!(true)); assert_eq!(flagged["report"],Value::Null); assert_eq!(flagged["before"],json!([])); assert_eq!(flagged["resumed"],json!(0)); assert_eq!(flagged["after"],json!([]));
    assert_eq!(flagged["persisted_device_receipts"],json!({"total":0,"returned":0,"omitted":0,"records":[]}),"no checkpoint is still an explicit zero raw projection, not a missing report");
    assert_eq!(snapshot(&dir),before,"no checkpoint: pure inspections create no state, archive or lock files");
    assert!(!dir.join("state.json").exists() && !dir.join("archive.sqlite").exists());
    let _=std::fs::remove_dir_all(&dir);
}

#[test]
fn receipts_flag_on_corrupt_checkpoint_fails_closed_with_empty_stdout_and_no_writes() {
    let dir=std::env::temp_dir().join(format!("hr-host-recovery-receipts-corrupt-{}",std::process::id())); let _=std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let text=config_text(&dir); let config_path=dir.join("host.json"); std::fs::write(&config_path,&text).unwrap();
    std::fs::write(dir.join("state.json"),b"{not a valid checkpoint envelope").unwrap(); let before=snapshot(&dir);
    let out=Command::new(env!("CARGO_BIN_EXE_hr-host")).arg("--config").arg(&config_path).args(["--recovery-check","--recovery-receipts"]).output().expect("spawn corrupt checkpoint probe");
    assert_eq!(out.status.code(),Some(2),"corrupt checkpoint still exits config error with opt-in flag");
    assert!(out.stdout.is_empty(),"corrupt checkpoint never prints a partial projection");
    let err=String::from_utf8_lossy(&out.stderr); assert!(err.contains("hr-host: recovery-check:")&&err.contains("checkpoint"),"existing typed corrupt failure path: {err}");
    assert_eq!(snapshot(&dir),before,"corrupt read leaves bytes unchanged and creates no files");
    let _=std::fs::remove_dir_all(&dir);
}
