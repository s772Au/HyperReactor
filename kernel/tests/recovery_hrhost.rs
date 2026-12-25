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
fn run_probe(config:&Path,resume:bool)->Value{let mut c=Command::new(env!("CARGO_BIN_EXE_hr-host"));c.arg("--config").arg(config).arg("--recovery-check");if resume{c.arg("--recovery-resume");}let out=c.output().expect("spawn real hr-host binary");assert!(out.status.success(),"hr-host probe exits 0: status {:?}\nstdout: {}\nstderr: {}",out.status,String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));parse_probe(&String::from_utf8_lossy(&out.stdout))}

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
    let paused=run_probe(&config_path,false);
    assert_eq!(paused["read_only"],json!(true),"default recovery-check advertises read-only inspection: {paused}");
    assert_eq!(snapshot(&dir),before_check,"read-only check must leave EVERY durable/state/archive/artifact byte unchanged and create no lock/tmp files");
    let report=&paused["report"]; assert_eq!(report["recovered"],json!(true)); assert_eq!(report["revision"],json!(rev));
    let before=paused["before"].as_array().unwrap(); assert!(before.iter().any(|r|r["label"]==json!("T1")&&r["status"]==json!("paused")),"static T1 inspected paused: {before:?}"); assert!(before.iter().any(|r|r["label"]==json!("T2")&&r["status"]==json!("paused")),"dynamic T2 inspected paused: {before:?}");
    assert_eq!(paused["resumed"],json!(0)); assert_eq!(paused["after"],paused["before"],"no resume without explicit flag"); assert!(paused.get("permission_checks").is_none()&&paused.get("p05_checks").is_none(),"pure inspect does not pretend to execute Host permission/archive checks");
    let paused_again=run_probe(&config_path,false); assert_eq!(paused_again["report"],paused["report"]); assert_eq!(snapshot(&dir),before_check,"repeated read-only check is idempotent and byte-clean"); assert_eq!(revision_of(&dir),rev);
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
