#![cfg(feature = "sqlite")]
//! P05/G-14 first slice: semantic content-category labels, principal masks,
//! inheritance, read enforcement and host-only sanitized projection.
use hyperreactor_kernel::{
    Handle, Ring,
    archive_host::{EditOp as HostEditOp, Error as ArchiveError, RoundRef},
    contract::config::{BlockKind, BlockSpec},
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    history::{
        Archive, ContentClass, Error as HistoryError, Op, Principal, Scope, Verb,
    },
    inference::Protocol,
    prompt::CachePoint,
    sql_source::{ChangeDetector, Program as SqlProgram, SqlSource, SqlText, Subscription},
    transport::{
        CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent,
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::{path::{Path, PathBuf}, sync::{Arc, Mutex}, time::{SystemTime, UNIX_EPOCH}};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 10_000_000;
const FAR: u64 = 9_000_000_000_000_000;

fn temp(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "hyperreact-content-labels-{tag}-{}-{}.sqlite",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    ))
}
fn cleanup(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    let _ = std::fs::remove_file(format!("{}.revocations", path.display()));
}

fn source_point(canary: &str) -> Arc<CachePoint> {
    CachePoint::committed(
        vec![
            json!({"role":"system","content":"stable system"}),
            json!({"role":"user","content": canary}),
            json!({"role":"assistant","content":"tail"}),
        ],
        vec![hyperreactor_kernel::harness::schema()],
        Protocol::Functions,
    )
    .unwrap()
}
fn with_classes(id: &str, classes: ContentClass, clearance: u8, ring: Ring) -> Principal {
    Principal::new(id, ring, clearance).unwrap().with_allowed_classes(classes)
}

#[test]
fn history_labels_are_host_only_inherited_cannot_be_washed_and_projected() {
    let mut db = Archive::open(":memory:").unwrap();
    let host = Principal::host();
    let source = db.save(&source_point("CANARY-ALPHA-SECRET")).unwrap();
    let canary = "CANARY-ALPHA-SECRET";
    db.label_content(&host, source, ContentClass::SECURITY | ContentClass::PRIVACY, ContentClass::NONE).unwrap();
    let info = db.node(source).unwrap().unwrap();
    assert_eq!(info.content_classes, ContentClass::SECURITY | ContentClass::PRIVACY);
    let audit = db.content_label_audit().unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].node, source);
    assert_eq!(audit[0].before, ContentClass::NONE);
    assert_eq!(audit[0].after, ContentClass::SECURITY | ContentClass::PRIVACY);
    assert_eq!(audit[0].actor, "host");
    assert_eq!(audit[0].kind, "label");

    let sec_only = with_classes("sec", ContentClass::SECURITY, 0, Ring::Reactor);
    // A normal Ring 0 principal cannot label content or lower categories.
    let ring0 = Principal::new("ring0", Ring::System, u8::MAX).unwrap();
    assert!(matches!(db.label_content(&ring0, source, ContentClass::HEALTH, ContentClass::NONE), Err(HistoryError::Protected)));
    assert!(matches!(db.label_content(&ring0, source, ContentClass::NONE, ContentClass::SECURITY), Err(HistoryError::Protected)));
    assert_eq!(db.node(source).unwrap().unwrap().content_classes, ContentClass::SECURITY | ContentClass::PRIVACY);
    assert_eq!(db.content_label_audit().unwrap().len(), 1);

    let priv_only = with_classes("priv", ContentClass::PRIVACY, 0, Ring::Reactor);
    let sec_priv = with_classes("secpriv", ContentClass::SECURITY | ContentClass::PRIVACY, 0, Ring::Reactor);
    let all = with_classes("all", ContentClass::SECURITY | ContentClass::PRIVACY | ContentClass::HEALTH, 0, Ring::Reactor);
    let none = Principal::new("none", Ring::Reactor, 0).unwrap();
    for who in [&sec_only, &priv_only, &sec_priv, &all, &none, &ring0] {
        db.grant(&host, who.id(), Verb::Read, Scope::Node, source, None).unwrap();
    }
    db.grant(&host, "secpriv", Verb::Edit, Scope::Node, source, None).unwrap();
    db.grant(&host, "all", Verb::Edit, Scope::Node, source, None).unwrap();
    db.grant(&host, "priv", Verb::Edit, Scope::Node, source, None).unwrap();

    assert!(db.may_read(&sec_only, source).unwrap() == false, "sec-only lacks privacy");
    assert!(db.may_read(&priv_only, source).unwrap() == false, "priv-only lacks security");
    assert!(db.may_read(&sec_priv, source).unwrap() == true, "both bits present");
    assert!(db.may_read(&all, source).unwrap() == true);
    assert!(db.may_read(&none, source).unwrap() == false);
    assert!(db.may_read(&ring0, source).unwrap() == false, "a non-host Ring0 with no classes still lacks categories");

    assert!(matches!(db.load_for(&none, source), Err(HistoryError::Denied)));
    assert!(matches!(db.load_for(&priv_only, source), Err(HistoryError::Denied)));
    assert!(matches!(db.load_for(&ring0, source), Err(HistoryError::Denied)));
    assert!(matches!(db.load_for(&sec_only, 99999), Err(HistoryError::Denied)), "missing and denied are the same for non-host");
    let readable = db.load_for(&sec_priv, source).unwrap();
    assert!(readable.items().any(|i| i.to_string().contains(canary)));

    // Clearance and category masks are AND: either missing bit refuses.
    db.label(source, None, Some(3)).unwrap();
    assert!(!db.may_read(&sec_priv, source).unwrap(), "clearance 0 < node clearance 3");
    let high = with_classes("high", ContentClass::SECURITY | ContentClass::PRIVACY, 3, Ring::Reactor);
    db.grant(&host, high.id(), Verb::Read, Scope::Node, source, None).unwrap();
    assert!(db.may_read(&high, source).unwrap());
    let high_none = Principal::new("highnone", Ring::Supervisor, 3).unwrap();
    db.grant(&host, high_none.id(), Verb::Read, Scope::Node, source, None).unwrap();
    assert!(!db.may_read(&high_none, source).unwrap(), "clearance enough but no classes");
    assert!(matches!(db.load_for(&sec_priv, source), Err(HistoryError::Denied)));
    db.label(source, None, Some(0)).unwrap();

    // SQL scoped queries expose the node and content_classes only to a reader
    // whose class mask covers every bit; denial is an absent row, not an error.
    let sql = format!("SELECT content_classes FROM checkpoints WHERE id={source}");
    let rows = db.select_as(&sec_priv, &sql, &[]).unwrap();
    assert_eq!(rows, vec![vec![json!(3)]]);
    assert!(db.select_as(&none, &sql, &[]).unwrap().is_empty());
    assert!(db.select_as(&priv_only, &sql, &[]).unwrap().is_empty());
    let ids_sec = db.authorized(&sec_priv, Verb::Read).unwrap();
    let ids_none = db.authorized(&none, Verb::Read).unwrap();
    assert!(ids_sec.contains(&source));
    assert!(!ids_none.contains(&source));

    // Replacing the canary text cannot wash the inherited categories.
    let before = db.digest().unwrap();
    assert!(matches!(
        db.edit_as(&priv_only, source, None, &[Op::Keep(1), Op::Edit(1, "[WASHED]".into()), Op::Keep(1)]),
        Err(HistoryError::Denied)
    ));
    assert_eq!(db.digest().unwrap(), before, "denied edit changes nothing");
    let edited = db
        .edit_as(&sec_priv, source, None, &[Op::Keep(1), Op::Edit(1, "[EDITED-MARKER]".into()), Op::Keep(1)])
        .unwrap();
    let edited_info = db.node(edited).unwrap().unwrap();
    assert_eq!(edited_info.content_classes, ContentClass::SECURITY | ContentClass::PRIVACY, "edit inherits union, cannot lower");
    assert_eq!(db.node(source).unwrap().unwrap().content_classes, ContentClass::SECURITY | ContentClass::PRIVACY);
    let source_after = db.load(source).unwrap();
    assert!(source_after.items().any(|i| i.to_string().contains(canary)), "original bytes untouched");
    let edited_point = db.load(edited).unwrap();
    let edited_json = edited_point.items().map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
    assert!(edited_json.contains("[EDITED-MARKER]"));
    assert!(!edited_json.contains(canary), "replacement no longer carries the secret");
    assert!(!db.may_read(&sec_only, edited).unwrap(), "washed text still requires privacy");
    assert!(db.may_read(&sec_priv, edited).unwrap());

    // Only host relabel can lower categories; audit records before/requested/after.
    db.grant(&host, "sec", Verb::Read, Scope::Node, edited, None).unwrap();
    assert!(matches!(
        db.label_content(&sec_priv, edited, ContentClass::NONE, ContentClass::PRIVACY),
        Err(HistoryError::Protected)
    ));
    db.label_content(&host, edited, ContentClass::NONE, ContentClass::SECURITY | ContentClass::PRIVACY).unwrap();
    assert_eq!(db.node(edited).unwrap().unwrap().content_classes, ContentClass::NONE);
    assert!(db.may_read(&sec_only, edited).unwrap(), "host relabel lowered the edit node; original remains protected");
    assert!(!db.may_read(&sec_only, source).unwrap(), "the original node keeps its classes");
    let audit = db.content_label_audit().unwrap();
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[1].node, edited);
    assert_eq!(audit[1].before, ContentClass::SECURITY | ContentClass::PRIVACY);
    assert_eq!(audit[1].removed, ContentClass::SECURITY | ContentClass::PRIVACY);
    assert_eq!(audit[1].after, ContentClass::NONE);

    // Host-only sanitized projection: independent self-contained node, parent
    // null, original bytes/categories untouched, marker present, low reader
    // with a node grant can read the projection and never the source.
    let before_nodes = db.authorized(&host, Verb::Read).unwrap().len();
    assert!(matches!(
        db.project_context(&sec_priv, source, &[Op::Keep(1), Op::Edit(1, "[X]".into())]),
        Err(HistoryError::Protected)
    ));
    assert_eq!(db.authorized(&host, Verb::Read).unwrap().len(), before_nodes, "non-host projection changes nothing");
    let projection = db
        .project_context(&host, source, &[Op::Keep(1), Op::Edit(1, "[PROJECTED-MARKER]".into()), Op::Keep(1)])
        .unwrap();
    let pinfo = db.node(projection).unwrap().unwrap();
    assert_eq!(pinfo.parent, None, "projection is self-contained");
    assert_eq!(pinfo.edited_from, Some(source));
    assert_eq!(pinfo.content_classes, ContentClass::NONE, "projection is explicitly clean");
    assert_eq!(db.chain(projection).unwrap(), vec![projection]);
    let pjson = db.load(projection).unwrap().items().map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
    assert!(pjson.contains("[PROJECTED-MARKER]"));
    assert!(!pjson.contains(canary));
    assert!(db.load(source).unwrap().items().any(|i| i.to_string().contains(canary)), "source bytes unchanged");
    assert_eq!(db.node(source).unwrap().unwrap().content_classes, ContentClass::SECURITY | ContentClass::PRIVACY);
    let low = Principal::new("low", Ring::Reactor, 0).unwrap();
    db.grant(&host, "low", Verb::Read, Scope::Node, projection, None).unwrap();
    assert!(db.may_read(&low, projection).unwrap());
    assert!(db.load_for(&low, projection).unwrap().items().any(|i| i.to_string().contains("[PROJECTED-MARKER]")));
    assert!(!db.may_read(&low, source).unwrap(), "the low reader cannot follow edited_from to the source");
    assert!(matches!(db.load_for(&low, source), Err(HistoryError::Denied)));
    let audit = db.content_label_audit().unwrap();
    let projection_audit = audit.last().unwrap();
    assert_eq!(projection_audit.kind, "projection");
    assert_eq!(projection_audit.node, projection);
    assert_eq!(projection_audit.before, ContentClass::SECURITY | ContentClass::PRIVACY);
    assert_eq!(projection_audit.after, ContentClass::NONE);
    assert_eq!(projection_audit.actor, "host");
    // Failed projection must not leave a half-published node or audit row.
    let before = db.digest().unwrap();
    assert!(db.project_context(&host, source, &[Op::Keep(1), Op::Edit(9, "[BAD]".into())]).is_err());
    assert_eq!(db.digest().unwrap(), before, "failed projection leaves no node/audit");
}

