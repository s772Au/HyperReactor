#![cfg(feature = "sqlite")]
//! PHASE49: Host P08 durable checkpoint/recovery preserves explicit item-level
//! labels, audits and the item_labeled marker. The durable archive DB is the
//! P08 authority; checkpoint payload carries evidence only. Missing rows after
//! restore must remain raw-node protected and item operations fail closed.
use hyperreactor_kernel::{
    Ring,
    archive_host::RoundRef,
    history::{Archive, ContentClass, Principal, Scope, Verb},
    host::{Host, HostDeps, ManualClock, config::HostConfig, testing::{RecordingDevice, RecordingOutput, scene}},
    prompt::CachePoint,
    security::{Mode, Policy, Rule},
    sql_source::SqlText,
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::Event,
    inference::Protocol,
};
use serde_json::json;
use std::{path::Path, sync::{Arc, Mutex}};
const NOW: u64 = 1_000_000; const LATE: u64 = 99_000_000_000_000;
fn open_policy() -> Policy { let mut p = Policy::default(); for r in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] { p.set(r, Mode::Off); } p }
fn config_text(dir: &Path) -> String {
    let model = dir.join("model.json"); std::fs::write(&model, r#"{"scripts":[[{"type":"completed"}]]}"#).unwrap();
    let arch = dir.join("archive.sqlite").to_string_lossy().replace('\\', "/");
    let cp = dir.join("state.json").to_string_lossy().replace('\\', "/");
    let model = model.to_string_lossy().replace('\\', "/");
    json!({"device":{"url":"page.html"},"kernel":{"slots":8},"tools":{"enabled":false},"panel":{"port":0},
        "model":{"kind":"script","path":model},
        "archive":{"mode":"durable","path":arch},"checkpoint":{"mode":"durable","path":cp,"fsync":"FULL"},"recovery":{"on_restart":"pause"},
        "triggers":[{"slot":0,"ring":"system","owner":"host","clearance":0,"content_classes":[],"rights":["fire","renew","commit","inference","view","signal"],
          "source":{"kind":"external","external":{"channel":"low"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},
          "input":{"blocks":[{"kind":"text","text":"PHASE49 recovery input"}]},"lifecycle":{"renew_mode":"auto"}}]
    }).to_string()
}
#[derive(Clone, Default)]
struct ManualTransport { sinks: Arc<Mutex<Vec<EventSink>>>, requests: Arc<Mutex<Vec<ModelRequest>>> }
impl ModelTransport for ManualTransport { fn stream_into(&self, request: ModelRequest, _cancel: CancelToken, sink: EventSink) { self.requests.lock().unwrap().push(request); self.sinks.lock().unwrap().push(sink); } }
impl ManualTransport {
    fn streams(&self) -> usize { self.sinks.lock().unwrap().len() }
    fn requests(&self) -> Vec<ModelRequest> { self.requests.lock().unwrap().clone() }
    fn complete(&self, index: usize) { let sink = self.sinks.lock().unwrap().get(index).cloned().expect("stream"); let _ = sink.send(TransportEvent::Completed { usage: None }); }
}
fn try_boot(dir: &Path, transport: Arc<ManualTransport>) -> Result<(Host, hyperreactor_kernel::Handle), String> {
    let text = config_text(dir);
    let (mut config, resolved) = HostConfig::check(&text, NOW).map_err(|e| format!("{e:?}"))?;
    config.security.policy = open_policy();
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/phase49", 1, 1))));
    deps.output = Arc::new(RecordingOutput::new()); deps.model = Some(transport); deps.clock = Arc::new(ManualClock::new(NOW));
    let mut host = Host::try_new(config, deps)?;
    let low = if host.recovery_report().is_some() { host.harness().resolve("T1").map_err(|e| format!("{e:?}"))? } else { host.register_planned(&resolved.triggers[0], NOW).map_err(|e| e.to_string())? };
    assert_eq!(host.trigger_label(low), "T1"); Ok((host, low))
}
fn boot(dir: &Path, transport: Arc<ManualTransport>) -> (Host, hyperreactor_kernel::Handle) { try_boot(dir, transport).expect("Host try_new") }
fn rewrite_checkpoint_without_item_evidence(dir: &Path) {
    let path = dir.join("state.json");
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    v["payload"]["archive"].as_object_mut().unwrap().remove("item_labels");
    let mut env: hyperreactor_kernel::checkpoint::CheckpointEnvelope = serde_json::from_value(v).unwrap();
    assert!(env.payload.archive.item_labels.is_none());
    env.checksum = hyperreactor_kernel::checkpoint::payload_checksum(&env.payload).unwrap();
    std::fs::write(&path, serde_json::to_string(&env).unwrap()).unwrap();
}
fn mixed(public: &str, secret: &str) -> Arc<CachePoint> {
    CachePoint::committed(vec![
        json!({"role":"system","content":"stable system"}),
        json!({"role":"user","content":public}),
        json!({"role":"user","content":secret}),
        json!({"role":"assistant","content":"tail"}),
    ], vec![hyperreactor_kernel::harness::schema()], Protocol::Functions).unwrap()
}
fn drive(host: &mut Host, transport: &ManualTransport, _low: hyperreactor_kernel::Handle, now: &mut u64) -> Option<Vec<serde_json::Value>> {
    let before = transport.streams();
    let _ = host.deliver(Event::ExternalChannel { channel: "low".to_owned() }, *now);
    for _ in 0..1500 {
        *now += 1_000; host.step(*now);
        if transport.streams() > before { break; }
        if host.rounds().is_empty() && host.llm_rounds().is_empty() { break; }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    if transport.streams() > before {
        let input = transport.requests().last().expect("request captured").input.clone();
        transport.complete(before);
        for _ in 0..1500 { *now += 1_000; host.step(*now); if host.rounds().is_empty() && host.llm_rounds().is_empty() { break; } std::thread::sleep(std::time::Duration::from_millis(1)); }
        Some(input)
    } else {
        assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "denied round must settle");
        None
    }
}
fn sql_text(res: Result<SqlText, hyperreactor_kernel::archive_host::Error>) -> String { format!("{res:?}") }
fn raw_revision(archive: &Path) -> i64 { let raw = rusqlite::Connection::open(archive).unwrap(); raw.query_row("SELECT revision FROM item_label_revision WHERE id=1", [], |r| r.get(0)).unwrap() }



#[test]
fn item_labels_audits_and_clean_projection_survive_checkpoint_restart_without_raw_model_read() {
    let dir = std::env::temp_dir().join(format!("hr-phase49-persist-{}", std::process::id()));let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let transport = Arc::new(ManualTransport::default());
    let (mut host, low) = boot(&dir, transport.clone());
    let hostp = Principal::host(); let low_label = host.trigger_label(low);
    let source = host.archive_mut().save(None, &mixed("PHASE49-PUBLIC-ITEM", "PHASE49-SECRET-CANARY")).unwrap();
    let audit = host.label_item(source, 2, ContentClass::SECURITY, ContentClass::NONE).unwrap();
    assert_eq!(audit.after, ContentClass::SECURITY);
    let proj = host.project_visible(source, ContentClass::NONE, "[PHASE49-PROJECTED]").unwrap();
    let low_who = host.archive().principal_for(low, Ring::System).unwrap();
    host.archive_mut().grant(&hostp, &low_label, Verb::Read, Scope::Node, proj, None).unwrap();
    let prefix = host.archive().prefix_for(&low_who, proj).unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(low, prefix, Some(proj)));
    assert!(host.archive().prefix_for(&low_who, source).is_err());
    let rev = host.checkpoint_now().unwrap();
    let cp_text = std::fs::read_to_string(dir.join("state.json")).unwrap();
    assert!(!cp_text.contains("item_content_labels") && !cp_text.contains("item_content_label_audit") && !cp_text.contains("PHASE49-SECRET-CANARY"), "checkpoint JSON is state/evidence, never raw label rows or content");
    let arch = dir.join("archive.sqlite");
    { let raw = rusqlite::Connection::open(&arch).unwrap(); let marker:i64=raw.query_row("SELECT item_labeled FROM checkpoints WHERE id=?",[source],|r|r.get(0)).unwrap(); assert_eq!(marker,1); let rows:i64=raw.query_row("SELECT count(*) FROM item_content_labels WHERE node=?",[source],|r|r.get(0)).unwrap(); assert_eq!(rows,4); }
    drop(host);
    // Durable archive DB itself retains labels/audit/marker; reopening checkpoint must not erase or rebuild them.
    let (mut host, low) = boot(&dir, transport.clone());
    let report = host.recovery_report().expect("recovered"); assert!(report.recovered); assert_eq!(report.revision, rev);
    assert_eq!(host.kernel().state(low).unwrap().status(), hyperreactor_kernel::contract::Status::Paused);
    {
        let conn = host.archive().open_connection().unwrap();
        assert_eq!(conn.node(source).unwrap().unwrap().content_classes, ContentClass::SECURITY);
        let labels = conn.item_content_labels(source).unwrap();
        assert_eq!(labels, vec![(0, ContentClass::NONE), (1, ContentClass::NONE), (2, ContentClass::SECURITY), (3, ContentClass::NONE)], "item rows survived restart");
        assert_eq!(conn.item_content_label_audit().unwrap().len(), 1, "item label audit survived restart");
        assert!(conn.item_content_label_audit().unwrap()[0].actor == "host" && conn.item_content_label_audit().unwrap()[0].after == ContentClass::SECURITY);
        assert_eq!(conn.item_content_labels(proj).unwrap().len(), 4);
        assert!(conn.content_label_audit().unwrap().iter().any(|a| a.kind == "projection" && a.node == proj), "node projection audit survived restart");
        { let raw = rusqlite::Connection::open(&arch).unwrap(); let (marker,classes):(i64,i64)=raw.query_row("SELECT item_labeled,content_classes FROM checkpoints WHERE id=?",[source],|r|Ok((r.get(0)?,r.get(1)?))).unwrap(); assert_eq!((marker,classes),(1,1)); }
    }
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    host.resume_recovered(low).unwrap();
    let mut now = NOW + 10_000;
    let input = drive(&mut host, &transport, low, &mut now).expect("low receives a real request after recovery");
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    let input_json = serde_json::to_string(&input).unwrap();
    assert!(input_json.contains("PHASE49-PUBLIC-ITEM") && input_json.contains("[PHASE49-PROJECTED]"), "low gets public projection after restart: {input_json}");
    assert!(!input_json.contains("PHASE49-SECRET-CANARY"), "low model request never contains raw secret after restart: {input_json}");
    let low_src_sql = sql_text(host.archive().sql_query(&RoundRef::trigger(low, Ring::System, 0), &format!("SELECT body FROM items WHERE cp={source} OR body LIKE '%PHASE49-SECRET%'"), &[]));
    assert!(!low_src_sql.contains("Rows {") && !low_src_sql.contains("PHASE49-SECRET-CANARY"), "low SQL on source remains denied/empty after restart: {low_src_sql}");
    let low_proj_sql = sql_text(host.archive().sql_query(&RoundRef::trigger(low, Ring::System, 0), &format!("SELECT body FROM items WHERE cp={proj}"), &[]));
    assert!(low_proj_sql.contains("PHASE49-PUBLIC-ITEM") && low_proj_sql.contains("[PHASE49-PROJECTED]") && !low_proj_sql.contains("PHASE49-SECRET-CANARY"), "low SQL on projection after restart: {low_proj_sql}");
    for hidden in ["item_content_labels", "item_content_label_audit", "content_label_audit"] {
        let h = sql_text(host.archive().sql_query(&RoundRef::trigger(low, Ring::System, 0), &format!("SELECT * FROM {hidden}"), &[]));
        assert!(!h.contains("Rows {") && !h.contains("actor") && !h.contains("content_classes"), "new label/audit table must stay hidden from model SQL after recovery: {hidden} {h}");
    }
    // Host-only post-recovery projection still works and source stays immutable.
    let proj2 = host.project_visible(source, ContentClass::NONE, "[PHASE49-PROJECTED-AFTER]").unwrap();
    let p2 = serde_json::to_string(&host.archive().prefix(proj2).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(p2.contains("[PHASE49-PROJECTED-AFTER]") && !p2.contains("PHASE49-SECRET-CANARY"));
    drop(host); let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_item_rows_after_checkpoint_restore_remain_node_protected_and_fail_closed() {
    let dir = std::env::temp_dir().join(format!("hr-phase49-missing-{}", std::process::id()));let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let transport = Arc::new(ManualTransport::default());
    let (mut host, low) = boot(&dir, transport.clone());
    let low_label = host.trigger_label(low);
    let source = host.archive_mut().save(None, &mixed("PHASE49-MISSING-PUBLIC", "PHASE49-MISSING-SECRET")).unwrap();
    host.label_item(source, 2, ContentClass::PRIVACY, ContentClass::NONE).unwrap();
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    host.archive_mut().grant(&Principal::host(), &low_label, Verb::Read, Scope::Node, source, None).unwrap();
    assert!(host.checkpoint_now().is_ok());
    let arch = dir.join("archive.sqlite"); drop(host);
    // Simulate checkpoint/restore source whose additive item rows were lost while marker/node bits remain.
    { let raw = rusqlite::Connection::open(&arch).unwrap(); let deleted=raw.execute("DELETE FROM item_content_labels WHERE node=?1",[source]).unwrap(); assert_eq!(deleted,4); let marker:i64=raw.query_row("SELECT item_labeled FROM checkpoints WHERE id=?",[source],|r|r.get(0)).unwrap(); assert_eq!(marker,1); let audits:i64=raw.query_row("SELECT count(*) FROM item_content_label_audit WHERE node=?",[source],|r|r.get(0)).unwrap(); assert_eq!(audits,1); }
    // New checkpoint carries item-label evidence: same-epoch missing rows are detected and restore refuses before mutation.
    let err = try_boot(&dir, transport.clone()).err().expect("new checkpoint must reject lost item-label rows");
    assert!(err.contains("archive item-label state at revision") || err.contains("archive item-label revision"), "explicit item-label evidence mismatch: {err}");
    { let raw = rusqlite::Connection::open(&arch).unwrap(); let (marker,classes):(i64,i64)=raw.query_row("SELECT item_labeled,content_classes FROM checkpoints WHERE id=?",[source],|r|Ok((r.get(0)?,r.get(1)?))).unwrap(); assert_eq!((marker,classes),(1,2),"rejected restore leaves durable marker/node union untouched"); }
    // Legacy checkpoint (pre-PHASE49 evidence field absent) remains readable; runtime item operations stay fail-closed.
    rewrite_checkpoint_without_item_evidence(&dir);
    let (mut host, low) = boot(&dir, transport.clone());
    let low_who = host.archive().principal_for(low, Ring::System).unwrap();
    assert!(host.archive().prefix_for(&low_who, source).is_err(), "low cannot read raw node after missing-row restore");
    let src_sql = sql_text(host.archive().sql_query(&RoundRef::trigger(low, Ring::System, 0), &format!("SELECT body FROM items WHERE cp={source} OR body LIKE '%PHASE49-MISSING-SECRET%'"), &[]));
    assert!(!src_sql.contains("Rows {") && !src_sql.contains("PHASE49-MISSING-SECRET"), "low SQL on marker/node protected source must be denied: {src_sql}");
    assert!(host.project_visible(source, ContentClass::NONE, "[MISSING]").is_err(), "project_visible fails closed on missing item rows");
    assert!(host.label_content(source, ContentClass::NONE, ContentClass::PRIVACY).is_err(), "label_content(remove) fails closed, never treats missing rows as public");
    { let raw = rusqlite::Connection::open(&arch).unwrap(); let (marker,classes):(i64,i64)=raw.query_row("SELECT item_labeled,content_classes FROM checkpoints WHERE id=?",[source],|r|Ok((r.get(0)?,r.get(1)?))).unwrap(); assert_eq!((marker,classes),(1,2),"failed remove/restore never lowers PRIVACY node union or clears marker"); let rows:i64=raw.query_row("SELECT count(*) FROM item_content_labels WHERE node=?",[source],|r|r.get(0)).unwrap(); assert_eq!(rows,0); let audits:i64=raw.query_row("SELECT count(*) FROM item_content_label_audit WHERE node=?",[source],|r|r.get(0)).unwrap(); assert_eq!(audits,1,"audit retained even when rows missing"); }
    host.resume_recovered(low).unwrap();
    let mut now = NOW + 10_000;
    let raw_prefix = host.archive().prefix(source).unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(low, raw_prefix, Some(source)));
    let before = transport.requests().len();
    assert!(drive(&mut host, &transport, low, &mut now).is_none(), "missing-row protected source sends no model request");
    assert_eq!(transport.requests().len(), before, "no transport request on failed authorization");
    drop(host); let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ordinary_no_item_label_checkpoint_recovers_old_behavior_and_tables_absent() {
    let dir = std::env::temp_dir().join(format!("hr-phase49-legacy-{}", std::process::id()));let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let transport = Arc::new(ManualTransport::default());
    let (mut host, _low) = boot(&dir, transport.clone());
    let rev = host.checkpoint_now().unwrap(); let cp_text = std::fs::read_to_string(dir.join("state.json")).unwrap();
    assert!(cp_text.contains("item_labels") && !cp_text.contains("item_content_labels") && !cp_text.contains("item_content_label_audit"));
    // Simulate a pre-PHASE49 checkpoint: no evidence field in JSON, checksum remains valid.
    rewrite_checkpoint_without_item_evidence(&dir);
    let old_text = std::fs::read_to_string(dir.join("state.json")).unwrap();
    assert!(!old_text.contains("\"item_labels\""));
    drop(host);
    let (mut host, low) = boot(&dir, transport.clone());
    assert_eq!(host.recovery_report().unwrap().revision, rev);
    let conn = host.archive().open_connection().unwrap();
    let arch = dir.join("archive.sqlite"); let marker_nodes:i64 = { let raw = rusqlite::Connection::open(&arch).unwrap(); raw.query_row("SELECT count(*) FROM checkpoints WHERE item_labeled != 0", [], |r| r.get(0)).unwrap() };
    assert_eq!(marker_nodes,0);
    assert_eq!(conn.item_content_label_audit().unwrap().len(),0);
    host.resume_recovered(low).unwrap();
    let mut now = NOW + 10_000;
    let input = drive(&mut host, &transport, low, &mut now).expect("ordinary unlabeled trigger still runs after recovery");
    let json = serde_json::to_string(&input).unwrap();
    assert!(json.contains("PHASE49 recovery input"), "old unlabeled request path remains compatible: {json}");
    assert!(!cp_text.contains("item_content_labels"));
    drop(host); let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn archive_item_label_rollback_to_lower_revision_is_refused_by_checkpoint_evidence() {
    let dir = std::env::temp_dir().join(format!("hr-phase49-rollback-{}", std::process::id()));let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let transport = Arc::new(ManualTransport::default());
    let (mut host, _low) = boot(&dir, transport.clone());
    let source = host.archive_mut().save(None, &mixed("PHASE49-ROLLBACK-PUBLIC", "PHASE49-ROLLBACK-SECRET")).unwrap();
    assert!(host.checkpoint_now().is_ok(), "initial unlabeled checkpoint establishes valid archive heads/evidence");
    drop(host);
    let arch = dir.join("archive.sqlite"); let backup = dir.join("archive-before-labels.sqlite");
    { let raw = rusqlite::Connection::open(&arch).unwrap(); raw.execute("VACUUM INTO ?1", [backup.to_string_lossy().as_ref()]).unwrap(); }
    let (mut host, _low) = boot(&dir, transport.clone());
    let audit = host.label_item(source, 2, ContentClass::PRIVACY, ContentClass::NONE).unwrap(); assert_eq!(audit.after, ContentClass::PRIVACY);
    let rev = host.checkpoint_now().unwrap(); assert!(rev > 0);
    let cp_text = std::fs::read_to_string(dir.join("state.json")).unwrap(); assert!(cp_text.contains("item_labels"));
    drop(host);
    for suffix in ["", "-wal", "-shm"] { let _ = std::fs::remove_file(format!("{}{suffix}", arch.display())); }
    std::fs::copy(&backup, &arch).unwrap();
    let err = try_boot(&dir, transport.clone()).err().expect("older archive epoch must be refused");
    assert!(err.contains("archive item-label revision") && err.contains("older than checkpoint evidence"), "anti-rollback diagnostic: {err}");
    { let raw = rusqlite::Connection::open(&arch).unwrap(); let marker:i64=raw.query_row("SELECT item_labeled FROM checkpoints WHERE id=?",[source],|r|r.get(0)).unwrap(); assert_eq!(marker,0); }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r1_checkpoint_then_legal_remove_add_and_same_union_changes_restart_as_newer_revision() {
    let dir = std::env::temp_dir().join(format!("hr-phase49-r1-revision-{}", std::process::id())); let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let transport = Arc::new(ManualTransport::default());
    let (mut host, low) = boot(&dir, transport.clone());
    let arch = dir.join("archive.sqlite");
    let hostp = Principal::host(); let low_label = host.trigger_label(low);
    let source = host.archive_mut().save(None, &mixed("PHASE49-R1-PUBLIC", "PHASE49-R1-SECRET-CANARY")).unwrap();
    host.archive_mut().grant(&hostp, &low_label, Verb::Read, Scope::Node, source, None).unwrap();
    let low_who = host.archive().principal_for(low, Ring::System).unwrap();
    assert!(host.archive().prefix_for(&low_who, source).is_ok(), "source starts public before explicit labels");
    let r0 = raw_revision(&arch);
    // Exact R1 sequence: add item PRIV -> item audit1 + node audit1; remove item PRIV -> item audit2, no node audit. Old max-epoch evidence stayed at 2.
    host.label_item(source, 2, ContentClass::PRIVACY, ContentClass::NONE).unwrap(); assert_eq!(raw_revision(&arch), r0 + 1);
    let node_audits_after_add = host.archive().open_connection().unwrap().content_label_audit().unwrap().len();
    host.label_item(source, 2, ContentClass::NONE, ContentClass::PRIVACY).unwrap(); assert_eq!(raw_revision(&arch), r0 + 2);
    assert_eq!(host.archive().open_connection().unwrap().content_label_audit().unwrap().len(), node_audits_after_add, "removing the item bit does not lower node union or add a node audit");
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    assert_eq!(host.archive().open_connection().unwrap().item_content_labels(source).unwrap()[2].1, ContentClass::NONE);
    assert!(host.archive().prefix_for(&low_who, source).is_err(), "node union PRIVACY still protects raw node after item removal");
    host.checkpoint_now().unwrap();
    let cp: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(cp["payload"]["archive"]["item_labels"]["revision"].as_u64(), Some((r0 + 2) as u64), "checkpoint records persistent revision2");
    drop(host);
    // Legal host label_content(remove PRIVACY) after checkpoint: node audit id2 does NOT exceed item max2 in old max rule, but persistent revision strictly +1.
    let (mut host, _low) = boot(&dir, transport.clone());
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    host.label_content(source, ContentClass::NONE, ContentClass::PRIVACY).unwrap();
    assert_eq!(raw_revision(&arch), r0 + 3, "label_content successful transaction bumps revision exactly once");
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::NONE);
    drop(host);
    let (mut host, low) = boot(&dir, transport.clone());
    let low_who = host.archive().principal_for(low, Ring::System).unwrap();
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::NONE);
    assert!(host.archive().open_connection().unwrap().load_for(&low_who, source).is_ok(), "explicit post-checkpoint host removal is preserved so low read follows new union");
    host.label_content(source, ContentClass::PRIVACY, ContentClass::NONE).unwrap(); assert_eq!(raw_revision(&arch), r0 + 4);
    assert!(host.archive().prefix_for(&low_who, source).is_err());
    drop(host);
    let (mut host, _low) = boot(&dir, transport.clone());
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    let node_audits_before = host.archive().open_connection().unwrap().content_label_audit().unwrap().len();
    host.label_item(source, 2, ContentClass::PRIVACY, ContentClass::NONE).unwrap(); assert_eq!(raw_revision(&arch), r0 + 5);
    assert_eq!(host.archive().open_connection().unwrap().content_label_audit().unwrap().len(), node_audits_before, "adding an already-union item bit creates no node audit");
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    drop(host);
    let (mut host, _low) = boot(&dir, transport.clone());
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    assert_eq!(host.archive().open_connection().unwrap().item_content_labels(source).unwrap()[2].1, ContentClass::PRIVACY, "post-checkpoint item label retained across restart");
    host.label_item(source, 2, ContentClass::NONE, ContentClass::PRIVACY).unwrap(); assert_eq!(raw_revision(&arch), r0 + 6);
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    drop(host);
    let (mut host, _low) = boot(&dir, transport.clone());
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    assert_eq!(host.archive().open_connection().unwrap().item_content_labels(source).unwrap()[2].1, ContentClass::NONE);
    let low_who = host.archive().principal_for(low, Ring::System).unwrap();
    assert!(host.archive().prefix_for(&low_who, source).is_err());
    host.label_content(source, ContentClass::NONE, ContentClass::PRIVACY).unwrap(); assert_eq!(raw_revision(&arch), r0 + 7);
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::NONE);
    drop(host);
    let (mut host, low) = boot(&dir, transport.clone());
    let low_who = host.archive().principal_for(low, Ring::System).unwrap();
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::NONE);
    assert_eq!(raw_revision(&arch), r0 + 7, "restart itself never bumps metadata revision");
    assert!(host.archive().prefix_for(&low_who, source).is_ok(), "latest explicit NONE union preserved after repeated newer-revision recovery");
    assert_eq!(host.archive().prefix_for(&low_who, source).unwrap().items().count(), 4);
    drop(host); let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migrated_batch116_archive_without_revision_table_starts_at_zero_and_keeps_labels() {
    let path = std::env::temp_dir().join(format!("hr-phase49-r1-migrate-{}.sqlite", std::process::id())); let _ = std::fs::remove_file(&path);
    let host = Principal::host();
    let node = {
        let mut db = Archive::open(&path).unwrap();
        let node = db.save(&mixed("PHASE49-MIGRATE-PUBLIC", "PHASE49-MIGRATE-SECRET")).unwrap();
        db.label_item(&host, node, 2, ContentClass::PRIVACY, ContentClass::NONE).unwrap();
        assert_eq!(db.item_content_labels(node).unwrap()[2].1, ContentClass::PRIVACY);
        assert_eq!(db.item_content_label_audit().unwrap().len(), 1);
        node
    };
    // Simulate a Batch116 archive created before item_label_revision existed; its label rows/audits/node bits remain.
    { let raw = rusqlite::Connection::open(&path).unwrap(); raw.execute_batch("DROP TABLE item_label_revision;").unwrap(); }
    let mut db = Archive::open(&path).unwrap();
    { let raw = rusqlite::Connection::open(&path).unwrap(); let revision:i64=raw.query_row("SELECT revision FROM item_label_revision WHERE id=1",[],|r|r.get(0)).unwrap(); assert_eq!(revision,0,"migration initializes the single revision row at zero"); }
    assert_eq!(db.node(node).unwrap().unwrap().content_classes, ContentClass::PRIVACY, "migration keeps existing node union");
    assert_eq!(db.item_content_labels(node).unwrap()[2].1, ContentClass::PRIVACY, "migration keeps existing item labels");
    assert_eq!(db.item_content_label_audit().unwrap().len(), 1, "migration keeps existing item audit");
    let ev0 = db.item_label_evidence().unwrap();
    assert_eq!((ev0.revision, ev0.item_rows, ev0.labeled_nodes), (0, 4, 1)); assert!(!ev0.digest.is_empty());
    // First post-migration metadata transaction bumps the single revision to1 and leaves original audit/rows intact.
    db.label_item(&host, node, 2, ContentClass::NONE, ContentClass::PRIVACY).unwrap();
    let ev1 = db.item_label_evidence().unwrap(); assert_eq!((ev1.revision, ev1.labeled_nodes, ev1.item_rows), (1, 1, 4));
    assert_eq!(db.item_content_label_audit().unwrap().len(), 2); assert_eq!(db.node(node).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    drop(db); let _ = std::fs::remove_file(&path);
}
