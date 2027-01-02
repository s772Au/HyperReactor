//! Phase51 real filesystem tests for the optional durable redacted audit journal.
use hyperreactor_kernel::{
 host::{Host, HostDeps, ManualClock, audit_journal::{read_audit_journal, read_audit_journal_bounded, AuditJournalLine, DurableAuditJournal, HARD_MAX_BYTES}, audit_index::AuditRecord, config::HostConfig, testing::{RecordingDevice, RecordingOutput, scene}},
 obs::{EventKind, TriggerRef},
 security::{Mode, Policy, Rule},
 transport::testing::ScriptedTransport,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{fs, path::{Path,PathBuf}, sync::Arc};
const NOW:u64=1_000_000; const LATE:u64=99_000_000_000_000;
fn unique(tag:&str)->PathBuf{let d=std::env::temp_dir().join(format!("hr-phase51-{tag}-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));let _=fs::remove_dir_all(&d);fs::create_dir_all(&d).unwrap();d}
fn open_policy()->Policy{let mut p=Policy::default();for r in [Rule::TargetIdentity,Rule::HitTestMissing,Rule::HitTestFailed,Rule::UnidentifiedTarget]{p.set(r,Mode::Off);}p}
fn write_fixture_files(dir:&Path)->String{fs::create_dir_all(dir.join("browser")).unwrap();fs::write(dir.join("page.html"),"<html><body>journal</body></html>").unwrap();fs::write(dir.join("browser/adapter.mjs"),"// durable audit journal tests do not launch the adapter\n").unwrap();let model=dir.join("model.json");fs::write(&model,r#"{"scripts":[[{"type":"completed"}]]}"#).unwrap();model.to_string_lossy().replace('\\',"/")}
fn config_text(dir:&Path,journal:Option<&Path>,max_bytes:u64,fsync:bool,query_enabled:bool)->String{let model=write_fixture_files(dir);let mut audit=json!({"query_enabled":query_enabled,"capacity":64});if let Some(j)=journal{audit["journal"]=json!({"path":j.to_string_lossy(),"max_bytes":max_bytes,"fsync_each_record":fsync});}json!({"device":{"url":"page.html"},"kernel":{"slots":8},"tools":{"enabled":false},"panel":{"port":0},"model":{"kind":"script","path":model},"audit":audit,"recovery":{"on_restart":"pause"},"triggers":[{"slot":0,"ring":"system","owner":"host","clearance":0,"content_classes":[],"rights":["fire","renew","commit","inference","view","signal"],"source":{"kind":"external","external":{"channel":"op"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"durable journal input"}]},"lifecycle":{"renew_mode":"auto"}}]}).to_string()}
fn deps()->HostDeps{let mut deps=HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/journal",1,1))));deps.output=Arc::new(RecordingOutput::new());deps.model=Some(Arc::new(ScriptedTransport::new(vec![])));deps.clock=Arc::new(ManualClock::new(NOW));deps}
fn boot(dir:&Path,journal:&Path,max:u64,fsync:bool,query:bool)->Host{let text=config_text(dir,Some(journal),max,fsync,query);let (mut config,_)=HostConfig::check(&text,NOW).expect("journal fixture config");config.security.policy=open_policy();Host::try_new(config,deps()).expect("Host with audit journal")}
fn emit(host:&Host,at:u64,round:u64,tag:&str){host.bus().emit(at,EventKind::Other("round.aborted".to_owned()),None,Some(round),json!({"id":tag,"status":"failed","count":7,"reason":"PHASE51-CANARY-RAW-REASON-9f3b","error":"PHASE51-CANARY-RAW-ERROR-a8d2","content":"PHASE51-CANARY-RAW-MODEL-BODY-0c71","api_key":"AAAAAAAAAAAAAAAA","nested":{"token":"PHASE51-CANARY-NESTED"},"changes":[{"path":"audit.capacity","before":"PHASE51-CANARY-BEFORE","after":"PHASE51-CANARY-AFTER"}]}));}
fn cleanup(dir:&Path){let _=fs::remove_dir_all(dir);}

#[test]
fn journal_is_redacted_hash_chained_append_only_and_reads_back_after_real_restart(){
 let dir=unique("restart");let journal=dir.join("audit.journal.jsonl");let h1=boot(&dir,&journal,65536,true,false);assert!(h1.audit_stats().is_none(),"journal works without in-memory trace enabled");assert_eq!(h1.audit_journal_path(),Some(journal.as_path()));
 emit(&h1,1234,3,"before-restart");emit(&h1,1250,3,"before-restart-2");let stats=h1.audit_journal_stats().unwrap();assert!(stats.appended>=2&&stats.write_errors==0&&stats.dropped_capacity==0,"journal stats after emits: {stats:?}");drop(h1);
 let first=read_audit_journal(&journal).expect("valid journal after drop");assert!(first.bytes>0);assert_eq!(first.entries.len() as u64,stats.lines_on_disk);for (i,e) in first.entries.iter().enumerate(){assert_eq!(e.journal_seq,i as u64+1,"contiguous journal sequence");assert_eq!(e.v,1);if i==0{assert_eq!(e.prev,"0000000000000000000000000000000000000000000000000000000000000000");}else{assert_eq!(e.prev,first.entries[i-1].hash);}}
 let found=first.entries.iter().find(|e|e.record.data["id"]==json!("before-restart")).expect("emitted audit record retained");assert_eq!(found.record.seq>0,true);assert_eq!(found.record.at_us,1234);assert_eq!(found.record.round,Some(3));assert_eq!(found.record.kind,"round.aborted");assert_eq!(found.record.data["status"],json!("failed"));assert_eq!(found.record.data["count"],json!(7));assert_eq!(found.record.data["paths"],json!(["audit.capacity"]),"only config path retained, never before/after values");assert!(found.record.data.get("content").is_none()&&found.record.data.get("api_key").is_none()&&found.record.data.get("nested").is_none());assert!(found.record.failure,"round.aborted classified as failure");
 let raw=fs::read_to_string(&journal).unwrap();for canary in ["PHASE51-CANARY-RAW-REASON","PHASE51-CANARY-RAW-ERROR","PHASE51-CANARY-RAW-MODEL-BODY","AAAAAAAAAAAAAAAA","PHASE51-CANARY-NESTED","PHASE51-CANARY-BEFORE","PHASE51-CANARY-AFTER"]{assert!(!raw.contains(canary),"raw secret/canary must never reach durable journal: {canary}");}assert!(raw.ends_with('\n'));let bytes_before=fs::read(&journal).unwrap();
 // New Host instance = real restart: chain/sequence continue and prior bytes are never rewritten.
 let h2=boot(&dir,&journal,65536,true,false);emit(&h2,2234,4,"after-restart");let stats2=h2.audit_journal_stats().unwrap();assert!(stats2.appended>=1&&stats2.write_errors==0);drop(h2);let second=read_audit_journal(&journal).expect("valid chained journal after restart");assert!(second.entries.len()>first.entries.len());assert_eq!(second.entries[0],first.entries[0]);assert!(fs::read(&journal).unwrap().starts_with(&bytes_before),"append-only: existing bytes untouched");let after=second.entries.iter().find(|e|e.record.data["id"]==json!("after-restart")).expect("post-restart audit record");assert!(after.journal_seq>first.entries.last().unwrap().journal_seq);for (i,e) in second.entries.iter().enumerate(){assert_eq!(e.journal_seq,i as u64+1);if i>0{assert_eq!(e.prev,second.entries[i-1].hash);}}
 cleanup(&dir);
}

#[test]
fn size_cap_is_hard_append_only_and_new_records_are_counted_dropped(){
 let dir=unique("cap");let journal=dir.join("audit.journal.jsonl");let max=1800u64;let host=boot(&dir,&journal,max,false,false);for i in 0..40u64{emit(&host,1000+i,i+1,if i%2==0{"cap-event"}else{"cap-event-other-id"});}let stats=host.audit_journal_stats().unwrap();assert!(stats.appended>=1,"at least one record fits: {stats:?}");assert!(stats.dropped_capacity>0,"small cap drops later records explicitly: {stats:?}");assert_eq!(stats.write_errors,0);let bytes=fs::read(&journal).unwrap();assert!(bytes.len() as u64<=max,"file never exceeds cap: {} <= {max}",bytes.len());assert!(bytes.ends_with(b"\n"));let read=read_audit_journal(&journal).expect("capped journal still fully valid");assert_eq!(read.entries.len() as u64,stats.lines_on_disk);assert_eq!(stats.bytes_on_disk,bytes.len() as u64);let before=bytes.clone();emit(&host,9999,99,"must-be-dropped-after-cap");assert_eq!(fs::read(&journal).unwrap(),before,"cap drops new records without rewriting existing bytes");let stats_after=host.audit_journal_stats().unwrap();assert_eq!(stats_after.appended,stats.appended);assert!(stats_after.dropped_capacity>stats.dropped_capacity);drop(host);cleanup(&dir);
}

#[test]
fn open_and_readback_fail_closed_on_missing_tail_truncation_mid_corruption_and_oversize_without_repair(){
 let dir=unique("corrupt");let missing=dir.join("missing.jsonl");assert!(read_audit_journal(&missing).unwrap_err().contains("cannot read"));let empty=DurableAuditJournal::open(&missing,4096,true).expect("missing journal is created empty by explicit opt-in");assert_eq!(empty.stats().lines_on_disk,0);drop(empty);assert_eq!(read_audit_journal(&missing).unwrap().entries.len(),0,"new empty opt-in journal has no fabricated history");
 let journal=dir.join("audit.journal.jsonl");let host=boot(&dir,&journal,65536,true,false);emit(&host,1001,1,"one");emit(&host,1002,2,"two");emit(&host,1003,3,"three");drop(host);let valid=fs::read(&journal).unwrap();let valid_read=read_audit_journal(&journal).unwrap();assert_eq!(valid_read.entries.len()>=3,true);
 // Tail truncated (no newline): fail closed, bytes untouched.
 let tail=dir.join("tail.jsonl");let cut=valid.len()-5;fs::write(&tail,&valid[..cut]).unwrap();let before=fs::read(&tail).unwrap();let err=read_audit_journal(&tail).unwrap_err();assert!(err.contains("tail is truncated"),"tail diagnostic: {err}");let err=DurableAuditJournal::open(&tail,65536,true).err().expect("truncated tail refuses Host startup");assert!(err.contains("tail is truncated"),"open tail diagnostic: {err}");assert_eq!(fs::read(&tail).unwrap(),before,"open never truncates/repairs tail");
 // Mid corruption: mutate a byte in the middle of a complete record.
 let mid=dir.join("mid.jsonl");let mut corrupted=valid.clone();let pos=corrupted.len()/2;corrupted[pos]=if corrupted[pos]==b'A'{b'B'}else{b'A'};fs::write(&mid,&corrupted).unwrap();let before=fs::read(&mid).unwrap();let err=format!("{:?}",read_audit_journal(&mid).unwrap_err());assert!(err.contains("corrupt JSON")||err.contains("checksum mismatch")||err.contains("journal_seq")||err.contains("prev hash"),"mid corruption diagnostic: {err}");assert!(DurableAuditJournal::open(&mid,65536,true).is_err(),"mid-corrupt journal refuses Host startup");assert_eq!(fs::read(&mid).unwrap(),before);
 // Missing a middle line: sequence/chain gap must fail, not skip silently.
 let gap=dir.join("gap.jsonl");let lines:Vec<&[u8]>=valid.split_inclusive(|b|*b==b'\n').collect();assert!(lines.len()>=3);let mut missing_line=Vec::new();for (i,l) in lines.iter().enumerate(){if i!=1{missing_line.extend_from_slice(l);}}fs::write(&gap,&missing_line).unwrap();let err=format!("{:?}",read_audit_journal(&gap).unwrap_err());assert!(err.contains("journal_seq")||err.contains("prev hash"),"gap diagnostic: {err}");
 // Existing file larger than configured cap: fail closed without rewrite.
 let oversized=dir.join("oversized.jsonl");fs::write(&oversized,&valid).unwrap();let before=fs::read(&oversized).unwrap();let err=DurableAuditJournal::open(&oversized,1024,true).err().expect("oversize refuses");assert!(err.contains("exceeds configured max_bytes"),"oversize diagnostic: {err}");assert_eq!(fs::read(&oversized).unwrap(),before);
 cleanup(&dir);
}

#[test]
fn default_is_disabled_unchanged_and_invalid_journal_config_is_rejected_before_io(){
 let dir=unique("disabled");let text=config_text(&dir,None,65536,true,false);let (mut config,_)=HostConfig::check(&text,NOW).expect("default/no journal config valid");config.security.policy=open_policy();let host=Host::try_new(config,deps()).expect("default Host");assert!(host.audit_journal_stats().is_none());assert!(host.audit_journal_path().is_none());drop(host);assert_eq!(fs::read_dir(&dir).unwrap().filter_map(|e|e.ok()).filter(|e|e.file_name().to_string_lossy().contains("journal")).count(),0,"disabled default creates no journal artifact");
 let mut blank:Value=serde_json::from_str(&text).unwrap();blank["audit"]["journal"]=json!({"path":"  ","max_bytes":65536,"fsync_each_record":false});assert!(HostConfig::check(&blank.to_string(),NOW).is_err(),"blank explicit path rejected");let mut tiny:Value=serde_json::from_str(&text).unwrap();tiny["audit"]["journal"]=json!({"path":"x","max_bytes":10,"fsync_each_record":false});assert!(HostConfig::check(&tiny.to_string(),NOW).is_err(),"tiny max_bytes rejected");cleanup(&dir);
}

#[test]
fn a_second_writer_is_refused_and_the_lock_releases_on_drop() {
    let dir = unique("lock");
    let journal = dir.join("audit.journal.jsonl");
    let first = DurableAuditJournal::open(&journal, 65536, true).expect("first writer opens");
    let error = match DurableAuditJournal::open(&journal, 65536, true) {
        Ok(_) => panic!("a second writer must be refused"),
        Err(error) => error,
    };
    assert!(
        error.contains("already owned"),
        "second-writer diagnostic must name the ownership conflict: {error}"
    );
    drop(first);
    let second = DurableAuditJournal::open(&journal, 65536, true)
        .expect("dropping the first handle releases the writer lock");
    drop(second);
    cleanup(&dir);
}

// ---------- Round120 PHASE52: readback cannot trust a valid checksum to excuse non-projection data ----------
#[derive(Serialize)]
struct CanonicalUnsigned<'a> { v: u8, journal_seq: u64, prev: &'a str, record: &'a AuditRecord }
fn seal_line(mut line: AuditJournalLine) -> String {
    let unsigned = CanonicalUnsigned { v: line.v, journal_seq: line.journal_seq, prev: &line.prev, record: &line.record };
    line.hash = hyperreactor_kernel::checkpoint::hex_bytes(&hyperreactor_kernel::native::sha256(&serde_json::to_vec(&unsigned).unwrap()));
    serde_json::to_string(&line).unwrap()
}
fn valid_first_line(tag: &str) -> (PathBuf, AuditJournalLine, String) {
    let dir=unique(tag); let journal=dir.join("audit.journal.jsonl"); let host=boot(&dir,&journal,65536,false,false);
    emit(&host,1234,3,"strict-audit"); emit(&host,2234,4,"strict-audit-2"); drop(host);
    let valid=fs::read_to_string(&journal).unwrap(); let raw=valid.lines().next().expect("valid first line").to_owned();
    let line:AuditJournalLine=serde_json::from_str(&raw).expect("v1 valid record still deserializes");
    assert_eq!(seal_line(line.clone()),raw,"fixture hash is canonical valid");
    (dir,line,raw)
}
fn expect_rejected(journal:&Path, raw:&str, contains:&str) {
    fs::write(journal,format!("{raw}\n")).unwrap();
    let before=fs::read(journal).unwrap();
    let err=read_audit_journal(journal).expect_err("forged record must fail standalone readback");
    assert!(err.contains(contains),"readback diagnostic expected {contains:?}: {err}");
    let err=read_audit_journal_bounded(journal,65536).expect_err("forged record must fail configured readback");
    assert!(err.contains(contains),"bounded diagnostic expected {contains:?}: {err}");
    let open_err=DurableAuditJournal::open(journal,65536,true).err().expect("forged journal must refuse Host restart/open");
    assert!(open_err.contains(contains),"open diagnostic expected {contains:?}: {open_err}");
    assert_eq!(fs::read(journal).unwrap(),before,"failed readback/open must leave forged bytes unchanged");
}

#[test]
fn round120_hardening_valid_hash_cannot_authorize_unknown_or_nonprojection_data() {
    let (dir,base,raw)=valid_first_line("strict-known-bad");
    // Record-level unknown field: original hash remains the valid canonical hash
    // of the known AuditRecord (an ignoring deserializer would reseal it unchanged).
    let marker=",\"hash\":\""; let cut=raw.find(marker).expect("hash suffix");
    let mut unknown=raw[..cut].to_owned(); assert!(unknown.ends_with('}')); unknown.pop();
    unknown.push_str(",\"injected\":\"PHASE52-CANARY-RECORD-UNKNOWN\"}"); unknown.push_str(&raw[cut..]);
    assert!(unknown.ends_with(&raw[cut..]),"stored checksum untouched and valid for the canonical known fields");
    expect_rejected(&dir.join("record-unknown.jsonl"),&unknown,"unknown field `injected`");
    // Nested TriggerRef unknown field: checksum recomputed over valid known trigger.
    let mut nested=base.clone(); nested.record.trigger=Some(TriggerRef{kernel:0,slot:7,generation:2});
    let sealed_nested=seal_line(nested); let needle="\"generation\":2";
    let at=sealed_nested.find(needle).expect("trigger generation in sealed canonical line")+needle.len();
    let forged_trigger=format!("{}{}{}",&sealed_nested[..at],",\"injected\":\"PHASE52-CANARY-TRIGGER-UNKNOWN\"",&sealed_nested[at..]);
    expect_rejected(&dir.join("trigger-unknown.jsonl"),&forged_trigger,"unknown field `injected`");
    // Unknown/nested/non-whitelisted data with SHA-256 recomputed over the forged record.
    let mut bad_data=base.clone();
    bad_data.record.data.as_object_mut().unwrap().insert("api_key".to_owned(),json!("PHASE52-CANARY-ARBITRARY-DATA"));
    let sealed=seal_line(bad_data);
    assert!(!sealed.contains(&base.hash),"forgery carries a newly recomputed checksum");
    expect_rejected(&dir.join("data-unknown.jsonl"),&sealed,"nonconforming redacted record");
    // Ensure it passed the checksum and was refused by the projection validator.
    fs::write(dir.join("data-unknown.jsonl"),format!("{sealed}\n")).unwrap();
    let why=read_audit_journal(&dir.join("data-unknown.jsonl")).unwrap_err(); assert!(why.contains("api_key")&&why.contains("whitelist")&&!why.contains("checksum mismatch"),"validator, not hash, rejects rehashed unknown data: {why}");
    let mut nested_data=base.clone();
    nested_data.record.data.as_object_mut().unwrap().insert("nested".to_owned(),json!({"token":"PHASE52-CANARY-NESTED"}));
    expect_rejected(&dir.join("data-nested.jsonl"),&seal_line(nested_data),"not in the AuditIndex projection whitelist");
    cleanup(&dir);
}

#[test]
fn high_volume_emits_account_every_record_as_appended_or_dropped() {
    // Per-record fsync plus a small byte cap makes the writer slower than the
    // producer, so the bounded queue can fill while byte-cap drops continue.
    // Every emitted event must be either durable (`appended`) or counted once
    // as a capacity drop (`dropped_capacity`: queue-full + byte-cap); the
    // flushed counters must be idempotent and match the validated readback.
    let dir = unique("volume-accounting");
    let journal = dir.join("audit.journal.jsonl");
    let max_bytes = 327_680u64;
    let input_events = 20_000u64;
    let host = boot(&dir, &journal, max_bytes, true, false);
    for i in 0..input_events {
        emit(&host, 10_000 + i, i + 1, "volume-accounting-event");
    }
    let stats = host.audit_journal_stats().unwrap();
    assert_eq!(stats.write_errors, 0, "no disk failures: {stats:?}");
    assert_eq!(
        stats.appended + stats.dropped_capacity,
        input_events,
        "every input event is appended or dropped exactly once: {stats:?}"
    );
    assert!(
        stats.appended >= 1,
        "small cap still admits one record: {stats:?}"
    );
    assert!(
        stats.dropped_capacity > 0,
        "volume exceeds the byte cap: {stats:?}"
    );
    assert_eq!(
        stats.lines_on_disk, stats.appended,
        "one on-disk line per appended record: {stats:?}"
    );
    assert!(stats.bytes_on_disk <= max_bytes, "hard byte cap: {stats:?}");
    let repeated = host.audit_journal_stats().unwrap();
    assert_eq!(
        repeated, stats,
        "stats() is a flush fence and repeated reads never re-count: {repeated:?}"
    );
    drop(host);
    let bytes = fs::read(&journal).unwrap();
    assert!(bytes.len() as u64 <= max_bytes);
    assert_eq!(bytes.len() as u64, stats.bytes_on_disk);
    assert!(bytes.ends_with(b"\n"));
    let readback = read_audit_journal_bounded(&journal, max_bytes)
        .expect("capped journal readback is fully valid");
    assert_eq!(
        readback.entries.len() as u64,
        stats.appended,
        "readback lines equal appended count"
    );
    assert_eq!(readback.bytes, stats.bytes_on_disk);
    cleanup(&dir);
}

#[test]
fn round120_hardening_rehashed_bad_types_normalization_and_derived_flags_are_rejected() {
    let (dir,base,_raw)=valid_first_line("strict-grammar-bad");
    let cases:Vec<(&str,Box<dyn Fn(&mut AuditRecord)> ,&str)>=vec![
        ("reason-raw",Box::new(|r|{r.data["reason"]=json!("PHASE52-CANARY raw reason with spaces");}),"not a member of the closed reason_category output set"),
        ("error-type",Box::new(|r|{r.data["error"]=json!(77);}),"must be a category string"),
        ("outcome-raw",Box::new(|r|{r.data["outcome"]=json!("Failed PHASE52-CANARY extra text");}),"not an outcome_category-normalized"),
        ("path-raw",Box::new(|r|{r.data["path"]=json!("../PHASE52 CANARY raw path");}),"path_component-normalized"),
        ("paths-raw-item",Box::new(|r|{r.data["paths"]=json!(["audit.capacity","raw PHASE52 CANARY path"]);}),"path item is not path_component-normalized"),
        ("stream-negative",Box::new(|r|{r.data["stream"]=json!([1,-2]);}),"non-u64 item"),
        ("frame-ids-over64",Box::new(|r|{r.data["frame_ids"]=json!(vec![7u64;65]);}),"more than 64 numbers"),
        ("count-string",Box::new(|r|{r.data["count"]=json!("7");}),"boolean or integer"),
        ("count-float",Box::new(|r|{r.data["count"]=json!(7.5);}),"boolean or integer"),
        ("status-raw",Box::new(|r|{r.data["status"]=json!("PHASE52-CANARY raw status with spaces");}),"safe_token-normalized token"),
        ("id-too-long",Box::new(|r|{r.data["id"]=json!("a".repeat(97));}),"safe_token-normalized token"),
        ("data-array",Box::new(|r|{r.data=json!(["PHASE52-CANARY-ARRAY"]);}),"record.data must be a whitelist object"),
        ("failure-flipped",Box::new(|r|{r.failure=!r.failure;}),"record.failure=false is inconsistent"),
        ("config-change-flipped",Box::new(|r|{r.config_change=true;}),"record.config_change must equal"),
        ("kind-unsanitized",Box::new(|r|{r.kind="PHASE52 CANARY raw kind with spaces".to_owned();}),"record.kind is not a sanitized safe token"),
    ];
    for (name, mutate, expected) in cases {
        let mut record=base.record.clone(); mutate(&mut record);
        let mut line=base.clone(); line.record=record;
        let forged=seal_line(line);
        expect_rejected(&dir.join(format!("{name}.jsonl")),&forged,expected);
    }
    cleanup(&dir);
}

#[test]
fn round120_hardening_missing_required_fields_fail_even_with_recomputed_syntax_valid_checksum() {
    let (dir,_base,raw)=valid_first_line("strict-missing");
    // Raw missing AuditRecord field. The stored digest is computed over these
    // modified unsigned bytes; serde rejects the missing field before any trust.
    let broken=raw.replacen("\"failure\":true,","",1); assert_ne!(broken,raw);
    let marker=",\"hash\":\""; let cut=broken.find(marker).expect("hash suffix");
    let digest=hyperreactor_kernel::checkpoint::hex_bytes(&hyperreactor_kernel::native::sha256(&broken.as_bytes()[..cut]));
    let forged=format!("{},\"hash\":\"{digest}\"}}",&broken[..cut]);
    expect_rejected(&dir.join("missing-record-field.jsonl"),&forged,"missing field `failure`");
    // Missing nested TriggerRef field after re-validating a canonical sealed line.
    let mut line:AuditJournalLine=serde_json::from_str(&raw).unwrap(); line.record.trigger=Some(TriggerRef{kernel:0,slot:7,generation:2});
    let sealed=seal_line(line); let broken_trigger=sealed.replacen(",\"generation\":2","",1); assert_ne!(broken_trigger,sealed);
    let cut=broken_trigger.find(marker).unwrap(); let digest=hyperreactor_kernel::checkpoint::hex_bytes(&hyperreactor_kernel::native::sha256(&broken_trigger.as_bytes()[..cut]));
    let forged_trigger=format!("{},\"hash\":\"{digest}\"}}",&broken_trigger[..cut]);
    expect_rejected(&dir.join("missing-trigger-field.jsonl"),&forged_trigger,"missing field `generation`");
    // Missing record.data entirely.
    let data_start=raw.find("\"data\":{").expect("data property"); let data_end=raw.find("},\"failure\":").expect("end of data object")+2; // include comma after data
    let broken_data=format!("{}{}",&raw[..data_start],&raw[data_end..]); assert_ne!(broken_data,raw); assert!(!broken_data.contains("\"data\":"),"data field removed");
    let cut=broken_data.find(marker).unwrap(); let digest=hyperreactor_kernel::checkpoint::hex_bytes(&hyperreactor_kernel::native::sha256(&broken_data.as_bytes()[..cut]));
    let forged_data=format!("{},\"hash\":\"{digest}\"}}",&broken_data[..cut]);
    expect_rejected(&dir.join("missing-data-field.jsonl"),&forged_data,"missing field `data`");
    cleanup(&dir);
}

#[test]
fn round120_hardening_readback_cap_accepts_exact_boundary_and_refuses_smaller_or_hard_oversize_without_mutation() {
    let (dir,_line,_raw)=valid_first_line("strict-cap");
    let journal=dir.join("audit.journal.jsonl"); let bytes=fs::read(&journal).unwrap(); let len=bytes.len() as u64;
    let exact=read_audit_journal_bounded(&journal,len).expect("valid file exactly at configured cap accepted");
    assert_eq!(exact.bytes,len); assert_eq!(fs::read(&journal).unwrap(),bytes);
    let under=read_audit_journal_bounded(&journal,len-1).expect_err("one byte over lower configured cap refused");
    assert!(under.contains(&format!("exceeds configured max_bytes {}",len-1)),"bounded cap diagnostic: {under}");
    assert_eq!(fs::read(&journal).unwrap(),bytes,"cap refusal leaves bytes untouched");
    assert_eq!(read_audit_journal(&journal).expect("standalone documented hard cap accepts ordinary valid journal").bytes,len);
    assert!(len<HARD_MAX_BYTES);
    // Hard cap check is metadata-first: a sparse oversize file is refused before read.
    let huge=dir.join("hard-oversize.jsonl"); let f=fs::File::create(&huge).unwrap(); f.set_len(HARD_MAX_BYTES+1).unwrap(); drop(f);
    let before=fs::metadata(&huge).unwrap().len(); let err=read_audit_journal(&huge).unwrap_err();
    assert!(err.contains(&format!("exceeds configured max_bytes {HARD_MAX_BYTES}")),"hard cap diagnostic: {err}");
    assert_eq!(fs::metadata(&huge).unwrap().len(),before); assert_eq!(before,HARD_MAX_BYTES+1);
    let err=read_audit_journal_bounded(&huge,u64::MAX).unwrap_err(); assert!(err.contains("exceeds configured max_bytes"),"caller cap cannot widen hard bound: {err}");
    assert_eq!(fs::metadata(&huge).unwrap().len(),before);
    cleanup(&dir);
}

#[test]
fn round120_hardening_all_closed_reason_categories_roundtrip_in_reason_and_error() {
    // Regression for the P1 compatibility bug: five valid closed category
    // outputs contain underscores and are NOT fixed points of reason_category.
    // Validation must test membership in the closed output set, never reclassify
    // a stored label as raw input (which would wrongly turn it into `other`).
    let dir=unique("strict-reason-closed-positive"); let journal=dir.join("audit.journal.jsonl");
    let host=boot(&dir,&journal,65536,true,false);
    let cases=[("not offered","not_offered"),("not yet visible","not_visible"),("not wired","not_wired"),("no archive","no_archive"),("no context archive","no_archive"),("not found","not_found")];
    let mut emitted:Vec<(&str,&str)>=Vec::new(); let mut at=10_000u64; let mut round=1u64;
    for (raw,expected) in cases {
        for field in ["reason","error"] {
            let mut data=serde_json::Map::new(); data.insert(field.to_owned(),json!(raw));
            host.bus().emit(at,EventKind::Other("round.aborted".to_owned()),None,Some(round),Value::Object(data));
            emitted.push((field,expected)); at+=1; round+=1;
        }
    }
    let stats=host.audit_journal_stats().unwrap(); assert!(stats.appended>=emitted.len() as u64&&stats.write_errors==0&&stats.dropped_capacity==0,"append accepts legitimate closed categories: {stats:?}");
    drop(host);
    let first=read_audit_journal(&journal).expect("every legitimate closed reason/error category must pass readback");
    assert_eq!(first.bytes as usize,fs::read(&journal).unwrap().len());
    assert_eq!(read_audit_journal_bounded(&journal,65536).expect("bounded readback accepts same valid journal").entries,first.entries);
    let raw_text=fs::read_to_string(&journal).unwrap();
    for (raw,_) in cases { assert!(!raw_text.contains(&format!("\"{raw}\"")),"raw phrase {raw:?} must never be stored, only normalized category"); }
    for (i,(field,expected)) in emitted.iter().enumerate() {
        let record=&first.entries[i].record;
        assert_eq!(record.kind,"round.aborted"); assert!(record.failure);
        let data=record.data.as_object().expect("projected object");
        assert_eq!(data.len(),1,"only emitting field reason/error present: {data:?}"); assert_eq!(data.get(*field),Some(&json!(expected)),"closed category output for emitted {field} #{i}");
        assert_eq!(first.entries[i].journal_seq,i as u64+1);
    }
    // Real restart: strict Host::open must accept the already persisted categories
    // without rewriting old bytes, then continue appending/readback with them.
    let before_bytes=fs::read(&journal).unwrap(); let before_len=first.entries.len();
    let restarted=boot(&dir,&journal,65536,true,false);
    restarted.bus().emit(20_001,EventKind::Other("round.aborted".to_owned()),None,Some(77),json!({"reason":"not offered","error":"not found"}));
    let stats2=restarted.audit_journal_stats().unwrap(); assert!(stats2.appended>=1&&stats2.write_errors==0,"restart continues append: {stats2:?}"); drop(restarted);
    let second=read_audit_journal(&journal).expect("restart with closed categories remains readable");
    assert!(second.entries.len()>before_len); assert!(fs::read(&journal).unwrap().starts_with(&before_bytes),"old bytes untouched by restart append");
    let last=second.entries.last().unwrap(); assert_eq!(last.record.data.get("reason"),Some(&json!("not_offered"))); assert_eq!(last.record.data.get("error"),Some(&json!("not_found"))); assert!(last.record.failure);
    // Same accepted roundtrip through the bounded configured-cap API.
    let bounded=read_audit_journal_bounded(&journal,65536).expect("bounded readback after restart"); assert_eq!(bounded.entries.len(),second.entries.len());
    cleanup(&dir);
}

#[test]
fn quarantine_reason_is_a_closed_projection_before_durable_append_and_readback() {
    let dir = unique("quarantine-reason-closed");
    let journal = dir.join("audit.journal.jsonl");
    let host = boot(&dir, &journal, 65536, true, false);
    host.bus().emit(
        111,
        EventKind::Other("tool.quarantined".to_owned()),
        None,
        None,
        json!({
            "task_scope": 7u64,
            "task_id": 9u64,
            "member_namespace": 1u64,
            "member_object": 42u64,
            "member_generation": 3u64,
            "quarantine_reason": "guessed",
            "since_us": 110u64,
        }),
    );
    host.bus().emit(
        112,
        EventKind::Other("tool.quarantined".to_owned()),
        None,
        None,
        json!({
            "task_scope": 7u64,
            "task_id": 9u64,
            "member_namespace": 1u64,
            "member_object": 42u64,
            "member_generation": 3u64,
            "quarantine_reason": "unconfirmed",
            "since_us": 110u64,
        }),
    );
    let stats = host.audit_journal_stats().unwrap();
    assert_eq!(stats.write_errors, 0);
    assert_eq!(stats.dropped_capacity, 0);
    assert!(stats.lines_on_disk >= 2, "both emitted events were appended: {stats:?}");
    drop(host);

    // Without projection-time closure the forged token would be written with a
    // valid checksum and this whole-file readback would fail. The closed
    // projection instead omits only that field and the journal remains valid.
    let readback = read_audit_journal(&journal)
        .expect("closed projection must not poison the durable journal");
    let invalid = readback
        .entries
        .iter()
        .find(|entry| entry.record.at_us == 111)
        .expect("forged raw event still produced its redacted record");
    assert!(invalid.record.failure);
    assert!(invalid.record.data.get("quarantine_reason").is_none());
    assert_eq!(invalid.record.data["task_id"], json!(9));
    assert_eq!(invalid.record.data["member_object"], json!(42));
    assert_eq!(invalid.record.data["since_us"], json!(110));
    let valid = readback
        .entries
        .iter()
        .find(|entry| entry.record.at_us == 112)
        .expect("valid quarantine reason record was appended");
    assert!(valid.record.failure);
    assert_eq!(valid.record.data["quarantine_reason"], json!("unconfirmed"));
    let raw = fs::read_to_string(&journal).unwrap();
    assert!(!raw.contains("guessed"), "forged token never reaches disk");
    assert!(raw.contains("\"quarantine_reason\":\"unconfirmed\""));
    cleanup(&dir);
}

#[test]
fn string_step_and_step_ticket_survive_durable_journal_restart_and_readback() {
    // Follow-up for #438: macro step ids are safe-token strings, not only
    // numbers. They must pass projection, durable append, full readback
    // revalidation on restart, and keep the chain append-only.
    let dir = unique("string-step");
    let journal = dir.join("audit.journal.jsonl");
    let host = boot(&dir, &journal, 65536, true, false);
    host.bus().emit(
        1300,
        EventKind::EffectQueued,
        None,
        None,
        json!({
            "effect_id": 1,
            "op": "click",
            "origin": "macro_step",
            "root_round": 3,
            "parent_round": 4,
            "invocation": 7,
            "step": "click_ok",
            "step_ticket": 42,
            "stream": [2, 5],
        }),
    );
    // An unsafe raw step string must be omitted before it can poison the
    // journal; later strict readback/open would otherwise reject the file.
    host.bus().emit(
        1301,
        EventKind::EffectQueued,
        None,
        None,
        json!({
            "effect_id": 2,
            "op": "click",
            "invocation": 7,
            "step": "raw page text with spaces",
            "step_ticket": 43,
        }),
    );
    // Legacy numeric step records stay readable.
    host.bus().emit(
        1302,
        EventKind::EffectQueued,
        None,
        Some(9),
        json!({"effect_id": 3, "op": "click", "step": 7}),
    );
    let stats = host.audit_journal_stats().unwrap();
    assert_eq!(stats.write_errors, 0);
    assert_eq!(stats.dropped_capacity, 0);
    assert_eq!(stats.appended, 3, "one durable record per emitted event: {stats:?}");
    drop(host);

    let first = read_audit_journal(&journal).expect("string step record passes first readback");
    assert_eq!(first.entries.len(), 3);
    let string_step = first.entries.iter().find(|e| e.record.at_us == 1300).expect("string step record");
    assert_eq!(string_step.record.data["step"], json!("click_ok"));
    assert_eq!(string_step.record.data["step_ticket"], json!(42));
    assert_eq!(string_step.record.data["origin"], json!("macro_step"));
    let unsafe_step = first.entries.iter().find(|e| e.record.at_us == 1301).expect("unsafe step record");
    assert!(unsafe_step.record.data.get("step").is_none(), "unsafe raw step text must be omitted: {:?}", unsafe_step.record.data);
    assert_eq!(unsafe_step.record.data["step_ticket"], json!(43));
    let legacy = first.entries.iter().find(|e| e.record.at_us == 1302).expect("legacy numeric step record");
    assert_eq!(legacy.record.data["step"], json!(7));
    let raw = fs::read_to_string(&journal).unwrap();
    assert!(!raw.contains("raw page text with spaces"), "unsafe step text never reaches disk: {raw}");
    assert!(raw.contains("\"step\":\"click_ok\""));
    let before = fs::read(&journal).unwrap();

    // Real restart: Host::open revalidates every persisted record (including
    // the string step) and then continues the same journal sequence/chain.
    let restarted = boot(&dir, &journal, 65536, true, false);
    restarted.bus().emit(
        2300,
        EventKind::EffectQueued,
        None,
        None,
        json!({"effect_id": 4, "op": "click", "invocation": 8, "step": "second_ok", "step_ticket": 44}),
    );
    let stats2 = restarted.audit_journal_stats().unwrap();
    assert_eq!(stats2.write_errors, 0);
    assert_eq!(stats2.appended, 1);
    assert_eq!(stats2.lines_on_disk, 4);
    drop(restarted);
    let second = read_audit_journal(&journal).expect("restarted string step journal remains readable");
    assert_eq!(second.entries.len(), 4);
    assert!(fs::read(&journal).unwrap().starts_with(&before), "append-only: old bytes untouched after restart");
    let after = second.entries.iter().find(|e| e.record.at_us == 2300).expect("post-restart record");
    assert_eq!(after.record.data["step"], json!("second_ok"));
    assert_eq!(after.record.data["step_ticket"], json!(44));
    assert_eq!(read_audit_journal_bounded(&journal, 65536).expect("bounded readback accepts string step").entries.len(), 4);
    cleanup(&dir);
}

#[test]
fn audit_capacity_and_journal_max_bytes_bounds_match_the_configuration_contract() {
    let dir = unique("audit-config-bounds");
    let journal = dir.join("audit.journal.jsonl");
    let text = config_text(&dir, Some(&journal), 65536, false, false);
    let base: Value = serde_json::from_str(&text).unwrap();

    let mut defaults = base.clone();
    defaults.as_object_mut().unwrap().remove("audit");
    let (config, _) = HostConfig::check(&defaults.to_string(), NOW).expect("audit defaults");
    assert_eq!(config.audit.capacity, 4096);
    assert_eq!(config.audit.journal.max_bytes, 8 * 1024 * 1024);
    assert_eq!(config.audit.journal.path, None);
    assert!(!config.audit.query_enabled);

    for capacity in [1usize, 65_536] {
        let mut value = base.clone();
        value["audit"]["capacity"] = json!(capacity);
        let (config, _) = HostConfig::check(&value.to_string(), NOW)
            .unwrap_or_else(|errors| panic!("capacity {capacity} should be accepted: {errors:?}"));
        assert_eq!(config.audit.capacity, capacity);
    }
    for capacity in [0usize, 65_537] {
        let mut value = base.clone();
        value["audit"]["capacity"] = json!(capacity);
        let errors = match HostConfig::check(&value.to_string(), NOW) {
            Ok(_) => panic!("capacity {capacity} should be rejected"),
            Err(errors) => errors,
        };
        assert_eq!(errors.len(), 1, "capacity {capacity}: {errors:?}");
        assert_eq!(errors[0].path, "audit.capacity");
        assert_eq!(
            errors[0].message,
            "audit.capacity must be between 1 and 65536 records"
        );
    }

    for max_bytes in [1024u64, 8 * 1024 * 1024, 64 * 1024 * 1024] {
        let mut value = base.clone();
        value["audit"]["journal"]["max_bytes"] = json!(max_bytes);
        let (config, _) = HostConfig::check(&value.to_string(), NOW).unwrap_or_else(|errors| {
            panic!("max_bytes {max_bytes} should be accepted: {errors:?}")
        });
        assert_eq!(config.audit.journal.max_bytes, max_bytes);
    }
    for max_bytes in [1023u64, 64 * 1024 * 1024 + 1] {
        let mut value = base.clone();
        value["audit"]["journal"]["max_bytes"] = json!(max_bytes);
        let errors = match HostConfig::check(&value.to_string(), NOW) {
            Ok(_) => panic!("max_bytes {max_bytes} should be rejected"),
            Err(errors) => errors,
        };
        assert_eq!(errors.len(), 1, "max_bytes {max_bytes}: {errors:?}");
        assert_eq!(errors[0].path, "audit.journal.max_bytes");
        assert_eq!(
            errors[0].message,
            "audit.journal.max_bytes must be between 1024 and 67108864 bytes"
        );
    }
    cleanup(&dir);
}