#[test]
fn history_legacy_database_gains_zero_content_classes_and_keeps_behavior() {
    let path = temp("legacy");
    cleanup(&path);
    {
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE archive(key BLOB NOT NULL);
             INSERT INTO archive SELECT randomblob(16);
             CREATE TABLE payloads(id INTEGER PRIMARY KEY,bucket INTEGER NOT NULL,body TEXT NOT NULL);
             CREATE TABLE checkpoints(
              id INTEGER PRIMARY KEY,parent INTEGER REFERENCES checkpoints,edited_from INTEGER REFERENCES checkpoints,
              catalog INTEGER NOT NULL REFERENCES payloads,run TEXT,trigger_id TEXT,turn_no INTEGER,ring INTEGER,
              created INTEGER NOT NULL DEFAULT(unixepoch()),CHECK(parent IS NULL OR edited_from IS NULL));
             CREATE TABLE segments(cp INTEGER REFERENCES checkpoints,pos INTEGER,payload INTEGER NOT NULL REFERENCES payloads,
              PRIMARY KEY(cp,pos)) WITHOUT ROWID;
             CREATE VIEW items AS SELECT cp,pos,body FROM segments JOIN payloads ON payloads.id=segments.payload;
             INSERT INTO payloads(id,bucket,body) VALUES(1,0,'[\"functions\",[]]'),(2,0,'{\"role\":\"user\",\"content\":\"legacy\"}');
             INSERT INTO checkpoints(id,catalog,run,trigger_id,turn_no,ring) VALUES(1,1,'old','T9',7,1);
             INSERT INTO segments VALUES(1,0,2);",
        ).unwrap();
    }
    let mut db = Archive::open(&path).unwrap();
    assert_eq!(db.node(1).unwrap().unwrap().content_classes, ContentClass::NONE);
    assert_eq!(
        db.select(&[1], "SELECT content_classes FROM checkpoints", &[]).unwrap(),
        vec![vec![json!(0)]]
    );
    let host = Principal::host();
    let who = Principal::new("T9", Ring::Supervisor, 0).unwrap();
    db.grant(&host, "T9", Verb::Read, Scope::Node, 1, None).unwrap();
    db.grant(&host, "T9", Verb::Edit, Scope::Node, 1, None).unwrap();
    assert!(db.may_read(&who, 1).unwrap(), "unlabelled legacy row remains readable with existing ACL");
    let edited = db.edit_as(&who, 1, None, &[Op::Edit(1, "fresh".into())]).unwrap();
    assert_eq!(db.node(edited).unwrap().unwrap().content_classes, ContentClass::NONE);
    assert_eq!(db.content_label_audit().unwrap().len(), 0);
    drop(db);
    cleanup(&path);
}

// ---------------------------------------------------------------------------
// Formal HostConfig-level helpers and matrix.
// ---------------------------------------------------------------------------
const VERBS: &[&str] = &["read", "write", "new", "copy", "reincarnate", "pause", "resume", "stop", "delete"];

fn parse_doc(mut doc: Value) -> HostConfig {
    if doc.get("device").is_none() {
        doc["device"] = json!({"url": "page.html"});
    }
    HostConfig::from_json_str(&doc.to_string()).expect("configuration parses")
}
fn model_section() -> Value {
    json!({"kind": "script", "path": "unused.json", "model": "scripted", "provider": "scripted"})
}
fn external_trigger(channel: &str, clearance: u8, classes: &[&str]) -> Value {
    json!({
        "source": {"kind": "external", "external": {"channel": channel}},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions", "effort": "none"},
        "input": {
            "blocks": [{"kind": "text", "text": format!("look at {channel}")}],
            "tools": {"core": true, "tail": []}
        },
        "schedule": {"max_inflight": 8},
        "limits": {"max_fires": 10000, "expires_at_us": FAR, "budget": {"rpm_class": "shared"}},
        "lifecycle": {"renew_mode": "auto"},
        "ring": "system",
        "clearance": clearance,
        "content_classes": classes,
    })
}
#[derive(Clone, Default)]
struct ManualTransport {
    sinks: Arc<Mutex<Vec<EventSink>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}
