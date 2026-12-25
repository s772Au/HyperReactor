#![cfg(feature = "sqlite")]
//! PHASE48 item-level mixed-content privacy first slice: explicit host-only
//! per-item class labels, node-union lower bound, conservative edit propagation,
//! host-only public projection, SQL/RLIKE/anchoring/revocation and rollback.
use hyperreactor_kernel::{
    Handle, Ring,
    archive_host::{Error as ArchiveError, RoundRef},
    history::{Archive, ContentClass, Error as HistoryError, Op, Principal, Scope, Verb},
    host::{Host, HostDeps, ManualClock, config::HostConfig, testing::{RecordingDevice, RecordingOutput}},
    inference::Protocol, prompt::CachePoint,
    security::{Mode, Policy, Rule},
    sql_source::SqlText,
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::Event,
};
use serde_json::{Value, json};
use std::{path::{Path, PathBuf}, sync::{Arc, Mutex}, time::{SystemTime, UNIX_EPOCH}};
const NOW: u64 = 10_000_000;
const FAR: u64 = 9_000_000_000_000_000;
fn temp(tag: &str) -> PathBuf { std::env::temp_dir().join(format!("hyperreact-item-privacy-{tag}-{}-{}.sqlite", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos())) }
fn cleanup(path: &Path) { for suffix in ["", "-wal", "-shm"] { let _ = std::fs::remove_file(format!("{}{suffix}", path.display())); } let _ = std::fs::remove_file(format!("{}.revocations", path.display())); }
fn mixed_point(public: &str, secret: &str) -> Arc<CachePoint> {
    CachePoint::committed(vec![
        json!({"role":"system","content":"stable system"}),
        json!({"role":"user","content":public}),
        json!({"role":"user","content":secret}),
        json!({"role":"assistant","content":"tail-public"}),
    ], vec![hyperreactor_kernel::harness::schema()], Protocol::Functions).unwrap()
}

