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

#[test]
fn documented_cli_failures_are_typed_silent_and_leave_the_archive_unchanged() {
    let dir = unique("privacy-edges");
    let path = dir.join("archive.sqlite");
    let path_text = path.to_string_lossy().into_owned();
    let canary = "SECRET-CLI-CANARY-0741";
    let node = {
        let mut db = Archive::open(&path).unwrap();
        let host = Principal::host();
        let node = db
            .save(&point(vec![json!({"role": "user", "content": canary})]))
            .unwrap();
        db.grant(&host, "low", Verb::Read, Scope::Node, node, None)
            .unwrap();
        node
    };
    let node_text = node.to_string();
    let missing = dir.join("missing.sqlite").to_string_lossy().into_owned();
    let empty = dir.join("empty.sqlite");
    fs::write(&empty, []).unwrap();
    let empty_text = empty.to_string_lossy().into_owned();
    let digest0 = Archive::open(&path).unwrap().digest().unwrap();
    let marker_canary = "MARKER-CLI-CANARY-9931";
    let overlong_marker = format!("{marker_canary}{}", "x".repeat(1024));
    let path_text = path_text.as_str();
    let node_text = node_text.as_str();
    let missing_text = missing.as_str();
    let empty_text = empty_text.as_str();
    let overlong = overlong_marker.as_str();
    let assert_rejected = |arguments: &[String], code: &str, operation: &str| {
        let out = run(arguments);
        let body = fail(&out, code);
        assert_eq!(body["operation"], json!(operation));
        let visible = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !visible.contains(canary),
            "error must not echo archive content: {visible}"
        );
        assert!(
            !visible.contains(path_text)
                && !visible.contains(missing_text)
                && !visible.contains(empty_text),
            "error must not echo an archive path: {visible}"
        );
        assert!(
            !visible.contains(marker_canary),
            "error must not echo marker text: {visible}"
        );
    };
    assert_rejected(&args(&[]), "invalid_argument", "privacy");
    assert_rejected(
        &args(&["bogus", path_text, node_text]),
        "invalid_argument",
        "privacy",
    );
    for bad_node in ["0", "-1", "abc"] {
        assert_rejected(
            &args(&["label-node", path_text, bad_node, "--add", "security"]),
            "invalid_argument",
            "label-node",
        );
    }
    for bad in [
        vec!["label-node"],
        vec!["label-node", path_text, node_text],
        vec!["label-node", path_text, node_text, "--add", "none"],
        vec![
            "label-node",
            path_text,
            node_text,
            "--add",
            "security",
            "--add",
            "privacy",
        ],
        vec![
            "label-node",
            path_text,
            node_text,
            "--add",
            "security",
            "--bogus",
        ],
        vec![
            "label-node",
            path_text,
            node_text,
            "--add",
            "security",
            "--remove",
        ],
    ] {
        assert_rejected(&args(&bad), "invalid_argument", "label-node");
    }
    for bad in [
        vec!["label-item", path_text, node_text],
        vec!["label-item", path_text, node_text, "-1", "--add", "privacy"],
        vec![
            "label-item",
            path_text,
            node_text,
            "abc",
            "--add",
            "privacy",
        ],
        vec![
            "label-item",
            path_text,
            node_text,
            "0",
            "--add",
            "privacy",
            "--add",
            "health",
        ],
    ] {
        assert_rejected(&args(&bad), "invalid_argument", "label-item");
    }
    for bad in [
        vec!["project-visible", path_text, node_text, "--allowed", "none"],
        vec![
            "project-visible",
            path_text,
            node_text,
            "--marker",
            marker_canary,
        ],
        vec![
            "project-visible",
            path_text,
            node_text,
            "--allowed",
            "none",
            "--marker",
            "",
        ],
        vec![
            "project-visible",
            path_text,
            node_text,
            "--allowed",
            "none",
            "--marker",
            overlong,
        ],
        vec![
            "project-visible",
            path_text,
            node_text,
            "--allowed",
            "none",
            "--allowed",
            "privacy",
            "--marker",
            marker_canary,
        ],
        vec![
            "project-visible",
            path_text,
            node_text,
            "--allowed",
            "none",
            "--marker",
            marker_canary,
            "--extra",
            "x",
        ],
        vec![
            "project-visible",
            path_text,
            node_text,
            "--allowed",
            "none",
            "--marker",
        ],
        vec![
            "project-visible",
            path_text,
            node_text,
            "--allowed",
            "pii_guess",
            "--marker",
            marker_canary,
        ],
    ] {
        assert_rejected(&args(&bad), "invalid_argument", "project-visible");
    }
    for bad in [
        vec!["show-projection", path_text, node_text],
        vec![
            "show-projection",
            path_text,
            node_text,
            "--allowed",
            "none",
            "--allowed",
            "privacy",
        ],
        vec![
            "show-projection",
            path_text,
            node_text,
            "--allowed",
            "privacy",
            "--raw",
            "1",
        ],
        vec![
            "show-projection",
            path_text,
            node_text,
            "--allowed",
            "pii_guess",
        ],
    ] {
        assert_rejected(&args(&bad), "invalid_argument", "show-projection");
    }
    assert_rejected(
        &args(&["label-node", missing_text, node_text, "--add", "security"]),
        "archive_unavailable",
        "label-node",
    );
    assert!(
        !std::path::Path::new(missing_text).exists(),
        "missing archive path must not be created"
    );
    assert_rejected(
        &args(&["label-node", empty_text, node_text, "--add", "security"]),
        "archive_unavailable",
        "label-node",
    );
    assert_eq!(
        fs::metadata(&empty).unwrap().len(),
        0,
        "empty archive target is never initialized"
    );
    for (bad, code) in [
        (
            vec!["label-node", path_text, "999999", "--add", "security"],
            "node_not_found",
        ),
        (
            vec!["label-item", path_text, "999999", "0", "--add", "security"],
            "archive_error",
        ),
        (
            vec![
                "project-visible",
                path_text,
                "999999",
                "--allowed",
                "none",
                "--marker",
                marker_canary,
            ],
            "node_not_found",
        ),
        (
            vec!["show-projection", path_text, "999999", "--allowed", "none"],
            "node_not_found",
        ),
    ] {
        assert_rejected(&args(&bad), code, bad[0]);
    }
    assert_eq!(
        Archive::open(&path).unwrap().digest().unwrap(),
        digest0,
        "all rejected argument/lookup paths leave archive logical state untouched"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn privacy_cli_lowering_keeps_item_lower_bound_and_projection_refuses_protected_or_unpaired() {
    let dir = unique("privacy-lowering-refusals");
    let path = dir.join("archive.sqlite");
    let path_text = path.to_string_lossy().into_owned();
    let canary = "SECRET-LOWERING-CANARY-5512";
    let marker = "MARKER-LOWERING-CANARY-7719";
    let (mixed, sensitive_system, broken_pair) = {
        let mut db = Archive::open(&path).unwrap();
        let host = Principal::host();
        let mixed = db.save(&mixed_point("PUBLIC-LOWERING", canary)).unwrap();
        db.grant(&host, "low", Verb::Read, Scope::Node, mixed, None)
            .unwrap();
        let system = db
            .save(&point(vec![
                json!({"role": "system", "content": "SYSTEM-PROTECTED-CANARY"}),
                json!({"role": "user", "content": canary}),
            ]))
            .unwrap();
        let pair = db
            .save(&point(vec![
                json!({"type": "function_call", "call_id": "one", "name": "demo"}),
                json!({"type": "function_call_output", "call_id": "one", "output": "OUTPUT-CANARY-8834"}),
            ]))
            .unwrap();
        (mixed, system, pair)
    };
    let mixed_text = mixed.to_string();
    let system_text = sensitive_system.to_string();
    let pair_text = broken_pair.to_string();

    // 1. --add and --remove naming the same category: remove wins and the durable audit records both masks.
    let out = run(&args(&[
        "label-node",
        &path_text,
        &mixed_text,
        "--add",
        "security",
        "--remove",
        "security",
    ]));
    let body = success(&out, "label-node");
    assert_eq!(body["before"], json!([]));
    assert_eq!(body["added"], json!(["security"]));
    assert_eq!(body["removed"], json!(["security"]));
    assert_eq!(body["after"], json!([]));
    {
        let db = Archive::open(&path).unwrap();
        let audits = db.content_label_audit().unwrap();
        let last = audits
            .iter()
            .rev()
            .find(|a| a.node == mixed && a.kind == "label")
            .expect("label-node wrote a durable audit row");
        assert_eq!(last.after, ContentClass::NONE);
        assert_eq!(last.actor, "host");
    }

    // 2. An explicit item label raises the node union; node removal cannot lower below it.
    let out = run(&args(&[
        "label-item",
        &path_text,
        &mixed_text,
        "2",
        "--add",
        "privacy",
    ]));
    let body = success(&out, "label-item");
    assert_eq!(body["before"], json!([]));
    assert_eq!(body["after"], json!(["privacy"]));
    let out = run(&args(&[
        "label-node",
        &path_text,
        &mixed_text,
        "--remove",
        "privacy",
    ]));
    let body = success(&out, "label-node");
    assert_eq!(body["before"], json!(["privacy"]));
    assert_eq!(body["removed"], json!(["privacy"]));
    assert_eq!(body["after"], json!(["privacy"]));
    {
        let db = Archive::open(&path).unwrap();
        assert_eq!(
            db.item_content_labels(mixed).unwrap()[2],
            (2, ContentClass::PRIVACY)
        );
        let audits = db.content_label_audit().unwrap();
        let last = audits
            .iter()
            .rev()
            .find(|a| a.node == mixed && a.kind == "label")
            .unwrap();
        assert_eq!(last.after, ContentClass::PRIVACY);
    }
    // Clearing the item label does not lower the node either; the next explicit node removal does.
    let out = run(&args(&[
        "label-item",
        &path_text,
        &mixed_text,
        "2",
        "--remove",
        "privacy",
    ]));
    let body = success(&out, "label-item");
    assert_eq!(body["before"], json!(["privacy"]));
    assert_eq!(body["removed"], json!(["privacy"]));
    assert_eq!(body["after"], json!([]));
    {
        let db = Archive::open(&path).unwrap();
        assert_eq!(
            db.node(mixed).unwrap().unwrap().content_classes,
            ContentClass::PRIVACY
        );
    }
    let out = run(&args(&[
        "label-node",
        &path_text,
        &mixed_text,
        "--remove",
        "privacy",
    ]));
    let body = success(&out, "label-node");
    assert_eq!(body["after"], json!([]));

    // 3. A sensitive system item is Protected when --allowed does not cover its label.
    let out = run(&args(&[
        "label-item",
        &path_text,
        &system_text,
        "0",
        "--add",
        "security",
    ]));
    let body = success(&out, "label-item");
    assert_eq!(body["after"], json!(["security"]));
    let digest_before = Archive::open(&path).unwrap().digest().unwrap();
    let out = run(&args(&[
        "project-visible",
        &path_text,
        &system_text,
        "--allowed",
        "none",
        "--marker",
        marker,
    ]));
    let err = fail(&out, "protected");
    assert_eq!(err["operation"], json!("project-visible"));
    let visible = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for forbidden in [
        canary,
        "SYSTEM-PROTECTED-CANARY",
        marker,
        path_text.as_str(),
    ] {
        assert!(
            !visible.contains(forbidden),
            "protected refusal must not echo content, marker or path: {visible}"
        );
    }

    assert_eq!(
        Archive::open(&path).unwrap().digest().unwrap(),
        digest_before,
        "protected refusal leaves no projection node or audit behind"
    );

    // 4. A labeled tool pair whose output is redacted while its call is kept fails closed as Unpaired.
    let out = run(&args(&[
        "label-item",
        &path_text,
        &pair_text,
        "1",
        "--add",
        "security",
    ]));
    let body = success(&out, "label-item");
    assert_eq!(body["after"], json!(["security"]));
    let digest_before_unpaired = Archive::open(&path).unwrap().digest().unwrap();
    let out = run(&args(&[
        "project-visible",
        &path_text,
        &pair_text,
        "--allowed",
        "none",
        "--marker",
        marker,
    ]));
    let err = fail(&out, "unpaired");
    assert_eq!(err["operation"], json!("project-visible"));
    let visible = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for forbidden in [canary, "OUTPUT-CANARY-8834", marker, path_text.as_str()] {
        assert!(
            !visible.contains(forbidden),
            "unpaired refusal must not echo content, marker or path: {visible}"
        );
    }
    assert_eq!(
        Archive::open(&path).unwrap().digest().unwrap(),
        digest_before_unpaired,
        "unpaired refusal leaves no projection node or audit behind"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn privacy_marker_and_compound_allowed_enforce_documented_boundaries() {
    let dir = unique("privacy-marker-boundary");
    let path = dir.join("archive.sqlite");
    let path_text = path.to_string_lossy().into_owned();
    let source = {
        let mut db = Archive::open(&path).unwrap();
        let host = Principal::host();
        let source = db
            .save(&point(vec![
                json!({"role": "user", "content": "SECURITY-ITEM-3101"}),
                json!({"role": "user", "content": "PRIVACY-ITEM-3102"}),
                json!({"role": "user", "content": "HEALTH-ITEM-3103"}),
                json!({"role": "user", "content": "PUBLIC-ITEM-3104"}),
            ]))
            .unwrap();
        db.grant(&host, "low", Verb::Read, Scope::Node, source, None)
            .unwrap();
        source
    };
    let source_text = source.to_string();
    for (pos, category) in ["security", "privacy", "health"].into_iter().enumerate() {
        let out = run(&args(&[
            "label-item",
            &path_text,
            &source_text,
            &pos.to_string(),
            "--add",
            category,
        ]));
        let body = success(&out, "label-item");
        assert_eq!(body["after"], json!([category]));
    }
    {
        let db = Archive::open(&path).unwrap();
        assert_eq!(
            db.item_content_labels(source).unwrap(),
            vec![
                (0, ContentClass::SECURITY),
                (1, ContentClass::PRIVACY),
                (2, ContentClass::HEALTH),
                (3, ContentClass::NONE),
            ]
        );
        assert_eq!(
            db.node(source).unwrap().unwrap().content_classes,
            ContentClass::SECURITY | ContentClass::PRIVACY | ContentClass::HEALTH
        );
    }

    // The explicit marker is bounded in UTF-8 bytes: just over 1024 ASCII
    // bytes and a 1026-byte multibyte value are rejected without mutation.
    let over_ascii = "a".repeat(1024) + "b";
    assert_eq!(over_ascii.len(), 1025);
    let over_multibyte = "é".repeat(513);
    assert_eq!(over_multibyte.len(), 1026);
    let digest_before = Archive::open(&path).unwrap().digest().unwrap();
    for over in [&over_ascii, &over_multibyte] {
        let out = run(&args(&[
            "project-visible",
            &path_text,
            &source_text,
            "--allowed",
            "security,privacy",
            "--marker",
            over,
        ]));
        let err = fail(&out, "invalid_argument");
        assert_eq!(err["operation"], json!("project-visible"));
        let visible = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !visible.contains(over.as_str()) && !visible.contains("é"),
            "rejected marker must not be echoed: {visible}"
        );
    }
    assert_eq!(
        Archive::open(&path).unwrap().digest().unwrap(),
        digest_before,
        "over-limit markers are rejected before any archive mutation"
    );

    // Exactly 1024 UTF-8 bytes is accepted; compound --allowed keeps only
    // items whose labels are covered and redacts the rest with the marker.
    let marker_exact = format!("MARKER-EXACT-{}", "m".repeat(1024 - "MARKER-EXACT-".len()));
    assert_eq!(marker_exact.len(), 1024);
    let out = run(&args(&[
        "project-visible",
        &path_text,
        &source_text,
        "--allowed",
        "security,privacy",
        "--marker",
        &marker_exact,
    ]));
    let body = success(&out, "project-visible");
    let projection = body["projection"].as_i64().expect("projection id");
    assert_eq!(body["source"], json!(source));
    assert_eq!(body["allowed"], json!(["security", "privacy"]));
    assert_eq!(
        body["source_content_classes"],
        json!(["security", "privacy", "health"])
    );
    assert_eq!(
        body["projection_content_classes"],
        json!(["security", "privacy"])
    );
    assert_eq!(body["projection_clearance"], json!(0));
    assert!(body["projection_parent"].is_null());
    let raw = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for forbidden in [
        "SECURITY-ITEM-3101",
        "PRIVACY-ITEM-3102",
        "HEALTH-ITEM-3103",
        "PUBLIC-ITEM-3104",
        marker_exact.as_str(),
        path_text.as_str(),
    ] {
        assert!(
            !raw.contains(forbidden),
            "project-visible summary must not echo content, marker or path {forbidden}: {raw}"
        );
    }

    let out = run(&args(&[
        "show-projection",
        &path_text,
        &projection.to_string(),
        "--allowed",
        "security,privacy",
    ]));
    let shown = success(&out, "show-projection");
    assert_eq!(shown["node"], json!(projection));
    assert_eq!(shown["allowed"], json!(["security", "privacy"]));
    assert_eq!(shown["content_classes"], json!(["security", "privacy"]));
    let items = shown["items"].as_array().expect("shown items");
    assert_eq!(items.len(), 4);
    assert_eq!(
        items[0],
        json!({"role": "user", "content": "SECURITY-ITEM-3101"})
    );
    assert_eq!(
        items[1],
        json!({"role": "user", "content": "PRIVACY-ITEM-3102"})
    );
    assert_eq!(items[2], json!({"role": "user", "content": marker_exact}));
    assert_eq!(
        items[3],
        json!({"role": "user", "content": "PUBLIC-ITEM-3104"})
    );
    let shown_text = serde_json::to_string(items).unwrap();
    assert!(
        !shown_text.contains("HEALTH-ITEM-3103"),
        "uncovered health item is redacted: {shown_text}"
    );

    // A narrower policy cannot read the private projection; a wider one can.
    let digest_before_narrow = Archive::open(&path).unwrap().digest().unwrap();
    let out = run(&args(&[
        "show-projection",
        &path_text,
        &projection.to_string(),
        "--allowed",
        "security",
    ]));
    let err = fail(&out, "class_not_allowed");
    assert_eq!(err["operation"], json!("show-projection"));
    let stderr = String::from_utf8_lossy(&out.stderr);
    for forbidden in [
        "SECURITY-ITEM-3101",
        "PRIVACY-ITEM-3102",
        "PUBLIC-ITEM-3104",
        marker_exact.as_str(),
    ] {
        assert!(
            !stderr.contains(forbidden),
            "class_not_allowed refusal must not leak content: {stderr}"
        );
    }
    assert_eq!(
        Archive::open(&path).unwrap().digest().unwrap(),
        digest_before_narrow
    );
    let out = run(&args(&[
        "show-projection",
        &path_text,
        &projection.to_string(),
        "--allowed",
        "security,privacy,health",
    ]));
    let wider = success(&out, "show-projection");
    assert_eq!(wider["allowed"], json!(["security", "privacy", "health"]));
    assert_eq!(wider["items"], shown["items"]);

    // A multibyte marker of exactly 1024 bytes (512 two-byte chars) is also accepted.
    let marker_multibyte = "é".repeat(512);
    assert_eq!(marker_multibyte.len(), 1024);
    let out = run(&args(&[
        "project-visible",
        &path_text,
        &source_text,
        "--allowed",
        "none",
        "--marker",
        &marker_multibyte,
    ]));
    let body = success(&out, "project-visible");
    let projection_none = body["projection"].as_i64().expect("none projection id");
    assert_eq!(body["allowed"], json!([]));
    assert_eq!(body["projection_content_classes"], json!([]));
    assert_eq!(body["projection_clearance"], json!(0));
    let out = run(&args(&[
        "show-projection",
        &path_text,
        &projection_none.to_string(),
        "--allowed",
        "none",
    ]));
    let shown = success(&out, "show-projection");
    assert_eq!(shown["content_classes"], json!([]));
    let items = shown["items"].as_array().expect("shown none items");
    assert_eq!(items.len(), 4);
    assert_eq!(
        items[0],
        json!({"role": "user", "content": marker_multibyte})
    );
    assert_eq!(
        items[1],
        json!({"role": "user", "content": marker_multibyte})
    );
    assert_eq!(
        items[2],
        json!({"role": "user", "content": marker_multibyte})
    );
    assert_eq!(
        items[3],
        json!({"role": "user", "content": "PUBLIC-ITEM-3104"})
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn show_projection_rejects_ordinary_edit_stale_class_and_raised_clearance() {
    use hyperreactor_kernel::history::Op;

    let dir = unique("privacy-proof");
    let path = dir.join("archive.sqlite");
    let path_text = path.to_string_lossy().into_owned();
    let source_canary = "RAW-PROOF-CANARY-6401";
    let edit_canary = "EDIT-PROOF-CANARY-6402";
    let projection_canary = "PROJECTION-PROOF-CANARY-6403";
    let marker = "[PROOF-MARKER-6404]";
    let (raw_source, ordinary_edit, projection) = {
        let mut db = Archive::open(&path).unwrap();
        let host = Principal::host();
        let raw_source = db
            .save(&point(vec![
                json!({"role": "user", "content": source_canary}),
            ]))
            .unwrap();
        let ordinary_edit = db
            .edit(raw_source, &[Op::Edit(1, edit_canary.to_owned())])
            .unwrap();
        let projection_source = db
            .save(&point(vec![
                json!({"role": "user", "content": projection_canary}),
            ]))
            .unwrap();
        db.grant(
            &host,
            "low",
            Verb::Read,
            Scope::Node,
            projection_source,
            None,
        )
        .unwrap();
        db.label_item(
            &host,
            projection_source,
            0,
            ContentClass::SECURITY,
            ContentClass::NONE,
        )
        .unwrap();
        let projection = db
            .project_visible(&host, projection_source, ContentClass::NONE, marker)
            .unwrap();
        (raw_source, ordinary_edit, projection)
    };
    let edited = Archive::open(&path)
        .unwrap()
        .node(ordinary_edit)
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            edited.parent,
            edited.edited_from,
            edited.clearance,
            edited.content_classes
        ),
        (None, Some(raw_source), 0, ContentClass::NONE),
        "an ordinary edit has the same root metadata shape as a projection"
    );
    let audits = Archive::open(&path).unwrap().content_label_audit().unwrap();
    assert!(
        !audits.iter().any(|a| a.node == ordinary_edit),
        "an ordinary edit records edit_index evidence, never a projection audit row"
    );

    let digest = Archive::open(&path).unwrap().digest().unwrap();
    let edit_id = ordinary_edit.to_string();
    let forbidden_edit = [source_canary, edit_canary, marker, path_text.as_str()];
    for allowed in ["none", "security,privacy,health"] {
        let out = run(&args(&[
            "show-projection",
            &path_text,
            &edit_id,
            "--allowed",
            allowed,
        ]));
        let err = fail(&out, "not_projection");
        assert_eq!(err["operation"], json!("show-projection"));
        let visible = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        for forbidden in forbidden_edit {
            assert!(
                !visible.contains(forbidden),
                "ordinary-edit refusal must not echo content, marker or path: {visible}"
            );
        }
    }
    assert_eq!(
        Archive::open(&path).unwrap().digest().unwrap(),
        digest,
        "refused ordinary-edit show leaves the archive unchanged"
    );

    let projection_id = projection.to_string();
    let out = run(&args(&[
        "show-projection",
        &path_text,
        &projection_id,
        "--allowed",
        "none",
    ]));
    let shown = success(&out, "show-projection");
    assert_eq!(shown["items"], json!([{"role": "user", "content": marker}]));

    // A later label row that changes content_classes makes the durable
    // projection proof stale; even --allowed covering the new class refuses.
    {
        let mut db = Archive::open(&path).unwrap();
        db.label_content(
            &Principal::host(),
            projection,
            ContentClass::SECURITY,
            ContentClass::NONE,
        )
        .unwrap();
    }
    let out = run(&args(&[
        "show-projection",
        &path_text,
        &projection_id,
        "--allowed",
        "security",
    ]));
    let err = fail(&out, "not_projection");
    assert_eq!(err["operation"], json!("show-projection"));
    let stderr = String::from_utf8_lossy(&out.stderr);
    for forbidden in [projection_canary, marker, path_text.as_str()] {
        assert!(
            !stderr.contains(forbidden),
            "stale-proof refusal must not echo content, marker or path: {stderr}"
        );
    }
    {
        let mut db = Archive::open(&path).unwrap();
        db.label_content(
            &Principal::host(),
            projection,
            ContentClass::NONE,
            ContentClass::SECURITY,
        )
        .unwrap();
    }
    let out = run(&args(&[
        "show-projection",
        &path_text,
        &projection_id,
        "--allowed",
        "none",
    ]));
    let restored = success(&out, "show-projection");
    assert_eq!(
        restored["items"],
        json!([{"role": "user", "content": marker}])
    );

    // Root metadata also requires clearance 0: raising it hides the node even
    // though its metadata and durable projection proof still match otherwise.
    Archive::open(&path)
        .unwrap()
        .label(projection, None, Some(1))
        .unwrap();
    let digest_clearance = Archive::open(&path).unwrap().digest().unwrap();
    let out = run(&args(&[
        "show-projection",
        &path_text,
        &projection_id,
        "--allowed",
        "none",
    ]));
    let _ = fail(&out, "not_projection");
    let stderr = String::from_utf8_lossy(&out.stderr);
    for forbidden in [projection_canary, marker, path_text.as_str()] {
        assert!(
            !stderr.contains(forbidden),
            "clearance refusal must not echo content, marker or path: {stderr}"
        );
    }
    assert_eq!(
        Archive::open(&path).unwrap().digest().unwrap(),
        digest_clearance
    );
    {
        let mut db = Archive::open(&path).unwrap();
        db.label(projection, None, Some(0)).unwrap();
    }
    let out = run(&args(&[
        "show-projection",
        &path_text,
        &projection_id,
        "--allowed",
        "none",
    ]));
    let cleared = success(&out, "show-projection");
    assert_eq!(
        cleared["items"],
        json!([{"role": "user", "content": marker}])
    );
    let _ = fs::remove_dir_all(&dir);
}