impl ModelTransport for ManualTransport {
    fn stream_into(&self, request: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(request);
        self.sinks.lock().unwrap().push(sink);
    }
}
impl ManualTransport {
    fn streams(&self) -> usize { self.sinks.lock().unwrap().len() }
    fn requests(&self) -> Vec<ModelRequest> { self.requests.lock().unwrap().clone() }
    fn send_events(&self, index: usize, events: Vec<TransportEvent>) {
        let sink = self.sinks.lock().unwrap().get(index).cloned().expect("stream exists");
        for event in events {
            if !sink.send(event) { break; }
        }
    }
    fn complete_text(&self, index: usize, text: &str) {
        self.send_events(index, vec![TransportEvent::TextDelta(text.to_owned()), TransportEvent::Completed { usage: None }]);
    }
}
fn boot_planned(doc: Value, transport: Arc<dyn ModelTransport + Send + Sync>) -> (Host, Vec<Handle>) {
    let mut config = parse_doc(doc);
    config.security.policy = open_policy();
    let planned = config.resolve(NOW).expect("configuration resolves").triggers;
    let mut host = scripted_host(config, transport);
    let mut handles = Vec::new();
    for trigger in &planned {
        let handle = host.register_planned(trigger, NOW).unwrap_or_else(|e| panic!("register {}: {e}", trigger.id));
        handles.push(handle);
    }
    host.step(NOW);
    (host, handles)
}
fn scripted_host(config: HostConfig, transport: Arc<dyn ModelTransport + Send + Sync>) -> Host {
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(transport);
    deps.clock = Arc::new(ManualClock::new(NOW));
    deps.output = Arc::new(RecordingOutput::new());
    Host::new(config, deps)
}
fn grant_all(host: &mut Host, who: Handle, target: Handle) {
    for verb in VERBS {
        host.harness_mut().allow(who, target, verb).unwrap_or_else(|e| panic!("allow {verb}: {e:?}"));
        host.harness_mut().allow(who, target, &format!("@@{verb}")).unwrap_or_else(|e| panic!("allow @@{verb}: {e:?}"));
    }
}
fn run_tg(host: &mut Host, actor: Handle, channel: &str, line: &str, now: u64) -> Result<Value, String> {
    let mut turn = host.harness_mut().kernel_mut()
        .trigger(actor, Event::ExternalChannel { channel: channel.to_owned() }, now, || true)
        .ok_or_else(|| "kernel trigger refused probe actor round".to_owned())?;
    let out = host.harness_mut().tg(&mut turn, line, now).map_err(|e| format!("{e:?}"));
    let k = host.harness_mut().kernel_mut();
    if let Ok(s) = k.open_stream(turn, now) {
        let _ = k.close_stream(s, now);
        if let Ok(Some(mut t)) = k.collect_stream(s, &mut hyperreactor_kernel::timing::Window::new(1)) {
            k.commit_branch(&mut t, vec![json!({"role": "assistant", "content": "done"})]);
            k.fail(t);
        }
    }
    out
}
fn deliver_scripted(host: &mut Host, transport: &ManualTransport, channel: &str, now: &mut u64, reply: Option<Vec<TransportEvent>>) -> Option<Vec<Value>> {
    let before = transport.requests().len();
    let streams = transport.streams();
    let _ = host.deliver(Event::ExternalChannel { channel: channel.to_owned() }, *now);
    for _ in 0..600 {
        *now += 1;
        host.step(*now);
        if transport.streams() > streams { break; }
        if host.rounds().is_empty() && transport.requests().len() == before { break; }
    }
    if transport.streams() > streams {
        let requests = transport.requests();
        let input = requests.last().expect("request captured").input.clone();
        transport.send_events(streams, reply.unwrap_or_else(|| vec![TransportEvent::Completed { usage: None }]));
        for _ in 0..1200 {
            *now += 1;
            host.step(*now);
            if host.rounds().is_empty() && host.llm_rounds().is_empty() { break; }
            std::thread::sleep(std::time::Duration::from_micros(20));
        }
        Some(input)
    } else {
        assert!(host.rounds().is_empty(), "denied round must settle without a model request");
        None
    }
}
fn deliver_and_capture(host: &mut Host, transport: &ManualTransport, channel: &str, now: &mut u64) -> Option<Vec<Value>> {
    deliver_scripted(host, transport, channel, now, None)
}

