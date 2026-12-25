//! PHASE122 real-process tests for explicit host-only P05 privacy operator CLI.
#![cfg(feature = "sqlite")]
use hyperreactor_kernel::{
    history::{Archive, ContentClass, Principal, Verb, Scope},
    inference::Protocol,
    prompt::CachePoint,
};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::{Command, Output}, sync::Arc, time::SystemTime};

fn unique(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("hr-phase122-{tag}-{}-{}", std::process::id(), SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let _ = fs::remove_dir_all(&d); fs::create_dir_all(&d).unwrap(); d
}
fn point(items: Vec<Value>) -> Arc<CachePoint> {
    CachePoint::committed(items, vec![hyperreactor_kernel::harness::schema()], Protocol::Functions).unwrap()
}
fn mixed_point(public: &str, secret: &str) -> Arc<CachePoint> {
    point(vec![json!({"role":"system","content":"stable system"}), json!({"role":"user","content":public}), json!({"role":"user","content":secret}), json!({"role":"assistant","content":"tail-public"})])
}
fn run(args: &[String]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hr-host")).arg("privacy").args(args).output().expect("spawn real hr-host privacy process")
}
fn json_body(bytes: &[u8]) -> Value {
    let text = std::str::from_utf8(bytes).expect("utf8 CLI output");
    let start = text.find('{').expect("JSON body in CLI output");
    serde_json::from_str(&text[start..]).expect("parse CLI typed JSON")
}
fn success(out: &Output, operation: &str) -> Value {
    assert_eq!(out.status.code(), Some(0), "expected success: stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.stderr.is_empty(), "successful privacy CLI writes no stderr");
    let body = json_body(&out.stdout); assert_eq!(body["ok"], json!(true)); assert_eq!(body["operation"], json!(operation)); body
}
fn fail(out: &Output, code: &str) -> Value {
    assert_eq!(out.status.code(), Some(2), "expected typed failclosed rejection: stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty(), "rejected privacy CLI must not print partial content/summary");
    let body = json_body(&out.stderr); assert_eq!(body["ok"], json!(false)); assert_eq!(body["error"]["code"], json!(code), "{body}"); assert!(body["error"]["message"].is_string()); body
}
fn args(v: &[&str]) -> Vec<String> { v.iter().map(|s| (*s).to_owned()).collect() }

#[test]
fn real_process_explicit_labels_projection_sanitized_show_and_durable_restart() {
    let dir = unique("privacy"); let path = dir.join("archive.sqlite"); let path_text = path.to_string_lossy().into_owned();
    let public = "PUBLIC-ITEM-ALPHA"; let secret = "AAAAAAAAAAAAAAAA"; let marker = "[PHASE122-REDACTED-ITEM]"; let marker_allowed = "[PHASE122-EXPLICIT-PRIVACY-KEPT]";
    let (mixed, label_node) = {
        let mut db = Archive::open(&path).unwrap(); let host = Principal::host();
        let mixed = db.save(&mixed_point(public, secret)).unwrap();
        let other = db.save(&point(vec![json!({"role":"user","content":"LABEL-NODE-PRIVATE-ONLY"})])).unwrap();
        db.grant(&host, "low", Verb::Read, Scope::Node, mixed, None).unwrap();
        (mixed, other)
    };
    let digest0 = Archive::open(&path).unwrap().digest().unwrap();

    // 1. Explicit node label through a real process; durable audit and narrow metadata output.
    let out = run(&args(&["label-node", &path_text, &label_node.to_string(), "--add", "security"]));
    let body = success(&out, "label-node");
    assert_eq!(body["node"], json!(label_node)); assert_eq!(body["before"], json!([])); assert_eq!(body["added"], json!(["security"])); assert_eq!(body["after"], json!(["security"]));
    let raw = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!raw.contains("LABEL-NODE-PRIVATE-ONLY") && !raw.contains("stable system") && !raw.contains(public), "label-node summary has no items/raw text: {raw}");
    { let db = Archive::open(&path).unwrap(); let info = db.node(label_node).unwrap().unwrap(); assert_eq!(info.content_classes, ContentClass::SECURITY); let audits = db.content_label_audit().unwrap(); assert!(audits.iter().any(|a| a.node == label_node && a.kind == "label" && a.after == ContentClass::SECURITY && a.actor == "host")); }

    // 2. Explicit leaf item label: first call inherits node union into all rows, then privacy on pos2 only.
    let out = run(&args(&["label-item", &path_text, &mixed.to_string(), "2", "--add", "privacy"]));
    let body = success(&out, "label-item");
    assert_eq!(body["node"], json!(mixed)); assert_eq!(body["pos"], json!(2)); assert_eq!(body["before"], json!([])); assert_eq!(body["after"], json!(["privacy"]));
    let raw = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!raw.contains(secret) && !raw.contains(public) && !raw.contains("stable system"), "label-item output only label names, no item text: {raw}");
    { let db = Archive::open(&path).unwrap(); assert_eq!(db.item_content_labels(mixed).unwrap(), vec![(0, ContentClass::NONE), (1, ContentClass::NONE), (2, ContentClass::PRIVACY), (3, ContentClass::NONE)]); let info = db.node(mixed).unwrap().unwrap(); assert_eq!(info.content_classes, ContentClass::PRIVACY, "node union lower bound raised by explicit item label"); }

    // 3. Explicit conservative projection with allowed NONE. Process output is metadata only.
    let out = run(&args(&["project-visible", &path_text, &mixed.to_string(), "--allowed", "none", "--marker", marker]));
    let body = success(&out, "project-visible"); let projection = body["projection"].as_i64().expect("new projection id");
    assert_eq!(body["source"], json!(mixed)); assert_eq!(body["allowed"], json!([])); assert_eq!(body["source_content_classes"], json!(["privacy"])); assert_eq!(body["projection_content_classes"], json!([])); assert_eq!(body["projection_clearance"], json!(0)); assert!(body["projection_parent"].is_null());
    let raw = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    for forbidden in [secret, public, marker, "stable system", "tail-public"] { assert!(!raw.contains(forbidden), "project-visible summary must not echo source/marker/content {forbidden}: {raw}"); }

    // 4. show-projection is the only content output and only for durable host projection proof + explicit allowed mask.
    let out = run(&args(&["show-projection", &path_text, &projection.to_string(), "--allowed", "none"]));
    let shown = success(&out, "show-projection");
    assert_eq!(shown["node"], json!(projection)); assert_eq!(shown["allowed"], json!([])); assert_eq!(shown["content_classes"], json!([]));
    let items = shown["items"].as_array().expect("sanitized items array"); let text = serde_json::to_string(items).unwrap();
    assert!(text.contains(public) && text.contains(marker) && text.contains("tail-public") && text.contains("stable system"), "public labeled items kept and marker explicitly inserted: {text}");
    assert!(!text.contains(secret), "sensitive privacy-labeled item replaced conservatively, raw canary absent: {text}");
    assert!(out.stderr.is_empty());

    // Durable state/restart: a fresh Archive open and fresh CLI process see labels/audit/projection; source unchanged.
    {
        let db = Archive::open(&path).unwrap(); let info = db.node(mixed).unwrap().unwrap(); assert_eq!(info.content_classes, ContentClass::PRIVACY, "source label remains");
        let source = serde_json::to_string(&db.load(mixed).unwrap().items().collect::<Vec<_>>()).unwrap(); assert!(source.contains(secret) && source.contains(public), "source untouched and still contains its raw items");
        let pinfo = db.node(projection).unwrap().unwrap(); assert_eq!((pinfo.parent, pinfo.edited_from, pinfo.clearance, pinfo.content_classes), (None, Some(mixed), 0, ContentClass::NONE));
        let pjson = serde_json::to_string(&db.load(projection).unwrap().items().collect::<Vec<_>>()).unwrap(); assert!(pjson.contains(public) && pjson.contains(marker) && !pjson.contains(secret), "stored projection is self-contained/sanitized: {pjson}");
        let audits = db.content_label_audit().unwrap(); assert!(audits.iter().any(|a| a.node == projection && a.kind == "projection" && a.actor == "host" && a.after == ContentClass::NONE));
    }
    let out2 = run(&args(&["show-projection", &path_text, &projection.to_string(), "--allowed", "none"])); let shown2 = success(&out2, "show-projection"); assert_eq!(shown2, shown, "new process sees same durable sanitized projection");

    // 5. Explicit operator may keep privacy-labeled content; projection class reflects kept labels. Without allowed coverage show refuses and emits nothing.
    let out = run(&args(&["project-visible", &path_text, &mixed.to_string(), "--allowed", "privacy", "--marker", marker_allowed])); let kept = success(&out, "project-visible"); let kept_id = kept["projection"].as_i64().unwrap(); assert_eq!(kept["projection_content_classes"], json!(["privacy"]));
    let out = run(&args(&["show-projection", &path_text, &kept_id.to_string(), "--allowed", "none"])); let err = fail(&out, "class_not_allowed"); let stderr = String::from_utf8_lossy(&out.stderr); assert!(!stderr.contains(secret) && !stderr.contains(marker_allowed) && !stderr.contains(public), "refusal leaks no content: {stderr}"); assert_eq!(err["ok"], json!(false));
    let out = run(&args(&["show-projection", &path_text, &kept_id.to_string(), "--allowed", "privacy"])); let authorized = success(&out, "show-projection"); let authorized_text = serde_json::to_string(&authorized["items"]).unwrap(); assert!(authorized_text.contains(secret) && authorized_text.contains(public), "explicit allowed privacy policy may read retained labeled content: {authorized_text}");

    // 6. Raw nodes/ordinary edits are not showable even to host CLI; unlabeled views never auto-project.
    for raw_node in [mixed, label_node] {
        let out = run(&args(&["show-projection", &path_text, &raw_node.to_string(), "--allowed", "security,privacy,health"])); let _ = fail(&out, "not_projection"); let stderr = String::from_utf8_lossy(&out.stderr); assert!(!stderr.contains(secret) && !stderr.contains("LABEL-NODE-PRIVATE-ONLY") && !stderr.contains(public), "not_projection leaks nothing: {stderr}");
    }
    let digest_before_unlabeled = Archive::open(&path).unwrap().digest().unwrap();
    let out = run(&args(&["project-visible", &path_text, &label_node.to_string(), "--allowed", "none", "--marker", "[NO-AUTO]"])); let _ = fail(&out, "invalid_or_unlabeled"); assert!(out.stdout.is_empty());
    assert_eq!(Archive::open(&path).unwrap().digest().unwrap(), digest_before_unlabeled, "unlabeled node is never auto-projected and failed command writes nothing (digest unchanged)");

    // 7. Invalid explicit category/flag/missing marker fail closed, typed/no raw echo/no mutation.
    let out = run(&args(&["label-node", &path_text, &label_node.to_string(), "--add", "pii_guess"])); let _ = fail(&out, "invalid_argument"); let stderr = String::from_utf8_lossy(&out.stderr); assert!(!stderr.contains("pii_guess") && !stderr.contains(&path_text), "fixed error echoes no user input/path: {stderr}");
    let out = run(&args(&["project-visible", &path_text, &mixed.to_string(), "--allowed", "privacy"])); let _ = fail(&out, "invalid_argument");
    assert_eq!(Archive::open(&path).unwrap().digest().unwrap(), digest_before_unlabeled, "invalid explicit commands do not mutate archive");
    assert_ne!(Archive::open(&path).unwrap().digest().unwrap(), digest0, "valid explicit CLI operations did durably change label/projection evidence");
    let _ = fs::remove_dir_all(&dir);
}