#[test]
fn item_labels_public_projection_edits_sql_revocation_and_rollback() {
    let path = temp("mixed"); cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let low = Principal::new("low-item", Ring::Reactor, 0).unwrap();
    let high = Principal::new("high-item", Ring::Reactor, 0).unwrap().with_allowed_classes(ContentClass::SECURITY);
    let node = db.save(&mixed_point("PUBLIC-ITEM-ALPHA", "CANARY-MIXED-ITEM-OMEGA")).unwrap();
    db.grant(&host, "low-item", Verb::Read, Scope::Node, node, None).unwrap();
    db.grant(&host, "high-item", Verb::Read, Scope::Node, node, None).unwrap();
    // Opt-in: an untouched node is exactly the old public node for low.
    assert!(db.load_for(&low, node).is_ok());
    let digest0 = db.digest().unwrap();
    assert!(matches!(db.label_item(&low, node, 2, ContentClass::SECURITY, ContentClass::NONE), Err(HistoryError::Protected)));
    assert_eq!(db.digest().unwrap(), digest0, "denied item label changes nothing");
    let audit = db.label_item(&host, node, 2, ContentClass::SECURITY, ContentClass::NONE).unwrap();
    assert_eq!((audit.node, audit.pos, audit.before, audit.added, audit.after), (node, 2, ContentClass::NONE, ContentClass::SECURITY, ContentClass::SECURITY));
    assert_eq!(db.item_content_label_audit().unwrap().len(), 1);
    assert_eq!(db.node(node).unwrap().unwrap().content_classes, ContentClass::SECURITY, "item label raises node union");
    assert_eq!(db.item_content_labels(node).unwrap(), vec![(0, ContentClass::NONE), (1, ContentClass::NONE), (2, ContentClass::SECURITY), (3, ContentClass::NONE)]);
    assert!(!db.may_read(&low, node).unwrap());
    assert!(matches!(db.load_for(&low, node), Err(HistoryError::Denied)));
    assert!(db.load_for(&high, node).is_ok());
    // SQL / RLIKE / hidden tables cannot bypass the node union.
    let low_rlike = db.select_as(&low, "SELECT body FROM items WHERE body RLIKE '.*'", &[]);
    assert!(low_rlike.as_ref().is_ok_and(|rows| rows.is_empty()) || low_rlike.as_ref().is_err(), "low RLIKE probe returned rows: {low_rlike:?}");
    let low_sql = db.select_as(&low, "SELECT body FROM items WHERE body LIKE '%CANARY-MIXED%'", &[]);
    assert!(low_sql.as_ref().is_ok_and(|rows| rows.is_empty()), "low SQL leaked: {low_sql:?}");
    let low_all = db.select_as(&low, "SELECT body FROM items WHERE body LIKE '%'", &[]);
    assert!(low_all.as_ref().is_ok_and(|rows| rows.is_empty()), "low SQL wildcard leaked: {low_all:?}");
    let high_sql = db.select_as(&high, "SELECT body FROM items WHERE body LIKE '%CANARY-MIXED%'", &[]).unwrap();
    assert!(high_sql.iter().flatten().any(|v| v.as_str().is_some_and(|s| s.contains("CANARY-MIXED-ITEM-OMEGA"))));
    for hidden in ["item_content_labels", "item_content_label_audit", "content_label_audit"] {
        let res = db.select_as(&high, &format!("SELECT * FROM {hidden}"), &[]);
        assert!(res.as_ref().is_err() || res.as_ref().is_ok_and(|rows| rows.is_empty()), "hidden table exposed: {hidden} {res:?}");
    }
    // Host node relabel cannot lower below a still-sensitive item label.
    db.label_content(&host, node, ContentClass::NONE, ContentClass::SECURITY).unwrap();
    assert_eq!(db.node(node).unwrap().unwrap().content_classes, ContentClass::SECURITY);
    // Explicit host-only visible projection: public item + marker, no secret.
    let before_source = serde_json::to_string(&db.load(node).unwrap().items().collect::<Vec<_>>()).unwrap();
    let proj = db.project_visible(&host, node, ContentClass::NONE, "[REDACTED-ITEM]").unwrap();
    let pinfo = db.node(proj).unwrap().unwrap();
    assert_eq!((pinfo.parent, pinfo.edited_from, pinfo.content_classes, pinfo.clearance), (None, Some(node), ContentClass::NONE, 0));
    let pjson = serde_json::to_string(&db.load(proj).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(pjson.contains("PUBLIC-ITEM-ALPHA") && pjson.contains("[REDACTED-ITEM]"));
    assert!(!pjson.contains("CANARY-MIXED-ITEM-OMEGA"), "projection leaked secret item: {pjson}");
    assert_eq!(serde_json::to_string(&db.load(node).unwrap().items().collect::<Vec<_>>()).unwrap(), before_source, "source bytes immutable");
    assert_eq!(db.node(node).unwrap().unwrap().content_classes, ContentClass::SECURITY, "source label immutable");
    assert_eq!(db.item_content_labels(proj).unwrap().iter().map(|(_, c)| c.bits()).collect::<Vec<_>>(), vec![0, 0, 0, 0]);
    // Low reads/SQLs only the projection after explicit grant; source stays denied.
    db.grant(&host, "low-item", Verb::Read, Scope::Node, proj, None).unwrap();
    let low_json = serde_json::to_string(&db.load_for(&low, proj).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(low_json.contains("PUBLIC-ITEM-ALPHA") && !low_json.contains("CANARY-MIXED-ITEM-OMEGA"));
    assert!(matches!(db.load_for(&low, node), Err(HistoryError::Denied)));
    let low_proj_sql = serde_json::to_string(&db.select_as(&low, &format!("SELECT body FROM items WHERE cp={proj}"), &[]).unwrap()).unwrap();
    assert!(!low_proj_sql.contains("CANARY-MIXED-ITEM-OMEGA"), "low SQL on projection leaked: {low_proj_sql}");
    // Revocation immediately denies read and SQL of the projection.
    let gid = db.grants_of("low-item").unwrap().into_iter().find(|g| g.verb == Verb::Read && g.scope == Scope::Node && g.node == proj).unwrap().id;
    assert!(db.revoke_grant(&host, gid).unwrap());
    assert!(matches!(db.load_for(&low, proj), Err(HistoryError::Denied)));
    let revoked_sql = db.select_as(&low, "SELECT body FROM items", &[]);
    assert!(revoked_sql.as_ref().is_ok_and(|rows| rows.is_empty()), "revoked low SQL returns nothing: {revoked_sql:?}");
    // Edit inherits labels through splice; replacement inherits the consumed item union.
    let edited = db.edit(node, &[Op::Keep(1), Op::Edit(1, "[SAFE-REWRITE]".into()), Op::Keep(2)]).unwrap();
    let einfo = db.node(edited).unwrap().unwrap();
    assert_eq!((einfo.content_classes, einfo.parent), (ContentClass::SECURITY, None), "edit cannot wash node union");
    assert_eq!(db.item_content_labels(edited).unwrap().into_iter().filter(|(_, c)| *c != ContentClass::NONE).collect::<Vec<_>>(), vec![(2, ContentClass::SECURITY)], "item labels track kept sensitive position");
    let edited_json = serde_json::to_string(&db.load(edited).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(edited_json.contains("[SAFE-REWRITE]") && edited_json.contains("CANARY-MIXED-ITEM-OMEGA"));
    assert_eq!(serde_json::to_string(&db.load(node).unwrap().items().collect::<Vec<_>>()).unwrap(), before_source);
    assert!(matches!(db.project_visible(&high, edited, ContentClass::NONE, "[X]"), Err(HistoryError::Protected)), "non-host cannot create low projection");
    let proj_edited = db.project_visible(&host, edited, ContentClass::NONE, "[REDACTED-ITEM-2]").unwrap();
    let pe_json = serde_json::to_string(&db.load(proj_edited).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(pe_json.contains("[SAFE-REWRITE]") && pe_json.contains("[REDACTED-ITEM-2]") && !pe_json.contains("CANARY-MIXED-ITEM-OMEGA"));
    assert_eq!(db.node(proj_edited).unwrap().unwrap().content_classes, ContentClass::NONE);
    // Delete/compaction-style edit: removing the sensitive item still cannot lower the node union.
    let deleted = db.edit(edited, &[Op::Keep(2), Op::Delete(1), Op::Keep(1)]).unwrap();
    let dinfo = db.node(deleted).unwrap().unwrap();
    assert_eq!(dinfo.content_classes, ContentClass::SECURITY, "deleting the sensitive item cannot auto-wash node union");
    let djson = serde_json::to_string(&db.load(deleted).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(!djson.contains("CANARY-MIXED-ITEM-OMEGA") && djson.contains("[SAFE-REWRITE]"));
    assert_eq!(db.item_content_labels(deleted).unwrap().len(), 3);
    assert!(db.project_visible(&host, deleted, ContentClass::NONE, "[REDACTED-DELETED-VIEW]").is_err(), "node union not covered by item rows must fail closed before explicit relabel");
    db.label_content(&host, deleted, ContentClass::NONE, ContentClass::SECURITY).unwrap();
    assert_eq!(db.node(deleted).unwrap().unwrap().content_classes, ContentClass::NONE, "host explicit relabel lowers after sensitive item was deleted");
    let proj_deleted = db.project_visible(&host, deleted, ContentClass::NONE, "[REDACTED-DELETED-VIEW]").unwrap();
    assert_eq!(db.node(proj_deleted).unwrap().unwrap().content_classes, ContentClass::NONE);
    let pjd = serde_json::to_string(&db.load(proj_deleted).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(pjd.contains("[SAFE-REWRITE]") && !pjd.contains("CANARY-MIXED-ITEM-OMEGA"), "deleted view projection contains only remaining public items: {pjd}");
    // Unlabeled views fail closed instead of copying all items as public.
    let unlabeled = db.save(&mixed_point("PUBLIC-UNLABELED", "UNLABELED-SECRET-NEVER-PUBLIC")).unwrap();
    assert!(db.project_visible(&host, unlabeled, ContentClass::NONE, "[NO]").is_err(), "unlabeled mixed node cannot be auto-projected");
    let unlabeled_json = serde_json::to_string(&db.load(unlabeled).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(unlabeled_json.contains("UNLABELED-SECRET-NEVER-PUBLIC") && db.node(unlabeled).unwrap().unwrap().content_classes == ContentClass::NONE);
    // Leaf-only labeling: after edit/projection descendants exist, stale view relabel is refused.
    let digest_stale = db.digest().unwrap();
    assert!(db.label_item(&host, node, 1, ContentClass::PRIVACY, ContentClass::NONE).is_err(), "stale ancestor view must not be retroactively item-labeled");
    assert_eq!(db.digest().unwrap(), digest_stale);
    // Rollback simulation: additive label table rows are lost while node union + marker remain.
    drop(db);
    { let raw = rusqlite::Connection::open(&path).unwrap(); raw.execute("DELETE FROM item_content_labels", []).unwrap(); }
    let mut db = Archive::open(&path).unwrap();
    assert_eq!(db.node(node).unwrap().unwrap().content_classes, ContentClass::SECURITY, "old/rollback keeps node-level protection");
    assert!(db.load_for(&low, node).is_err(), "rollback never makes the mixed node public");
    let fail = db.project_visible(&host, node, ContentClass::NONE, "[ROLLBACK]");
    assert!(fail.is_err(), "missing item-label rows after rollback fail closed: {fail:?}");
    drop(db); cleanup(&path);
}

#[test]
fn review_regression_c1_first_init_inherits_node_bits_and_c2_missing_rows_remove_fails_closed() {
    let path = temp("c1-c2-regression"); cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    // C1 reviewer scenario: node is already SECURITY via host label_content, no item rows yet.
    let node = db.save(&mixed_point("PUBLIC-C1-ITEM", "C1-EXISTING-SECRET-ITEM")).unwrap();
    db.label_content(&host, node, ContentClass::SECURITY, ContentClass::NONE).unwrap();
    assert_eq!(db.node(node).unwrap().unwrap().content_classes, ContentClass::SECURITY);
    assert_eq!(db.item_content_labels(node).unwrap(), Vec::new(), "host node label alone has no item rows");
    let audit = db.label_item(&host, node, 3, ContentClass::PRIVACY, ContentClass::NONE).unwrap();
    let sec_priv = ContentClass::SECURITY | ContentClass::PRIVACY;
    assert_eq!((audit.before, audit.added, audit.removed, audit.after), (ContentClass::SECURITY, ContentClass::PRIVACY, ContentClass::NONE, sec_priv));
    assert_eq!(db.node(node).unwrap().unwrap().content_classes, sec_priv);
    let labels = db.item_content_labels(node).unwrap();
    assert_eq!(labels.len(), 4);
    assert!(labels.iter().enumerate().all(|(i, (pos, c))| *pos == i && c.contains(ContentClass::SECURITY)), "all positions inherit pre-existing node SECURITY: {labels:?}");
    assert_eq!(labels[3].1, sec_priv);
    let blocked = db.project_visible(&host, node, ContentClass::NONE, "[C1-REDACT]");
    assert!(matches!(blocked, Err(HistoryError::Protected)), "inherited SECURITY on protected system item refuses projection rather than leaking any raw item: {blocked:?}");
    assert!(serde_json::to_string(&db.load(node).unwrap().items().collect::<Vec<_>>()).unwrap().contains("C1-EXISTING-SECRET-ITEM"));
    // Without a protected system item, every ordinary item is redacted because all rows inherited SECURITY.
    let plain = CachePoint::committed(vec![
        json!({"role":"user","content":"PUBLIC-C1-NOSYS"}),
        json!({"role":"user","content":"C1-NOSYS-EXISTING-SECRET"}),
        json!({"role":"assistant","content":"tail"}),
    ], vec![hyperreactor_kernel::harness::schema()], Protocol::Functions).unwrap();
    let nosys = db.save(&plain).unwrap();
    db.label_content(&host, nosys, ContentClass::SECURITY, ContentClass::NONE).unwrap();
    db.label_item(&host, nosys, 2, ContentClass::PRIVACY, ContentClass::NONE).unwrap();
    let p = db.project_visible(&host, nosys, ContentClass::NONE, "[C1-REDACT]").unwrap();
    let pjson = serde_json::to_string(&db.load(p).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(!pjson.contains("C1-NOSYS-EXISTING-SECRET") && !pjson.contains("PUBLIC-C1-NOSYS"), "C1 fail-open leaked raw protected items: {pjson}");
    assert!(pjson.contains("[C1-REDACT]"));
    assert_eq!(db.node(p).unwrap().unwrap().content_classes, ContentClass::NONE);
    assert!(serde_json::to_string(&db.load(nosys).unwrap().items().collect::<Vec<_>>()).unwrap().contains("C1-NOSYS-EXISTING-SECRET"));
    // Coverage guard: rows exist but do not cover a node protection bit added later -> project_visible fails closed.
    let node2 = db.save(&mixed_point("PUBLIC-COVER-ITEM", "COVER-SECRET-ITEM")).unwrap();
    db.label_item(&host, node2, 2, ContentClass::PRIVACY, ContentClass::NONE).unwrap();
    db.label_content(&host, node2, ContentClass::SECURITY, ContentClass::NONE).unwrap();
    assert_eq!(db.node(node2).unwrap().unwrap().content_classes, ContentClass::SECURITY | ContentClass::PRIVACY);
    let covered = db.item_content_labels(node2).unwrap();
    assert_eq!(covered.iter().filter(|(_, c)| c.contains(ContentClass::SECURITY)).count(), 0, "SECURITY was added only at node level after item rows");
    let likely_leak = db.project_visible(&host, node2, ContentClass::NONE, "[COVER-REDACT]");
    assert!(matches!(likely_leak, Err(HistoryError::Invalid)), "uncovered node protection bits must fail closed: {likely_leak:?}");
    assert!(serde_json::to_string(&db.load(node2).unwrap().items().collect::<Vec<_>>()).unwrap().contains("COVER-SECRET-ITEM"));
    // C2 reviewer scenario: marker=1 with missing rows must make label_content(remove) Err(Invalid), not lower public.
    let node3 = db.save(&mixed_point("PUBLIC-C2-ITEM", "C2-SECRET-ITEM")).unwrap();
    db.label_item(&host, node3, 2, ContentClass::PRIVACY, ContentClass::NONE).unwrap();
    assert_eq!(db.node(node3).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    { let raw = rusqlite::Connection::open(&path).unwrap(); raw.execute("DELETE FROM item_content_labels WHERE node=?1", [node3]).unwrap(); }
    let digest_before = db.digest().unwrap();
    let remove = db.label_content(&host, node3, ContentClass::NONE, ContentClass::PRIVACY);
    assert!(matches!(remove, Err(HistoryError::Invalid)), "marker1 missing rows must refuse label_content removal: {remove:?}");
    assert_eq!(db.node(node3).unwrap().unwrap().content_classes, ContentClass::PRIVACY, "failed remove must not downgrade node to public");
    assert_eq!(db.digest().unwrap(), digest_before, "failed remove leaves digest unchanged");
    assert!(matches!(db.project_visible(&host, node3, ContentClass::NONE, "[C2]"), Err(HistoryError::Invalid)));
    drop(db); cleanup(&path);
}

#[test]
fn item_label_legacy_database_migrates_zero_and_keeps_old_behavior() {
    let path = temp("legacy-item"); cleanup(&path);
    {
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE archive(key BLOB NOT NULL); INSERT INTO archive SELECT randomblob(16);
             CREATE TABLE payloads(id INTEGER PRIMARY KEY,bucket INTEGER NOT NULL,body TEXT NOT NULL);
             CREATE TABLE checkpoints(id INTEGER PRIMARY KEY,parent INTEGER REFERENCES checkpoints,edited_from INTEGER REFERENCES checkpoints,catalog INTEGER NOT NULL REFERENCES payloads,run TEXT,trigger_id TEXT,turn_no INTEGER,ring INTEGER,created INTEGER NOT NULL DEFAULT(unixepoch()),CHECK(parent IS NULL OR edited_from IS NULL));
             CREATE TABLE segments(cp INTEGER REFERENCES checkpoints,pos INTEGER,payload INTEGER NOT NULL REFERENCES payloads,PRIMARY KEY(cp,pos)) WITHOUT ROWID;
             CREATE VIEW items AS SELECT cp,pos,body FROM segments JOIN payloads ON payloads.id=segments.payload;
             INSERT INTO payloads(id,bucket,body) VALUES(1,0,'[\"functions\",[]]'),(2,0,'{\"role\":\"user\",\"content\":\"legacy-item\"}');
             INSERT INTO checkpoints(id,catalog,run,trigger_id,turn_no,ring) VALUES(1,1,'old','T9',7,1);
             INSERT INTO segments VALUES(1,0,2);").unwrap();
    }
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    assert_eq!(db.item_content_labels(1).unwrap(), Vec::new(), "legacy view has no explicit item labels");
    let who = Principal::new("T9", Ring::Supervisor, 0).unwrap();
    db.grant(&host, "T9", Verb::Read, Scope::Node, 1, None).unwrap();
    assert!(db.load_for(&who, 1).is_ok(), "unlabelled legacy view keeps existing readable behavior");
    let audit = db.label_item(&host, 1, 0, ContentClass::PRIVACY, ContentClass::NONE).unwrap();
    assert_eq!(audit.after, ContentClass::PRIVACY);
    assert_eq!(db.node(1).unwrap().unwrap().content_classes, ContentClass::PRIVACY);
    assert!(!db.may_read(&who, 1).unwrap());
    let proj = db.project_visible(&host, 1, ContentClass::NONE, "[LEGACY-REDACT]").unwrap();
    let pjson = serde_json::to_string(&db.load(proj).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(pjson.contains("[LEGACY-REDACT]") && !pjson.contains("legacy-item"));
    drop(db); cleanup(&path);
}

// ---------------------------------------------------------------------------
// Formal HostConfig actual-request path.
// ---------------------------------------------------------------------------
fn open_policy() -> Policy { let mut p = Policy::default(); for r in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] { p.set(r, Mode::Off); } p }
fn parse_doc(mut doc: Value) -> HostConfig { if doc.get("device").is_none() { doc["device"] = json!({"url":"page.html"}); } HostConfig::from_json_str(&doc.to_string()).expect("config parses") }
fn model_section() -> Value { json!({"kind":"script","path":"unused.json","model":"scripted","provider":"scripted"}) }
fn external_trigger(channel: &str) -> Value { json!({"source":{"kind":"external","external":{"channel":channel}},"target":{"kind":"llm"},"inference":{"protocol":"functions","effort":"none"},"input":{"blocks":[{"kind":"text","text":"look"}],"tools":{"core":true,"tail":[]}},"schedule":{"max_inflight":8},"limits":{"max_fires":10000,"expires_at_us":FAR,"budget":{"rpm_class":"shared"}},"lifecycle":{"renew_mode":"auto"},"ring":"system","clearance":0,"content_classes":[]}) }
#[derive(Clone, Default)]
struct ManualTransport { sinks: Arc<Mutex<Vec<EventSink>>>, requests: Arc<Mutex<Vec<ModelRequest>>> }
impl ModelTransport for ManualTransport { fn stream_into(&self, request: ModelRequest, _cancel: CancelToken, sink: EventSink) { self.requests.lock().unwrap().push(request); self.sinks.lock().unwrap().push(sink); } }
impl ManualTransport {
    fn streams(&self) -> usize { self.sinks.lock().unwrap().len() }
    fn requests(&self) -> Vec<ModelRequest> { self.requests.lock().unwrap().clone() }
    fn complete(&self, index: usize) { let sink = self.sinks.lock().unwrap().get(index).cloned().expect("stream"); let _ = sink.send(TransportEvent::Completed { usage: None }); }
}
fn boot_planned(doc: Value, transport: Arc<dyn ModelTransport + Send + Sync>) -> (Host, Vec<Handle>) {
    let mut config = parse_doc(doc); config.security.policy = open_policy();
    let planned = config.resolve(NOW).expect("resolves").triggers;
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default())); deps.model = Some(transport); deps.clock = Arc::new(ManualClock::new(NOW)); deps.output = Arc::new(RecordingOutput::new());
    let mut host = Host::new(config, deps); let mut handles = Vec::new();
    for t in &planned { handles.push(host.register_planned(t, NOW).unwrap()); }
    host.step(NOW); (host, handles)
}
fn grant_all(host: &mut Host, who: Handle, target: Handle) { for v in ["read","write","new","copy","reincarnate","pause","resume","stop","delete"] { host.harness_mut().allow(who, target, v).unwrap(); host.harness_mut().allow(who, target, &format!("@@{v}")).unwrap(); } }
fn run_tg(host: &mut Host, actor: Handle, channel: &str, line: &str, now: u64) -> Result<Value, String> {
    let mut turn = host.harness_mut().kernel_mut().trigger(actor, Event::ExternalChannel { channel: channel.to_owned() }, now, || true).ok_or_else(|| "trigger refused".to_owned())?;
    let out = host.harness_mut().tg(&mut turn, line, now).map_err(|e| format!("{e:?}"));
    let k = host.harness_mut().kernel_mut();
    if let Ok(s) = k.open_stream(turn, now) { let _ = k.close_stream(s, now); if let Ok(Some(mut t)) = k.collect_stream(s, &mut hyperreactor_kernel::timing::Window::new(1)) { k.commit_branch(&mut t, vec![json!({"role":"assistant","content":"done"})]); k.fail(t); } }
    out
}
fn deliver_and_capture(host: &mut Host, transport: &ManualTransport, channel: &str, now: &mut u64) -> Option<Vec<Value>> {
    let before = transport.requests().len(); let streams = transport.streams();
    let _ = host.deliver(Event::ExternalChannel { channel: channel.to_owned() }, *now);
    for _ in 0..600 { *now += 1; host.step(*now); if transport.streams() > streams || (host.rounds().is_empty() && transport.requests().len() == before) { break; } }
    if transport.streams() > streams {
        let input = transport.requests().last().expect("captured request").input.clone(); transport.complete(streams);
        for _ in 0..1200 { *now += 1; host.step(*now); if host.rounds().is_empty() && host.llm_rounds().is_empty() { break; } std::thread::sleep(std::time::Duration::from_micros(20)); }
        Some(input)
    } else { assert!(host.rounds().is_empty()); None }
}

#[test]
fn formal_item_visible_projection_is_the_only_low_model_request_and_revokes_immediately() {
    let doc = json!({"model":model_section(),"kernel":{"slots":8},"tools":{"enabled":false},"triggers":[external_trigger("low")]});
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot_planned(doc, transport.clone());
    let low = handles[0]; let low_label = host.trigger_label(low); let hostp = Principal::host();
    let source = host.archive_mut().save(None, &mixed_point("PUBLIC-HOST-ITEM", "CANARY-HOST-ITEM-SECRET")).unwrap();
    let audit = host.label_item(source, 2, ContentClass::SECURITY, ContentClass::NONE).unwrap();
    assert_eq!(audit.after, ContentClass::SECURITY);
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, ContentClass::SECURITY);
    assert!(host.bus().snapshot(0).iter().any(|e| e.kind == hyperreactor_kernel::obs::EventKind::Other("content.item.labels.changed".to_owned())));
    let unlabeled = host.archive_mut().save(None, &mixed_point("PUBLIC-UNLABELED", "UNLABELED-HOST-SECRET")).unwrap();
    assert!(host.project_visible(unlabeled, ContentClass::NONE, "[NO]").is_err(), "unlabeled node never auto-projectable");
    let proj = host.project_visible(source, ContentClass::NONE, "[HOST-REDACT-ITEM]").unwrap();
    let pinfo = host.archive().node(proj).unwrap().unwrap();
    assert_eq!((pinfo.content_classes, pinfo.clearance), (ContentClass::NONE, 0));
    let low_who = host.archive().principal_for(low, Ring::System).unwrap();
    host.archive_mut().grant(&hostp, &low_label, Verb::Read, Scope::Node, proj, None).unwrap();
    assert!(host.archive().prefix_for(&low_who, proj).is_ok());
    assert!(matches!(host.archive().prefix_for(&low_who, source), Err(ArchiveError::NotAuthorized)));
    let src_sql = host.archive().sql_query(&RoundRef::trigger(low, Ring::System, source), &format!("SELECT body FROM items WHERE cp={source} OR body LIKE '%CANARY-HOST%'"), &[]);
    assert!(!matches!(src_sql, Ok(SqlText::Rows { .. })), "low SQL on source has no rows: {src_sql:?}");
    let proj_sql = format!("{:?}", host.archive().sql_query(&RoundRef::trigger(low, Ring::System, proj), &format!("SELECT body FROM items WHERE cp={proj}"), &[]));
    assert!(proj_sql.contains("PUBLIC-HOST-ITEM") && proj_sql.contains("[HOST-REDACT-ITEM]") && !proj_sql.contains("CANARY-HOST-ITEM-SECRET"), "low SQL sees only projection: {proj_sql}");
    let prefix = host.archive().prefix_for(&low_who, proj).unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(low, prefix, Some(proj)));
    let mut now = NOW + 300;
    let input = deliver_and_capture(&mut host, &transport, "low", &mut now).expect("low receives actual projected request");
    let input_json = serde_json::to_string(&input).unwrap();
    assert!(input_json.contains("PUBLIC-HOST-ITEM") && input_json.contains("[HOST-REDACT-ITEM]"));
    assert!(!input_json.contains("CANARY-HOST-ITEM-SECRET"), "low actual request never contains sensitive item");
    assert!(serde_json::to_string(&host.archive().prefix(source).unwrap().items().collect::<Vec<_>>()).unwrap().contains("CANARY-HOST-ITEM-SECRET"), "source intact for host audit");
    grant_all(&mut host, low, low);
    let child_patch = json!({"source":{"kind":"external","external":{"channel":"bad-item-child"}},"input":{"blocks":[{"kind":"text","text":"bad"}]}}).to_string();
    let denied = run_tg(&mut host, low, "low", &format!("new C{source} {child_patch}"), now + 5000);
    assert_eq!(denied, Err("Denied".to_owned()), "low anchor on mixed source denied");
    let gids: Vec<i64> = host.harness_mut().archive_mut().unwrap().grants_of(&low_label).unwrap().into_iter().filter(|g| g.verb == Verb::Read).map(|g| g.id).collect();
    assert!(!gids.is_empty());
    for gid in gids { assert!(host.harness_mut().archive_mut().unwrap().revoke_grant(&hostp, gid).unwrap()); }
    assert!(matches!(host.archive().prefix_for(&low_who, proj), Err(ArchiveError::NotAuthorized)), "revoked all low Read grants: projection no longer prefix-readable");
    let raw = host.archive().prefix(proj).unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(low, raw, Some(proj)));
    let before = transport.requests().len();
    assert!(deliver_and_capture(&mut host, &transport, "low", &mut now).is_none(), "revoked projection sends no request");
    assert_eq!(transport.requests().len(), before);
    let revoked_sql = host.archive().sql_query(&RoundRef::trigger(low, Ring::System, proj), &format!("SELECT body FROM items WHERE cp={proj}"), &[]);
    assert!(!matches!(revoked_sql, Ok(SqlText::Rows { .. })), "revoked low SQL has no rows: {revoked_sql:?}");
    host.shutdown();
}