#[test]
fn formal_config_principals_gate_model_requests_sql_node_anchors_and_hide_host_fields() {
    let all_known = ContentClass::SECURITY | ContentClass::PRIVACY | ContentClass::HEALTH;
    let classes = [ContentClass::NONE, ContentClass::SECURITY, ContentClass::SECURITY | ContentClass::PRIVACY, all_known];
    let triggers: Vec<Value> = vec![
        external_trigger("p0", 0, &[]),
        external_trigger("p1", 0, &["security"]),
        external_trigger("p2", 0, &["security", "privacy"]),
        external_trigger("p3", 2, &["security", "privacy", "health"]),
    ];
    let doc = json!({"model": model_section(), "kernel": {"slots": 24}, "tools": {"enabled": false}, "triggers": triggers});
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot_planned(doc, transport.clone());
    assert_eq!(handles.len(), 4);
    let labels: Vec<String> = handles.iter().map(|h| host.trigger_label(*h)).collect();
    for (i, &h) in handles.iter().enumerate() {
        let p = host.archive().principal_for(h, Ring::Supervisor).expect("principal derived");
        assert_eq!(p.allowed_classes(), classes[i], "config content_classes synced for {}", labels[i]);
        assert_eq!(p.clearance(), if i == 3 { 2 } else { 0 }, "config clearance synced");
        assert_eq!(host.archive().prefix_for(&p, 99999).unwrap_err().to_string(), "not authorized", "non-host missing looks denied");
    }
    let hostp = Principal::host();
    let nodes_spec: Vec<(&str, &str, ContentClass, u8)> = vec![
        ("sec", "CANARY-P05-SECURITY-ALPHA", ContentClass::SECURITY, 0),
        ("priv", "CANARY-P05-PRIVACY-BRAVO", ContentClass::PRIVACY, 0),
        ("health", "CANARY-P05-HEALTH-CHARLIE", ContentClass::HEALTH, 0),
        ("multi", "CANARY-P05-MULTI-DELTA", ContentClass::SECURITY | ContentClass::PRIVACY | ContentClass::HEALTH, 1),
    ];
    let mut nodes = Vec::new();
    for (name, canary, mask, clearance) in nodes_spec {
        let node = host.archive_mut().save(None, &source_point(canary)).expect("save source");
        host.label_content(node, mask, ContentClass::NONE).unwrap();
        if clearance > 0 { host.archive_mut().label(node, None, Some(clearance)).unwrap(); }
        for label in &labels {
            let _ = host.archive_mut().grant(&hostp, label, Verb::Read, Scope::Node, node, None).unwrap();
        }
        host.archive_mut().grant(&hostp, &labels[3], Verb::Edit, Scope::Node, node, None).unwrap();
        nodes.push((name, canary, mask, clearance, node));
    }
    let allowed_for = |i: usize, mask: ContentClass, clearance: u8| -> bool {
        let clearance_ok = clearance <= if i == 3 { 2u8 } else { 0u8 };
        clearance_ok && (mask.bits() & !classes[i].bits()) == 0
    };

    // 1) Actual model request bytes: every configured principal versus every
    // single/multi-class node. Denied principals get no transport request.
    let mut now = NOW + 1000;
    for i in 0..4 {
        let channel = format!("p{i}");
        for (name, canary, mask, clearance, node) in &nodes {
            let raw = host.archive().prefix(*node).unwrap();
            assert!(host.kernel_mut().retarget_prompt_from(handles[i], raw, Some(*node)));
            let before = transport.requests().len();
            let input = deliver_and_capture(&mut host, &transport, &channel, &mut now);
            let allowed = allowed_for(i, *mask, *clearance);
            if allowed {
                let bytes = serde_json::to_string(&input.unwrap_or_else(|| panic!("p{i} should receive {name}"))).unwrap();
                assert!(bytes.contains(canary), "p{i} must see the canary of {name}");
                assert_eq!(transport.requests().len(), before + 1);
            } else {
                assert!(input.is_none(), "p{i} must get no request for {name}");
                assert_eq!(transport.requests().len(), before, "no request bytes for denied p{i}/{name}");
            }
        }
    }
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));

    // 2) Model-visible SQL query path: same matrix over ArchiveHost::sql_query.
    for i in 0..4 {
        let round = RoundRef::trigger(handles[i], Ring::Supervisor, 0);
        for (name, canary, mask, clearance, node) in &nodes {
            let q = format!("SELECT body FROM items WHERE cp = {node}");
            let res = host.archive().sql_query(&round, &q, &[]);
            let allowed = allowed_for(i, *mask, *clearance);
            match (allowed, res) {
                (true, Ok(SqlText::Rows { text, .. })) => assert!(text.contains(canary), "p{i} SQL must see {name}: {text}"),
                (true, other) => panic!("p{i} SQL for {name} should be rows, got {other:?}"),
                (false, Ok(SqlText::Rows { text, .. })) => panic!("p{i} SQL leaked {name}: {text}"),
                (false, Ok(SqlText::Empty)) => {}
                (false, Err(ArchiveError::NotAuthorized)) => {}
                (false, other) => panic!("p{i} SQL denied {name} gave unexpected {other:?}"),
            }
        }
    }
    let rows = host.archive().sql_query(&RoundRef::trigger(handles[3], Ring::Supervisor, 0), "SELECT content_classes FROM checkpoints", &[]);
    match rows { Ok(SqlText::Rows { text, .. }) => assert!(text.contains("7") && text.contains("4") && text.contains("1") && text.contains("2"), "category bits visible to an authorized SQL reader: {text}"), other => panic!("authorized class query: {other:?}"), }

    // 3) Revocation of classes is immediate for later SQL, prefix_for and
    // model requests (the already-sent request is not recalled).
    host.set_content_classes(handles[3], ContentClass::NONE);
    let p3 = host.archive().principal_for(handles[3], Ring::Supervisor).unwrap();
    assert_eq!(p3.allowed_classes(), ContentClass::NONE);
    assert!(matches!(host.archive().prefix_for(&p3, nodes[0].4), Err(ArchiveError::NotAuthorized)));
    let revoked_sql = host.archive().sql_query(&RoundRef::trigger(handles[3], Ring::Supervisor, 0), &format!("SELECT body FROM items WHERE cp = {}", nodes[0].4), &[]);
    assert!(matches!(revoked_sql, Err(ArchiveError::NotAuthorized) | Ok(SqlText::Empty)), "revoked SQL cannot return rows: {revoked_sql:?}");
    let raw = host.archive().prefix(nodes[0].4).unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(handles[3], raw, Some(nodes[0].4)));
    let before = transport.requests().len();
    assert!(deliver_and_capture(&mut host, &transport, "p3", &mut now).is_none(), "revoked next round sends no request");
    assert_eq!(transport.requests().len(), before);
    host.set_content_classes(handles[3], all_known);
    let p3 = host.archive().principal_for(handles[3], Ring::Supervisor).unwrap();
    assert!(host.archive().prefix_for(&p3, nodes[0].4).is_ok());

    // 4) Host fields are not visible or editable through model tg.
    for i in 0..4 { grant_all(&mut host, handles[i], handles[i]); }
    let get = run_tg(&mut host, handles[3], "p3", &format!("get {}", labels[3]), now + 10).expect("tg get works");
    let get_json = get.to_string();
    assert!(!get_json.contains("clearance") && !get_json.contains("content_classes"), "host fields absent from tg get: {get_json}");
    let before = host.live_handles().len();
    for bad in [r#"{"clearance":9}"#, r#"{"content_classes":["security"]}"#] {
        let out = run_tg(&mut host, handles[3], "p3", &format!("set {} {bad}", labels[3]), now + 11);
        assert!(out.is_err(), "model tg set cannot write host field: {bad}");
        let p = host.archive().principal_for(handles[3], Ring::Supervisor).unwrap();
        assert_eq!(p.clearance(), 2, "host clearance unchanged");
        assert_eq!(p.allowed_classes(), all_known, "host categories unchanged");
    }
    let new_bad = r#"{"source":{"kind":"external","external":{"channel":"bad-new"}},"input":{"blocks":[{"kind":"text","text":"bad"}]},"content_classes":["security"]}"#;
    assert!(run_tg(&mut host, handles[3], "p3", &format!("new base {new_bad}"), now + 12).is_err(), "tg new cannot set categories");
    assert_eq!(host.live_handles().len(), before, "refused tg new creates nothing");

    // 5) Node anchor + tg new C<id>: authorized principals bind the node;
    // denied principals get the same Denied and create no Trigger.
    let mut anchor_now = now + 100;
    for i in 0..4 {
        for (position, (name, canary, mask, clearance, node)) in nodes.iter().enumerate() {
            let allowed = allowed_for(i, *mask, *clearance);
            let child_channel = format!("child-{i}-{position}");
            let patch = json!({
                "source": {"kind":"external","external":{"channel": child_channel},"first_ms":null,"period_ms":null,"at_ms":null,"condition":null,"signal":null},
                "input": {"blocks":[{"kind":"text","text":child_channel}]}
            });
            let line = format!("new C{node} {patch}");
            let live_before = host.live_handles().len();
            host.harness_mut().drain_anchor_events();
            let at = anchor_now;
            anchor_now += 1;
            let out = run_tg(&mut host, handles[i], &format!("p{i}"), &line, at);
            let anchor_events = host.harness_mut().drain_anchor_events();
            host.step(at);
            if allowed {
                let label = out.unwrap_or_else(|e| panic!("p{i} anchor {name} should bind: {e}; anchor_events={anchor_events:?}")).as_str().expect("child label").to_owned();
                assert!(host.live_handles().len() == live_before + 1, "p{i}/{name} created one child");
                let child_h = host.harness().resolve(&label).unwrap();
                let child_p = host.archive().principal_for(child_h, Ring::System).unwrap();
                assert_eq!(child_p.allowed_classes(), ContentClass::NONE, "child does not inherit class credentials");
                assert_eq!(child_p.clearance(), 0, "child does not inherit numeric clearance");
                assert!(matches!(host.archive().prefix_for(&child_p, *node), Err(ArchiveError::NotAuthorized)), "labeled prefix remains hidden from default-credential child");
            } else {
                assert_eq!(out, Err("Denied".to_owned()), "p{i} anchor {name} must be uniformly denied");
                assert_eq!(host.live_handles().len(), live_before, "denied anchor creates no child");
                assert!(!format!("{out:?}").contains(canary), "denial carries no canary");
            }
        }
    }
    host.shutdown();
}

