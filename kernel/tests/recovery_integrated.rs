#![cfg(feature = "sqlite")]
//! Phase49 integrated contract: immutable operator check validates the context
//! item_labels checkpoint evidence with the same rules as explicit Host restore.
use hyperreactor_kernel::{
    history::ContentClass,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput, scene},
    },
    inference::Protocol,
    prompt::CachePoint,
    transport::testing::ScriptedTransport,
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::{Path,PathBuf}, process::{Command,Output}, sync::Arc, time::Duration};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW:u64=1_000_000; const LATE:u64=99_000_000_000_000;
fn write_model(dir:&Path)->String{let p=dir.join("model.json"); std::fs::write(&p, r#"{"scripts":[[{"type":"completed"}]]}"#).unwrap(); p.to_string_lossy().replace('\\',"/")}
fn config_text(dir:&Path)->String{let _=std::fs::create_dir_all(dir.join("browser"));std::fs::write(dir.join("page.html"),"<html><body>integrated recovery fixture</body></html>").unwrap();std::fs::write(dir.join("browser/adapter.mjs"),"// recovery-check and test fixture do not launch this adapter\n").unwrap();let arch=dir.join("archive.sqlite").to_string_lossy().replace('\\',"/");let cp=dir.join("state.json").to_string_lossy().replace('\\',"/");let model=write_model(dir);
json!({"device":{"url":"page.html"},"kernel":{"slots":12},"tools":{"enabled":false},"panel":{"port":0},"model":{"kind":"script","path":model},"archive":{"mode":"durable","path":arch},"checkpoint":{"mode":"durable","path":cp,"fsync":"FULL"},"recovery":{"on_restart":"pause"},
 "triggers":[{"slot":0,"ring":"system","owner":"host","clearance":2,"content_classes":["security","privacy"],"rights":["fire","renew","commit","inference","hid","tts","view","signal"],"root_grants":[{"holder":"self","target":"self","right":"read"},{"holder":"self","target":"self","right":"new"},{"holder":"self","target":"self","right":"renew"}],"source":{"kind":"external","external":{"channel":"op"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"integrated item evidence"}]},"lifecycle":{"renew_mode":"auto"}}]}).to_string()}
fn unique(tag:&str)->PathBuf{let d=std::env::temp_dir().join(format!("hr-phase49-int-{tag}-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));let _=std::fs::remove_dir_all(&d);std::fs::create_dir_all(&d).unwrap();d}
fn deps()->HostDeps{let mut deps=HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/integrated",1,1))));deps.output=Arc::new(RecordingOutput::new());deps.model=Some(Arc::new(ScriptedTransport::new(vec![])));deps.clock=Arc::new(ManualClock::new(NOW));deps}
fn mixed(public:&str,secret:&str)->Arc<CachePoint>{CachePoint::committed(vec![json!({"role":"system","content":"stable system"}),json!({"role":"user","content":public}),json!({"role":"user","content":secret}),json!({"role":"assistant","content":"tail"})],vec![hyperreactor_kernel::harness::schema()],Protocol::Functions).unwrap()}
struct Fixture{dir:PathBuf,config_path:PathBuf,text:String,rev:u64,source:i64}
fn fresh_host(text:&str,register:bool)->(Host,i64){let (mut config,resolved)=HostConfig::check(text,NOW).expect("valid fixture config");config.security.policy=open_policy();let mut host=Host::try_new(config,deps()).expect("fixture Host");if register{for trigger in &resolved.triggers{host.register_planned(trigger,NOW).unwrap();}for trigger in &resolved.triggers{for grant in &trigger.grants{let holder=host.harness().resolve(&grant.holder).unwrap();let target=host.harness().resolve(&grant.target).unwrap();host.allow_root(holder,target,&grant.op).unwrap();}}}let source=host.archive_mut().save(None,&mixed("PHASE49-INT-PUBLIC","PHASE49-INT-SECRET-CANARY")).expect("save labeled source");(host,source)}
fn fixture(tag:&str,label:bool)->Fixture{let dir=unique(tag);let text=config_text(&dir);let config_path=dir.join("host.json");std::fs::write(&config_path,&text).unwrap();let (mut host,source)=fresh_host(&text,true);if label{let audit=host.label_item(source,2,ContentClass::PRIVACY,ContentClass::NONE).unwrap();assert_eq!(audit.after,ContentClass::PRIVACY);host.archive_mut().await_writes(Duration::from_secs(2));}let rev=host.checkpoint_now().expect("checkpoint");drop(host);Fixture{dir,config_path,text,rev,source}}
fn snapshot(dir:&Path)->BTreeMap<String,Vec<u8>>{fn walk(base:&Path,dir:&Path,out:&mut BTreeMap<String,Vec<u8>>){for e in std::fs::read_dir(dir).unwrap_or_else(|e|panic!("read {}: {e}",dir.display())){let e=e.unwrap();let p=e.path();if e.file_type().unwrap().is_dir(){walk(base,&p,out)}else{out.insert(p.strip_prefix(base).unwrap().to_string_lossy().replace('\\',"/"),std::fs::read(&p).unwrap());}}}let mut out=BTreeMap::new();walk(dir,dir,&mut out);out}
fn run(config:&Path,args:&[&str])->Output{Command::new(env!("CARGO_BIN_EXE_hr-host")).arg("--config").arg(config).args(args).output().expect("spawn real hr-host")}
fn parse_out(out:&Output)->Value{assert!(out.status.success(),"probe exit {:?}\nstdout: {}\nstderr: {}",out.status,String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));String::from_utf8_lossy(&out.stdout).lines().find_map(|l|l.strip_prefix("hr-host: recovery ")).map(|s|serde_json::from_str(s).expect("probe JSON")).expect("recovery probe line")}
fn cp_json(dir:&Path)->Value{serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap()}
fn saved_revision(dir:&Path)->u64{cp_json(dir)["payload"]["archive"]["item_labels"]["revision"].as_u64().expect("checkpoint carries item_labels revision")}
fn raw_revision(archive:&Path)->u64{let db=rusqlite::Connection::open(archive).unwrap();let r:i64=db.query_row("SELECT revision FROM item_label_revision WHERE id=1",[],|r|r.get(0)).unwrap();r as u64}
fn quiesce(archive:&Path){let db=rusqlite::Connection::open(archive).unwrap();db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();}
fn rewrite_checkpoint_without_item_evidence(dir:&Path)->u64{let path=dir.join("state.json");let mut v:Value=serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();v["payload"]["archive"].as_object_mut().unwrap().remove("item_labels");let mut env:hyperreactor_kernel::checkpoint::CheckpointEnvelope=serde_json::from_value(v).unwrap();assert!(env.payload.archive.item_labels.is_none());env.checksum=hyperreactor_kernel::checkpoint::payload_checksum(&env.payload).unwrap();std::fs::write(&path,serde_json::to_vec(&env).unwrap()).unwrap();env.payload.revision}
fn cleanup(dir:&Path){let _=std::fs::remove_dir_all(dir);}

#[test]
fn valid_labeled_checkpoint_plain_is_byte_clean_and_explicit_resume_accepts_same_health(){
 let fx=fixture("valid-labeled",true);let cp=cp_json(&fx.dir);let labels=&cp["payload"]["archive"]["item_labels"];assert_eq!(labels["revision"],json!(saved_revision(&fx.dir)));assert_eq!(labels["item_rows"],json!(4));assert_eq!(labels["labeled_nodes"],json!(1));assert_eq!(labels["digest"].as_str().unwrap().len(),64);assert_eq!(raw_revision(&fx.dir.join("archive.sqlite")),saved_revision(&fx.dir));let before=snapshot(&fx.dir);assert!(!before.keys().any(|k|k.ends_with("-wal")||k.ends_with("-shm")),"fixture archive cleanly closed");
 let plain=parse_out(&run(&fx.config_path,&["--recovery-check"]));assert_eq!(plain["read_only"],json!(true));assert_eq!(plain["report"]["recovered"],json!(true));assert_eq!(plain["report"]["revision"],json!(fx.rev));assert_eq!(plain["resumed"],json!(0));assert_eq!(plain["before"],plain["after"]);assert_eq!(plain["before"].as_array().unwrap()[0]["status"],json!("paused"));assert_eq!(snapshot(&fx.dir),before,"plain check preserves every labeled checkpoint/archive byte and creates no WAL/SHM/lock");assert!(!before.keys().any(|k|k.ends_with("-wal")||k.ends_with("-shm")));
 let resumed=parse_out(&run(&fx.config_path,&["--recovery-check","--recovery-resume"]));assert_eq!(resumed["report"]["revision"],json!(fx.rev));assert!(resumed["resumed"].as_u64().unwrap()>=1);assert_eq!(resumed["after"].as_array().unwrap()[0]["status"],json!("running"));cleanup(&fx.dir);
}

#[test]
fn newer_legal_post_checkpoint_item_metadata_is_accepted_by_plain_check_and_resume(){
 let fx=fixture("legal-newer",true);let saved_rev=saved_revision(&fx.dir);let archive=fx.dir.join("archive.sqlite");let (mut host,_)=fresh_host(&fx.text,false);assert!(host.recovery_report().is_some());host.label_item(fx.source,2,ContentClass::NONE,ContentClass::PRIVACY).unwrap();host.archive_mut().await_writes(Duration::from_secs(2));drop(host);quiesce(&archive);let now=raw_revision(&archive);assert!(now>saved_rev,"legal metadata transaction bumped persistent revision: {saved_rev}->{now}");assert_eq!(saved_revision(&fx.dir),saved_rev,"post-checkpoint archive change does not rewrite checkpoint JSON");
 let before=snapshot(&fx.dir);let plain=parse_out(&run(&fx.config_path,&["--recovery-check"]));assert_eq!(plain["read_only"],json!(true));assert_eq!(plain["report"]["recovered"],json!(true));assert_eq!(plain["resumed"],json!(0));assert_eq!(snapshot(&fx.dir),before,"accepting newer legal labels is read-only; no SHM/WAL created");assert!(!before.keys().any(|k|k.ends_with("-wal")||k.ends_with("-shm")));
 let resumed=run(&fx.config_path,&["--recovery-check","--recovery-resume"]);assert!(resumed.status.success(),"explicit resume accepts newer archive metadata: {}\n{}",String::from_utf8_lossy(&resumed.stdout),String::from_utf8_lossy(&resumed.stderr));let j=parse_out(&resumed);assert_eq!(j["report"]["revision"],json!(fx.rev));assert!(j["resumed"].as_u64().unwrap()>=1);cleanup(&fx.dir);
}

fn assert_same_revision_tamper_rejected(tag:&str, mutation:&str){
 let fx=fixture(tag,true);let archive=fx.dir.join("archive.sqlite");let saved_rev=saved_revision(&fx.dir);let raw=rusqlite::Connection::open(&archive).unwrap();raw.execute_batch(&mutation.replace("{source}",&fx.source.to_string())).unwrap_or_else(|e|panic!("tamper sql failed for {tag}: {e}"));if mutation.contains("UPDATE"){assert!(raw.changes()>0,"tamper update changed no row for {tag}");}raw.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();drop(raw);assert_eq!(raw_revision(&archive),saved_rev,"same revision deliberately unchanged by tamper");
 let before=snapshot(&fx.dir);let plain=run(&fx.config_path,&["--recovery-check"]);assert_eq!(plain.status.code(),Some(2),"same-revision {tag} must be rejected by immutable inspect: {}\n{}",String::from_utf8_lossy(&plain.stdout),String::from_utf8_lossy(&plain.stderr));assert!(plain.stdout.is_empty());let e=String::from_utf8_lossy(&plain.stderr);assert!(e.contains("archive item-label state at revision")&&e.contains("differs from checkpoint evidence"),"plain same-rev diagnostic: {e}");assert_eq!(snapshot(&fx.dir),before,"plain rejection leaves tampered files byte-identical and creates no SHM/WAL");
 let resume=run(&fx.config_path,&["--recovery-check","--recovery-resume"]);assert_eq!(resume.status.code(),Some(2),"explicit resume must reject same-revision {tag} too");assert!(resume.stdout.is_empty());let e=String::from_utf8_lossy(&resume.stderr);assert!(e.contains("archive item-label state at revision")&&e.contains("differs from checkpoint evidence"),"resume same-rev diagnostic: {e}");cleanup(&fx.dir);
}
#[test] fn same_revision_tampered_item_label_row_is_rejected_by_plain_and_resume(){assert_same_revision_tamper_rejected("tamper-row","UPDATE item_content_labels SET content_classes=0 WHERE node={source} AND pos=2;");}
#[test] fn same_revision_missing_item_label_row_is_rejected_by_plain_and_resume(){assert_same_revision_tamper_rejected("missing-row","DELETE FROM item_content_labels WHERE node={source} AND pos=2;");}

#[test]
fn old_archive_item_label_rollback_is_rejected_by_plain_and_resume(){
 let dir=unique("rollback");let text=config_text(&dir);let config_path=dir.join("host.json");std::fs::write(&config_path,&text).unwrap();let (mut host,source)=fresh_host(&text,true);let initial=host.checkpoint_now().unwrap();assert!(initial>=1);drop(host);let archive=dir.join("archive.sqlite");let backup=dir.join("archive-before-labels.sqlite");{let raw=rusqlite::Connection::open(&archive).unwrap();raw.execute("VACUUM INTO ?1",[backup.to_string_lossy().as_ref()]).unwrap();}let backup_rev=raw_revision(&backup);
 let (mut host,_)=fresh_host(&text,false);host.label_item(source,2,ContentClass::PRIVACY,ContentClass::NONE).unwrap();host.archive_mut().await_writes(Duration::from_secs(2));let _new_cp=host.checkpoint_now().unwrap();let saved_label_rev=saved_revision(&dir);assert!(saved_label_rev>0);drop(host);
 for suffix in ["","-wal","-shm"]{let _=std::fs::remove_file(format!("{}{suffix}",archive.display()));}std::fs::copy(&backup,&archive).unwrap();assert!(backup_rev < saved_label_rev,"fixture backup is older metadata: {backup_rev} < {saved_label_rev}");assert_eq!(raw_revision(&archive),backup_rev,"archive rolled back to pre-label metadata revision");
 let before=snapshot(&dir);let plain=run(&config_path,&["--recovery-check"]);assert_eq!(plain.status.code(),Some(2));assert!(plain.stdout.is_empty());let e=String::from_utf8_lossy(&plain.stderr);assert!(e.contains("archive item-label revision")&&e.contains("older than checkpoint evidence"),"plain rollback diagnostic: {e}");assert_eq!(snapshot(&dir),before,"rollback rejection is read-only; no SHM/WAL/lock");
 let resume=run(&config_path,&["--recovery-check","--recovery-resume"]);assert_eq!(resume.status.code(),Some(2),"explicit resume must reject rolled-back archive");assert!(resume.stdout.is_empty());let e=String::from_utf8_lossy(&resume.stderr);assert!(e.contains("archive item-label revision")&&e.contains("older than checkpoint evidence"),"resume rollback diagnostic: {e}");cleanup(&dir);
}

#[test]
fn old_checkpoint_without_item_labels_is_readable_by_plain_and_resume_even_without_revision_table(){
 let fx=fixture("old-none",true);let rev=rewrite_checkpoint_without_item_evidence(&fx.dir);assert_eq!(rev,fx.rev);let archive=fx.dir.join("archive.sqlite");{let raw=rusqlite::Connection::open(&archive).unwrap();raw.execute_batch("DROP TABLE item_label_revision;").unwrap();raw.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();}assert_eq!(cp_json(&fx.dir)["payload"]["archive"].get("item_labels"),None,"old checkpoint has no item_labels field");
 let before=snapshot(&fx.dir);let plain=parse_out(&run(&fx.config_path,&["--recovery-check"]));assert_eq!(plain["read_only"],json!(true));assert_eq!(plain["report"]["recovered"],json!(true));assert_eq!(plain["report"]["revision"],json!(fx.rev));assert_eq!(plain["resumed"],json!(0));assert_eq!(snapshot(&fx.dir),before,"old None checkpoint skips item evidence without mutating/migrating archive and creates no SHM/WAL/lock");
 let resumed=run(&fx.config_path,&["--recovery-check","--recovery-resume"]);assert!(resumed.status.success(),"explicit resume migrates an old archive and accepts old None evidence: {}\n{}",String::from_utf8_lossy(&resumed.stdout),String::from_utf8_lossy(&resumed.stderr));let j=parse_out(&resumed);assert_eq!(j["report"]["revision"],json!(fx.rev));assert!(j["resumed"].as_u64().unwrap()>=1);cleanup(&fx.dir);
}