#[test]
fn formal_compaction_edit_commit_inherit_and_projection_low_request() {
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 12},
        "tools": {"enabled": false},
        "triggers": [
            external_trigger("high", 2, &["security", "privacy", "health"]),
            external_trigger("low", 0, &[])
        ]
    });
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot_planned(doc, transport.clone());
    let (high, low) = (handles[0], handles[1]);
    let hl = host.trigger_label(high);
    let ll = host.trigger_label(low);
    let all = ContentClass::SECURITY | ContentClass::PRIVACY | ContentClass::HEALTH;
    let canary = "CANARY-P05-COMPACTED-ECHO";
    let source = host.archive_mut().save(Some(high), &source_point(canary)).unwrap();
    host.label_content(source, all, ContentClass::NONE).unwrap();
    host.archive_mut().label(source, None, Some(1)).unwrap();
    let hostp = Principal::host();
    host.archive_mut().grant(&hostp, &hl, Verb::Read, Scope::Node, source, None).unwrap();
    host.archive_mut().grant(&hostp, &hl, Verb::Edit, Scope::Node, source, None).unwrap();
    host.archive_mut().grant(&hostp, &ll, Verb::Read, Scope::Node, source, None).unwrap();
    host.archive_mut().grant(&hostp, &ll, Verb::Edit, Scope::Node, source, None).unwrap();
    let high_who = host.archive().principal_for(high, Ring::System).unwrap();
    let low_who = host.archive().principal_for(low, Ring::System).unwrap();
    assert!(host.archive().prefix_for(&high_who, source).is_ok());
    assert!(matches!(host.archive().prefix_for(&low_who, source), Err(ArchiveError::NotAuthorized)));
    // The host's label emitted an observed audit event as well as the durable row.
    let bus = host.bus().snapshot(0);
    assert!(bus.iter().any(|e| e.kind == hyperreactor_kernel::obs::EventKind::Other("content.labels.changed".to_owned())), "host label change is observable");
    assert_eq!(host.archive().content_label_audit().unwrap().len(), 1);

    // Edit / compaction node: replacement text cannot wash the union of all
    // source classes, and the original stays intact.
    let source_prefix_before = host.archive().prefix(source).unwrap();
    let before_json = serde_json::to_string(&source_prefix_before.items().collect::<Vec<_>>()).unwrap();
    let ops = vec![Op::Keep(1), Op::Edit(1, "[COMPACTED-REDACTION]".into()), Op::Keep(1)];
    let host_ops = vec![HostEditOp::Keep(1), HostEditOp::Edit(1, "[COMPACTED-REDACTION]".into()), HostEditOp::Keep(1)];
    let outcome = host.archive_mut().edit(&RoundRef::trigger(high, Ring::System, source), &host_ops).expect("authorized high edit");
    let edited_info = host.archive().node(outcome.node).unwrap().unwrap();
    assert_eq!(edited_info.parent, None);
    assert_eq!(edited_info.edited_from, Some(source));
    assert_eq!(edited_info.content_classes, all, "compaction/edit node inherits union and cannot lower");
    assert_eq!(edited_info.clearance, 1, "ordinary edit still inherits numeric clearance");
    let out_json = serde_json::to_string(&outcome.prefix.items().collect::<Vec<_>>()).unwrap();
    assert!(out_json.contains("[COMPACTED-REDACTION]"));
    assert!(!out_json.contains(canary));
    assert_eq!(serde_json::to_string(&host.archive().prefix(source).unwrap().items().collect::<Vec<_>>()).unwrap(), before_json, "source prefix bytes unchanged");
    host.archive_mut().grant(&hostp, &ll, Verb::Read, Scope::Node, outcome.node, None).unwrap();
    let low_after_grant = host.archive_mut().grant(&hostp, &ll, Verb::Read, Scope::Node, outcome.node, None);
    drop(low_after_grant);
    assert!(matches!(host.archive().prefix_for(&low_who, outcome.node), Err(ArchiveError::NotAuthorized)), "low still cannot read inherited-class edit even with a read grant");
    let before_nodes = host.archive().authorized(&hostp, Verb::Read).unwrap().len();
    let low_edit = host.archive_mut().edit(&RoundRef::trigger(low, Ring::System, source), &[HostEditOp::Keep(2), HostEditOp::Edit(1, "[LOW]".into())]);
    assert!(matches!(low_edit, Err(ArchiveError::NotAuthorized)), "low privilege cannot edit/compact source: {low_edit:?}");
    assert_eq!(host.archive().authorized(&hostp, Verb::Read).unwrap().len(), before_nodes, "denied compaction publishes no node");

    // A commit chained under a sensitive archived prefix inherits its classes.
    let raw = host.archive().prefix(source).unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(high, raw, Some(source)));
    let mut now = NOW + 400;
    let input = deliver_and_capture(&mut host, &transport, "high", &mut now).expect("high request allowed");
    assert!(serde_json::to_string(&input).unwrap().contains(canary));
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    let head = host.archive().head(Some(high)).expect("high committed head");
    let head_info = host.archive().node(head).unwrap().unwrap();
    assert_eq!(head_info.content_classes, all, "saved continuation/commit inherits labels");
    assert_eq!(head_info.parent, Some(source), "commit attaches under the sensitive prefix");
    assert!(host.archive().node(head).unwrap().unwrap().content_classes != ContentClass::NONE);

    // Host-only projection: classes and numeric clearance reset, original
    // bytes/classes unchanged, markers present, low can bind/request it, and
    // low cannot bind the original by C node anchor.
    let head_before_projection = host.archive().head(Some(high));
    let low_head_before_projection = host.archive().head(Some(low));
    let projection = host.archive_mut().project(source, &ops).expect("host projection");
    assert_eq!(host.archive().head(Some(high)), head_before_projection, "projection does not move the existing head");
    assert_eq!(host.archive().head(Some(low)), low_head_before_projection, "unrelated head unchanged");
    let pinfo = host.archive().node(projection).unwrap().unwrap();
    assert_eq!(pinfo.parent, None, "projection self-contained");
    assert_eq!(pinfo.edited_from, Some(source));
    assert_eq!(pinfo.content_classes, ContentClass::NONE, "projection explicitly clean");
    assert_eq!(pinfo.clearance, 0, "projection lowered for low clearance too");
    assert!(host.archive().chain(projection).unwrap() == vec![projection]);
    let pjson = serde_json::to_string(&host.archive().prefix(projection).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(pjson.contains("[COMPACTED-REDACTION]"));
    assert!(!pjson.contains(canary));
    assert_eq!(serde_json::to_string(&host.archive().prefix(source).unwrap().items().collect::<Vec<_>>()).unwrap(), before_json, "projection never mutates original bytes");
    assert_eq!(host.archive().node(source).unwrap().unwrap().content_classes, all, "projection never mutates original classes");
    host.archive_mut().grant(&hostp, &ll, Verb::Read, Scope::Node, projection, None).unwrap();
    let low_prefix = host.archive().prefix_for(&low_who, projection).expect("low reads clean projection");
    assert!(matches!(host.archive().prefix_for(&low_who, source), Err(ArchiveError::NotAuthorized)));
    assert!(host.kernel_mut().retarget_prompt_from(low, low_prefix.clone(), Some(projection)));
    let input = deliver_and_capture(&mut host, &transport, "low", &mut now).expect("low can request its projection");
    let input_json = serde_json::to_string(&input).unwrap();
    assert!(input_json.contains("[COMPACTED-REDACTION]"));
    assert!(!input_json.contains(canary), "projected request has no source canary");
    assert_eq!(serde_json::to_string(&host.archive().prefix(projection).unwrap().items().collect::<Vec<_>>()).unwrap(), pjson, "projection prefix bytes/cache stable");
    // Low tg new C<projection> succeeds; low tg new C<source> is denied.
    grant_all(&mut host, low, low);
    let mut at = now + 100;
    let child_patch = json!({"source":{"kind":"external","external":{"channel":"projected-child"},"first_ms":null,"period_ms":null,"at_ms":null,"condition":null,"signal":null},"input":{"blocks":[{"kind":"text","text":"projected-child"}]}}).to_string();
    let denied = run_tg(&mut host, low, "low", &format!("new C{source} {child_patch}"), at);
    assert_eq!(denied, Err("Denied".to_owned()), "low cannot anchor original sensitive node");
    at += 1;
    let denied_node = run_tg(&mut host, low, "low", &format!("new node:{source} {child_patch}"), at);
    assert_eq!(denied_node, Err("Denied".to_owned()), "low cannot anchor original by node:<id> spelling either");
    at += 1;
    let allowed = run_tg(&mut host, low, "low", &format!("new C{projection} {child_patch}"), at);
    assert!(allowed.is_ok(), "low anchors its clean projection: {allowed:?}");
    at += 1;
    let node_patch = json!({"source":{"kind":"external","external":{"channel":"projected-node-child"},"first_ms":null,"period_ms":null,"at_ms":null,"condition":null,"signal":null},"input":{"blocks":[{"kind":"text","text":"projected-node-child"}]}}).to_string();
    let allowed_node = run_tg(&mut host, low, "low", &format!("new node:{projection} {node_patch}"), at);
    assert!(allowed_node.is_ok(), "low anchors its clean projection by node:<id> too: {allowed_node:?}");
    host.shutdown();
}

#[test]
fn formal_clearance_and_category_are_both_required_and_revocation_is_immediate() {
    let doc = json!({"model": model_section(), "kernel": {"slots": 8}, "tools": {"enabled": false}, "triggers": [external_trigger("gate", 1, &["security"])]});
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot_planned(doc, transport.clone());
    let gate = handles[0];
    let hostp = Principal::host();
    let label = host.trigger_label(gate);
    let who = host.archive().principal_for(gate, Ring::System).unwrap();
    assert_eq!(who.clearance(), 1);
    assert_eq!(who.allowed_classes(), ContentClass::SECURITY);
    let low_cl = host.archive_mut().save(None, &source_point("CANARY-P05-CLEAR-GATE")).unwrap();
    host.label_content(low_cl, ContentClass::SECURITY, ContentClass::NONE).unwrap();
    let high_cl = host.archive_mut().save(None, &source_point("CANARY-P05-CLEAR-TOO-HIGH")).unwrap();
    host.label_content(high_cl, ContentClass::SECURITY, ContentClass::NONE).unwrap();
    host.archive_mut().label(high_cl, None, Some(2)).unwrap();
    for node in [low_cl, high_cl] { host.archive_mut().grant(&hostp, &label, Verb::Read, Scope::Node, node, None).unwrap(); }
    assert!(host.archive().prefix_for(&who, low_cl).is_ok(), "clearance 1 + security covers clearance 1 security node");
    assert!(matches!(host.archive().prefix_for(&who, high_cl), Err(ArchiveError::NotAuthorized)), "insufficient clearance denies even with all classes");
    let mut now = NOW + 500;
    let raw = host.archive().prefix(high_cl).unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(gate, raw, Some(high_cl)));
    assert!(deliver_and_capture(&mut host, &transport, "gate", &mut now).is_none(), "too-high clearance gets no model request");
    let raw = host.archive().prefix(low_cl).unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(gate, raw, Some(low_cl)));
    let input = deliver_and_capture(&mut host, &transport, "gate", &mut now).expect("clearance+class allowed request");
    assert!(serde_json::to_string(&input).unwrap().contains("CANARY-P05-CLEAR-GATE"));
    // Clearance alone is not enough: remove the category authority at runtime.
    host.set_content_classes(gate, ContentClass::NONE);
    let who_now = host.archive().principal_for(gate, Ring::System).unwrap();
    assert!(matches!(host.archive().prefix_for(&who_now, low_cl), Err(ArchiveError::NotAuthorized)), "clearance still 1 but no class authority");
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    let res = host.archive().sql_query(&RoundRef::trigger(gate, Ring::System, low_cl), &format!("SELECT body FROM items WHERE cp={low_cl}"), &[]);
    assert!(matches!(res, Err(ArchiveError::NotAuthorized) | Ok(SqlText::Empty)), "revoked category SQL gives no rows: {res:?}");
    let raw = host.archive().prefix(low_cl).unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(gate, raw, Some(low_cl)));
    assert!(deliver_and_capture(&mut host, &transport, "gate", &mut now).is_none(), "next round after category revocation sends no request");
    host.shutdown();
}

#[test]
fn sql_change_signals_obey_content_classes_and_read_your_writes() {
    let doc = json!({"model": model_section(), "kernel": {"slots": 8}, "tools": {"enabled": false}, "triggers": [external_trigger("high", 0, &["security"]), external_trigger("low", 0, &[])]});
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot_planned(doc, transport);
    let (high, low) = (handles[0], handles[1]);
    let query = "SELECT json_extract(body,'$.content') AS value FROM items WHERE body LIKE '%CANARY-RYW%'";
    let program = SqlProgram::new(query).expect("sql program");
    host.archive_mut().register("p05_ryw", program.clone()).unwrap();
    let mut detector = ChangeDetector::new(SqlSource::new(|_| None));
    detector.source_mut().register("p05_ryw", program).unwrap();
    let make_sub = |host: &Host, h: Handle| -> Subscription {
        let mut cfg = (**host.kernel().config(h).unwrap()).clone();
        let position = cfg.input.blocks.len() as u32;
        cfg.input.blocks.push(BlockSpec { kind: BlockKind::Sql, source: Some("sql:p05_ryw".to_owned()), ..Default::default() });
        let principal = host.archive().principal_for(h, Ring::System).unwrap();
        Subscription { subscriber: h, position, config: Arc::new(cfg), principal }
    };
    let mut now = NOW + 700;
    let subs = vec![make_sub(&host, high), make_sub(&host, low)];
    let _baseline = host.archive().poll_changes(&mut detector, &subs, now).expect("archive bound");
    let hostp = Principal::host();
    let src = host.archive_mut().save(None, &source_point("CANARY-RYW-ALPHA")).unwrap();
    host.label_content(src, ContentClass::SECURITY, ContentClass::NONE).unwrap();
    let high_label = host.trigger_label(high);
    let low_label = host.trigger_label(low);
    host.archive_mut().grant(&hostp, &high_label, Verb::Read, Scope::Node, src, None).unwrap();
    host.archive_mut().grant(&hostp, &low_label, Verb::Read, Scope::Node, src, None).unwrap();
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    now += 1;
    let changes = host.archive().poll_changes(&mut detector, &subs, now).expect("archive bound");
    let high_change = changes.iter().find(|c| c.subscriber == high).expect("high class-authorized signal");
    assert!(high_change.text.text().contains("CANARY-RYW-ALPHA"), "authorized consumer gets the canary once: {}", high_change.text.text());
    assert!(!changes.iter().any(|c| c.subscriber == low && c.text.text().contains("CANARY-RYW")), "low-class consumer never gets a sensitive change signal: {changes:?}");
    // Revoke the category credential; a fresh subscription poll (the host rebuilds
    // subscriptions from current principals) must not report any new canary.
    host.set_content_classes(high, ContentClass::NONE);
    let mut detector2 = ChangeDetector::new(SqlSource::new(|_| None));
    let query_program = SqlProgram::new(query).unwrap();
    detector2.source_mut().register("p05_ryw", query_program).unwrap();
    let subs2 = vec![make_sub(&host, high), make_sub(&host, low)];
    let _baseline2 = host.archive().poll_changes(&mut detector2, &subs2, now + 10).unwrap();
    let src2 = host.archive_mut().save(None, &source_point("CANARY-RYW-BRAVO")).unwrap();
    host.label_content(src2, ContentClass::SECURITY, ContentClass::NONE).unwrap();
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    let changes2 = host.archive().poll_changes(&mut detector2, &subs2, now + 20).unwrap();
    assert!(!changes2.iter().any(|c| c.text.text().contains("CANARY-RYW")), "revoked category never produces a sensitive RYw change: {changes2:?}");
    host.shutdown();
}

#[test]
fn host_config_validates_and_exposes_clearance_and_content_classes_in_the_plan() {
    let doc = json!({"model": model_section(), "kernel": {"slots": 8}, "tools": {"enabled": false}, "triggers": [external_trigger("ok", 2, &["security", "health"])]});
    let resolved = parse_doc(doc).resolve(NOW).expect("valid host credential fields");
    assert_eq!(resolved.triggers[0].clearance, 2);
    assert_eq!(resolved.triggers[0].content_classes, ContentClass::SECURITY | ContentClass::HEALTH);
    let bad_class = json!({"model": model_section(), "kernel": {"slots": 8}, "tools": {"enabled": false}, "triggers": [external_trigger("bad", 0, &["security", "military"])]});
    let errors = parse_doc(bad_class).resolve(NOW).expect_err("unknown class refused");
    assert!(errors.iter().any(|e| e.path == "triggers[0].content_classes[1]" && e.message.contains("unknown content class")), "{errors:?}");
    let huge = json!({"model": model_section(), "kernel": {"slots": 8}, "tools": {"enabled": false}, "triggers": [{"source":{"kind":"external","external":{"channel":"x"}},"input":{"blocks":[{"kind":"text","text":"x"}]},"clearance":256}]});
    let parsed = parse_doc(huge);
    let errors = parsed.resolve(NOW).expect_err("clearance above 255 refused");
    assert!(errors.iter().any(|e| e.path == "triggers[0]" && e.message.contains("host fields")), "{errors:?}");
}

fn labeled_anchor(host: &mut Host, transport: &ManualTransport, parent: Handle, now: &mut u64) -> (i64, Vec<i64>) {
    for text in ["old-one", "middle-two", "anchor-three"] {
        let reply = vec![TransportEvent::TextDelta(text.to_owned()), TransportEvent::Completed { usage: None }];
        assert!(deliver_scripted(host, transport, "m", now, Some(reply)).is_some(), "parent round {text} sends a request");
        host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    }
    let c3 = host.archive().head(Some(parent)).expect("parent round 3 head");
    let parent_chain = host.archive().chain(c3).unwrap();
    assert_eq!(parent_chain.len(), 4, "initial prefix + three parent commits: {parent_chain:?}");
    for id in &parent_chain {
        host.label_content(*id, ContentClass::SECURITY, ContentClass::NONE).unwrap();
        host.archive_mut().label(*id, None, Some(1)).unwrap();
    }
    host.set_content_classes(parent, ContentClass::SECURITY);
    host.set_clearance(parent, 1);
    let parent_who = host.archive().principal_for(parent, Ring::System).unwrap();
    assert!(host.archive().prefix_for(&parent_who, c3).is_ok(), "labeled parent with SECURITY+clearance1 may bind its source");
    (c3, parent_chain)
}

#[test]
fn rewind_gate_recovers_the_trimmed_prefix_before_the_first_child_commit() {
    struct StateDir(PathBuf);
    impl Drop for StateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = temp("trimmed-prefix").with_extension("state");
    std::fs::create_dir(&dir).unwrap();
    let state = StateDir(dir);
    let doc = json!({
        "model": model_section(), "kernel": {"slots": 12}, "tools": {"enabled": false},
        "triggers": [external_trigger("m", 0, &[])],
        "archive": {"mode": "durable", "path": state.0.join("archive.sqlite")},
        "checkpoint": {"mode": "durable", "path": state.0.join("state.json")}
    });
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot_planned(doc, transport.clone());
    let mut now = NOW + 1000;
    let (c3, _) = labeled_anchor(&mut host, &transport, handles[0], &mut now);
    let create = |channel: &str| {
        let patch = json!({
            "source": {"kind": "external", "external": {"channel": channel}},
            "input": {"blocks": [{"kind": "text", "text": channel}]},
            "lifecycle": {"renew_mode": "auto"},
            "context": {"follow": false, "rewind_gate": {"turns": 1}}
        });
        TransportEvent::FunctionArgsDone {
            call_id: channel.into(),
            name: "tg".into(),
            arguments: json!({"cmd": format!("new C{c3} {patch}")}).to_string(),
        }
    };
    let reply = vec![create("restricted"), create("allowed"), TransportEvent::Completed { usage: None }];
    assert!(deliver_scripted(&mut host, &transport, "m", &mut now, Some(reply)).is_some());
    assert_eq!(transport.requests().len(), 4, "only parent requests before restart");
    let middle = host.archive().node(c3).unwrap().unwrap().parent.unwrap();
    let bindings = host.harness_mut().drain_anchor_events();
    let trimmed = bindings.iter().filter(|event| matches!(
        event,
        hyperreactor_kernel::harness::AnchorEvent::Bound { node, prefix, trimmed: Some(_), .. }
            if *node == c3 && prefix.as_slice() == [middle]
    ));
    assert_eq!(trimmed.count(), 2, "both children start with just the middle segment");
    let restricted = host.harness().resolve("T2").unwrap();
    let allowed = host.harness().resolve("T3").unwrap();
    let config = host.config().clone();
    host.checkpoint_now().unwrap();
    drop(host);

    let transport = Arc::new(ManualTransport::default());
    let mut host = scripted_host(config, transport.clone());
    host.resume_recovered(restricted).unwrap();
    host.resume_recovered(allowed).unwrap();
    host.step(now);
    assert!(deliver_and_capture(&mut host, &transport, "restricted", &mut now).is_none());
    assert!(host.bus().snapshot(0).iter().any(|event| {
        event.trigger == Some(restricted)
            && event.kind == hyperreactor_kernel::obs::EventKind::RoundAborted
            && event.data["reason"].as_str().is_some_and(|r| r.contains("history prefix is not authorized"))
    }));
    host.set_content_classes(allowed, ContentClass::SECURITY);
    host.set_clearance(allowed, 1);
    let input = deliver_and_capture(&mut host, &transport, "allowed", &mut now).unwrap();
    assert_eq!(transport.requests().len(), 1);
    let who = host.archive().principal_for(allowed, Ring::System).unwrap();
    let can_read_anchor = host.archive().prefix_for(&who, c3).is_ok();
    // C3 itself was excluded at binding time. The one-turn gate also cut C1.
    let text = serde_json::to_string(&input).unwrap();
    let kept = ["old-one", "middle-two", "anchor-three"].map(|marker| text.matches(marker).count());
    assert_eq!(kept, [0, 1, 0], "only the retained segment reaches the model, anchor read={can_read_anchor}");
    assert!(!can_read_anchor, "recovery must not grant the child the original anchor");

    // The fixed prefix remains the same across commits. Its one-time Read
    // grant must not be issued again when that same child is restored.
    let payload = hyperreactor_kernel::host::recovery::build_payload(&host, now, 1).unwrap();
    let slot = payload.kernel.slots.iter().find(|slot| slot.slot == allowed.slot()).unwrap();
    let node = slot.recipe.as_ref().unwrap().prefix_node.unwrap();
    assert!(host.archive().prefix_for(&who, node).is_ok());
    host.checkpoint_now().unwrap();
    let checkpoint_path = state.0.join("state.json");
    let before_revoke = std::fs::read(&checkpoint_path).unwrap();
    assert!(host.archive_mut().revoke_reads_for(allowed) > 0);
    host.step(now);
    assert!(matches!(host.archive().prefix_for(&who, node), Err(ArchiveError::NotAuthorized)));
    let config = host.config().clone();
    host.checkpoint_now().unwrap();
    drop(host);

    // Try both the current checkpoint and one saved while access was live.
    // The archive stays at its latest revision in both cases.
    for older in [false, true] {
        if older {
            std::fs::write(&checkpoint_path, &before_revoke).unwrap();
        }
        let transport = Arc::new(ManualTransport::default());
        let mut host = scripted_host(config.clone(), transport.clone());
        host.resume_recovered(allowed).unwrap();
        let who = host.archive().principal_for(allowed, Ring::System).unwrap();
        assert_eq!(who.allowed_classes(), ContentClass::SECURITY);
        assert_eq!(who.clearance(), 1);
        assert!(matches!(host.archive().prefix_for(&who, node), Err(ArchiveError::NotAuthorized)));
        host.step(now);
        assert!(matches!(host.archive().prefix_for(&who, node), Err(ArchiveError::NotAuthorized)));
        assert!(deliver_and_capture(&mut host, &transport, "allowed", &mut now).is_none());
        assert!(transport.requests().is_empty(), "revoked child reached model, older={older}");
        assert!(host.bus().snapshot(0).iter().any(|event| {
            event.trigger == Some(allowed)
                && event.kind == hyperreactor_kernel::obs::EventKind::RoundAborted
                && event.data["reason"].as_str().is_some_and(|r| r.contains("history prefix is not authorized"))
        }));
    }
}

#[test]
fn rewind_gate_trimmed_root_and_children_inherit_classes_and_clearance_without_washing() {
    let doc = json!({"model": model_section(), "kernel": {"slots": 12}, "tools": {"enabled": false}, "triggers": [external_trigger("m", 0, &[])]});
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot_planned(doc, transport.clone());
    let parent = handles[0];
    let mut now = NOW + 1000;
    let (c3, parent_chain) = labeled_anchor(&mut host, &transport, parent, &mut now);
    let patch = |text: &str| {
        json!({
            "source": {"kind": "periodic", "period_ms": 1000},
            "limits": {"max_fires": 3, "expires_at_us": 900_000_000, "budget": {"rpm_class": "reserved"}},
            "input": {"blocks": [{"kind": "text", "text": text}]},
            "lifecycle": {"renew_mode": "auto"},
            "context": {"follow": false, "rewind_gate": {"turns": 1}}
        })
        .to_string()
    };
    let cmd_a = format!("new C{c3} {}", patch("trimmed default child"));
    let cmd_b = format!("new C{c3} {}", patch("trimmed authorized child"));
    assert_eq!(transport.requests().len(), 3);
    let reply = vec![
        TransportEvent::FunctionArgsDone { call_id: "c1".to_owned(), name: "tg".to_owned(), arguments: json!({"cmd": cmd_a}).to_string() },
        TransportEvent::FunctionArgsDone { call_id: "c2".to_owned(), name: "tg".to_owned(), arguments: json!({"cmd": cmd_b}).to_string() },
        TransportEvent::TextDelta("manager".to_owned()),
        TransportEvent::Completed { usage: None },
    ];
    assert!(deliver_scripted(&mut host, &transport, "m", &mut now, Some(reply)).is_some(), "parent round 4 sends");
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    for _ in 0..2000 {
        now += 1;
        host.step(now);
        if host.live_handles().len() >= 3 && host.archive().head(Some(parent)).is_some_and(|h| h != c3) { break; }
        std::thread::sleep(std::time::Duration::from_micros(20));
    }
    assert_eq!(transport.requests().len(), 4, "only the parent model request for round 4");
    let refused: Vec<_> = host.bus().snapshot(0).into_iter().filter(|e| e.kind == hyperreactor_kernel::obs::EventKind::Other("intent.refused".to_owned())).collect();
    assert!(refused.is_empty(), "both authorized parent tg new commands succeeded: {refused:?}");
    let child_a = host.harness().resolve("T2").expect("default trimmed child T2");
    let child_b = host.harness().resolve("T3").expect("authorized trimmed child T3");
    assert_ne!(child_a, parent);
    assert_ne!(child_b, parent);
    assert_ne!(child_a, child_b);
    let child_a_label = host.trigger_label(child_a);
    let child_b_label = host.trigger_label(child_b);
    let anchors = host.harness_mut().drain_anchor_events();
    let mut trimmed_seen = 0usize;
    for event in anchors {
        if let hyperreactor_kernel::harness::AnchorEvent::Bound { node, trimmed: Some(trim), .. } = event
            && node == c3
        {
            trimmed_seen += 1;
            assert_eq!(trim.gate, "turns");
            assert_eq!(trim.budget, 1);
            assert!(trim.before > trim.after, "the accumulated amount crossed the gate: {trim:?}");
            assert_eq!(trim.after, 1, "the turn gate left one kept segment: {trim:?}");
            assert!(!trim.cut.is_empty(), "the oldest segment was cut: {trim:?}");
        }
    }
    assert!(trimmed_seen >= 1, "binding C{c3} reported the accumulated rewind trim");
    let a_who = host.archive().principal_for(child_a, Ring::System).unwrap();
    assert_eq!(a_who.allowed_classes(), ContentClass::NONE, "new child keeps default no-category credentials");
    assert_eq!(a_who.clearance(), 0, "new child keeps default zero clearance");
    // Authorize only T3. T2 keeps default NONE/0 and must never send a model
    // request for the labeled trimmed prefix.
    host.set_content_classes(child_b, ContentClass::SECURITY);
    host.set_clearance(child_b, 1);
    let b_who = host.archive().principal_for(child_b, Ring::System).unwrap();
    let child_scripts = ["cut-child-one", "cut-child-two", "cut-child-three"];
    let mut handled_streams = transport.streams();
    let mut loops = 0usize;
    while transport.requests().len() < 7 && loops < 20_000 {
        loops += 1;
        now += 1_000;
        host.step(now);
        let streams = transport.streams();
        while handled_streams < streams && handled_streams < 7 {
            let text = child_scripts.get(handled_streams - 4).copied().unwrap_or_default();
            transport.complete_text(handled_streams, text);
            handled_streams += 1;
        }
        if handled_streams >= 7 && host.rounds().is_empty() && host.llm_rounds().is_empty() { break; }
        std::thread::sleep(std::time::Duration::from_micros(50));
    }
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    for _ in 0..300 {
        now += 1;
        host.step(now);
        if host.rounds().is_empty() && host.llm_rounds().is_empty() { break; }
        std::thread::sleep(std::time::Duration::from_micros(20));
    }
    host.archive_mut().await_writes(std::time::Duration::from_secs(2));
    let requests = transport.requests();
    assert_eq!(requests.len(), 7, "four parent rounds + three authorized child rounds; denied default child sends no request");
    // The committed prefix is stable; the host-generated volatile notice tail
    // (clock/Grace/aging, P01/P02) may change between rounds and is not part of
    // the cached prefix. Strip only those explicitly marked notice items.
    let stable_prefix = |input: &[Value]| -> String {
        let mut messages = input.to_vec();
        for message in &mut messages {
            if let Some(items) = message.get_mut("content").and_then(|content| content.as_array_mut()) {
                items.retain(|item| {
                    item.get("text").and_then(|text| text.as_str()).is_none_or(|text|
                        !text.contains("[HR_CLOCK]") && !text.contains("[TG_AGING]"))
                });
            }
        }
        serde_json::to_string(&messages).unwrap()
    };
    let first = stable_prefix(&requests[4].input);
    assert!(first.contains("middle-two"), "kept labeled content reaches only the authorized child: {first}");
    for excluded in ["old-one", "anchor-three", "manager", "cut-child-one", "cut-child-two"] {
        assert!(!first.contains(excluded), "trimmed fixed prefix must not contain {excluded}: {first}");
    }
    for request in &requests[4..7] {
        assert_eq!(stable_prefix(&request.input), first, "all three child rounds keep the stable trimmed fixed prefix outside volatile notices");
    }
    let events = host.bus().snapshot(0);
    assert!(events.iter().any(|e| e.trigger == Some(child_a) && e.kind == hyperreactor_kernel::obs::EventKind::RoundAborted && e.data["reason"].as_str().is_some_and(|r| r.contains("history prefix is not authorized"))), "default-credential child aborted before any model request");
    let (root_id, root, root_children, old_parent_nodes, root_items, anchor_items) = {
        let archive = host.harness_mut().archive_mut().unwrap();
        let rows = archive.select_as(&Principal::host(), &format!("SELECT id,parent FROM checkpoints WHERE trigger_id='{child_b_label}' ORDER BY id"), &[]).unwrap();
        assert_eq!(rows.len(), 3, "authorized child made three continuation commits: {rows:?}");
        let root_id = rows[0][1].as_i64().expect("trimmed root parent id");
        assert!(rows.iter().all(|row| row[1].as_i64() == Some(root_id)), "all three child commits parent the trimmed root: {rows:?}");
        let root = archive.node(root_id).unwrap().expect("trimmed root is saved");
        assert_eq!(root.parent, None, "trimmed root is self-contained");
        let mut child_nodes = Vec::new();
        for row in &rows {
            let node = archive.node(row[0].as_i64().unwrap()).unwrap().unwrap();
            child_nodes.push((node.content_classes, node.clearance));
        }
        let parent_nodes = parent_chain.iter().map(|id| {
            let node = archive.node(*id).unwrap().unwrap();
            (node.content_classes, node.clearance)
        }).collect::<Vec<_>>();
        let root_items = serde_json::to_string(&archive.load(root_id).unwrap().items().collect::<Vec<_>>()).unwrap();
        let anchor_items = serde_json::to_string(&archive.load(c3).unwrap().items().collect::<Vec<_>>()).unwrap();
        (root_id, root, child_nodes, parent_nodes, root_items, anchor_items)
    };
    assert_eq!(root.content_classes, ContentClass::SECURITY, "trimmed root inherits the labeled source union");
    assert_eq!(root.clearance, 1, "trimmed root inherits the source maximum clearance");
    assert!(root_children.iter().all(|(c, clearance)| *c == ContentClass::SECURITY && *clearance == 1), "child commits keep the same classes/clearance: {root_children:?}");
    assert!(old_parent_nodes.iter().all(|(c, clearance)| *c == ContentClass::SECURITY && *clearance == 1), "parent source chain stays labeled/untouched: {old_parent_nodes:?}");
    assert!(root_items.contains("middle-two") && !root_items.contains("old-one") && !root_items.contains("anchor-three"), "trimmed items keep only the middle source segment: {root_items}");
    assert!(anchor_items.contains("anchor-three") && anchor_items.contains("middle-two") && anchor_items.contains("old-one"), "original anchor node and older history remain inspectable: {anchor_items}");
    // Default credentials cannot load or prefix the trimmed labeled root; the
    // authorized child can, and also cannot read the original anchor.
    assert!(host.archive().prefix_for(&a_who, root_id).is_err(), "default child cannot prefix_for the trimmed labeled root");
    assert!(matches!(host.archive().prefix_for(&a_who, root_id), Err(ArchiveError::NotAuthorized)), "default child prefix denial is uniform NotAuthorized");
    let load_default = host.harness_mut().archive_mut().unwrap().load_for(&a_who, root_id);
    assert!(matches!(load_default, Err(HistoryError::Denied)), "default child load_for(trimmed root) is denied: {load_default:?}");
    assert!(host.archive().prefix_for(&b_who, root_id).is_ok(), "authorized child reads the trimmed labeled root");
    assert!(host.harness_mut().archive_mut().unwrap().load_for(&b_who, root_id).is_ok(), "authorized child load_for succeeds");
    assert!(matches!(host.archive().prefix_for(&b_who, c3), Err(ArchiveError::NotAuthorized)), "authorized child cannot bypass to the original sensitive anchor");
    // No commits were made by the denied default child.
    let default_rows = host.harness_mut().archive_mut().unwrap().select_as(&Principal::host(), &format!("SELECT id FROM checkpoints WHERE trigger_id='{child_a_label}'"), &[]).unwrap();
    assert!(default_rows.is_empty(), "denied default child committed nothing: {default_rows:?}");
    host.shutdown();
}
