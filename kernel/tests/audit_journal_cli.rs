//! PHASE53 real-process tests for hr-host read-only audit journal operator CLI.
use hyperreactor_kernel::{
    host::{Host, HostDeps, ManualClock, audit_journal::{read_audit_journal_bounded, HARD_MAX_BYTES}, config::HostConfig, testing::{RecordingDevice, RecordingOutput, scene}},
    obs::EventKind,
    security::{Mode, Policy, Rule},
    transport::testing::ScriptedTransport,
};
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}, process::{Command, Output}, sync::Arc, time::SystemTime};
const NOW: u64 = 1_000_000;
const LATE: u64 = 99_000_000_000_000;
const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
fn unique(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("hr-phase53-{tag}-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}
fn open_policy() -> Policy { let mut p = Policy::default(); for r in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] { p.set(r, Mode::Off); } p }
fn write_fixture_files(dir: &Path) -> String {
    fs::create_dir_all(dir.join("browser")).unwrap();
    fs::write(dir.join("page.html"), "<html><body>phase53 audit journal cli</body></html>").unwrap();
    fs::write(dir.join("browser/adapter.mjs"), "// phase53 audit journal CLI tests never launch the adapter\n").unwrap();
    let model = dir.join("model.json");
    fs::write(&model, r#"{"scripts":[[{"type":"completed"}]]}"#).unwrap();
    model.to_string_lossy().replace('\\', "/")
}
fn config_text(dir: &Path, journal: &Path, max_bytes: u64) -> String {
    let model = write_fixture_files(dir);
    json!({
        "device": {"url": "page.html"}, "kernel": {"slots": 8}, "tools": {"enabled": false},
        "panel": {"port": 0}, "model": {"kind": "script", "path": model},
        "audit": {"query_enabled": false, "capacity": 64, "journal": {"path": journal.to_string_lossy(), "max_bytes": max_bytes, "fsync_each_record": true}},
        "recovery": {"on_restart": "pause"},
        "triggers": [{"slot": 0, "ring": "system", "owner": "host", "clearance": 0, "content_classes": [], "rights": ["fire", "renew", "commit", "inference", "view", "signal"], "source": {"kind": "external", "external": {"channel": "op"}}, "limits": {"max_fires": 20, "expires_at_us": LATE}, "target": {"kind": "llm"}, "inference": {"protocol": "functions"}, "input": {"blocks": [{"kind": "text", "text": "phase53 audit journal cli input"}]}, "lifecycle": {"renew_mode": "auto"}}]
    }).to_string()
}
fn deps() -> HostDeps {
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/phase53-cli", 1, 1))));
    deps.output = Arc::new(RecordingOutput::new());
    deps.model = Some(Arc::new(ScriptedTransport::new(vec![])));
    deps.clock = Arc::new(ManualClock::new(NOW));
    deps
}
fn emit(host: &Host, at: u64, round: u64, tag: &str) {
    host.bus().emit(at, EventKind::Other("round.aborted".to_owned()), None, Some(round), json!({
        "id": tag, "status": "failed", "count": 7,
        "reason": "PHASE53-CANARY-RAW-REASON", "error": "PHASE53-CANARY-RAW-ERROR",
        "content": "PHASE53-CANARY-MODEL-BODY", "api_key": "AAAAAAAAAAAAAAAA",
        "nested": {"token": "PHASE53-CANARY-NESTED"},
        "changes": [{"path": "audit.capacity", "before": "PHASE53-CANARY-BEFORE", "after": "PHASE53-CANARY-AFTER"}]
    }));
}
/// Produce a real valid journal using the actual Host durable-writer observer;
/// drop Host before invoking hr-host as a separate process.
fn make_valid_host_journal(dir: &Path) -> PathBuf {
    let journal = dir.join("audit.journal.jsonl");
    let text = config_text(dir, &journal, 65536);
    let (mut config, _resolved) = HostConfig::check(&text, NOW).expect("phase53 fixture config");
    config.security.policy = open_policy();
    let host = Host::try_new(config, deps()).expect("real Host writer with journal");
    for i in 0..6u64 { emit(&host, 1500 + i, i + 1, &format!("phase53-cli-valid-{i}")); }
    let stats = host.audit_journal_stats().expect("journal opt-in active");
    assert_eq!(stats.write_errors, 0, "real Host writer stats: {stats:?}");
    assert_eq!(stats.appended, 6, "real Host writer appended: {stats:?}");
    assert!(stats.bytes_on_disk > 1024, "valid fixture must be larger than min cap: {stats:?}");
    drop(host);
    journal
}
fn snapshot(path: &Path) -> (Vec<u8>, String, u64, SystemTime) {
    let bytes = fs::read(path).expect("read snapshot bytes");
    let meta = fs::metadata(path).expect("snapshot metadata");
    let hash = hyperreactor_kernel::checkpoint::hex_bytes(&hyperreactor_kernel::native::sha256(&bytes));
    (bytes, hash, meta.len(), meta.modified().expect("mtime"))
}
fn entries(dir: &Path) -> Vec<String> { let mut v: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect(); v.sort(); v }
fn json_body(bytes: &[u8]) -> Value {
    let text = std::str::from_utf8(bytes).expect("utf8 CLI JSON output");
    let start = text.find('{').expect("JSON object in CLI output");
    serde_json::from_str(&text[start..]).expect("parse CLI JSON summary/error")
}
fn run_check(path: &Path, cap: Option<u64>) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hr-host"));
    c.arg("--audit-journal-check").arg(path);
    if let Some(cap) = cap { c.arg("--audit-journal-max-bytes").arg(cap.to_string()); }
    c.output().expect("spawn real hr-host audit-journal-check process")
}
fn run_raw(args: &[&str]) -> Output { Command::new(env!("CARGO_BIN_EXE_hr-host")).args(args).output().expect("spawn real hr-host") }
fn typed_code(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(2), "expected typed read-only rejection; stderr={}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty(), "rejected CLI must not print a valid summary");
    let e = json_body(&out.stderr);
    assert_eq!(e["read_only"], json!(true));
    assert_eq!(e["valid"], json!(false));
    assert!(e["error"]["message"].is_string());
    e["error"]["code"].as_str().expect("typed error code").to_owned()
}

#[test]
fn real_host_written_journal_cli_summary_is_read_only_and_redacted() {
    let dir = unique("valid"); let journal = make_valid_host_journal(&dir);
    let before = snapshot(&journal); let dir_before = entries(&dir);
    let rb = read_audit_journal_bounded(&journal, HARD_MAX_BYTES).expect("reference readback valid");
    assert_eq!(rb.entries.len(), 6);
    let out = run_check(&journal, Some(65536));
    assert_eq!(out.status.code(), Some(0), "valid CLI exit0; stderr={}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stderr.is_empty(), "valid CLI has no stderr");
    let stdout = String::from_utf8(out.stdout.clone()).unwrap();
    let s = json_body(&out.stdout);
    assert_eq!(s["read_only"], json!(true)); assert_eq!(s["valid"], json!(true)); assert_eq!(s["empty"], json!(false));
    assert_eq!(s["count"].as_u64(), Some(6)); assert_eq!(s["first_seq"].as_u64(), Some(1)); assert_eq!(s["last_seq"].as_u64(), Some(6));
    assert_eq!(s["final_hash"], json!(rb.last_hash)); assert_eq!(s["bytes"].as_u64(), Some(before.2)); assert_eq!(s["max_bytes"].as_u64(), Some(65536));
    assert_eq!(s["hard_max_bytes"].as_u64(), Some(HARD_MAX_BYTES)); assert_eq!(s["format_version"].as_u64(), Some(1));
    for canary in ["PHASE53-CANARY-RAW-REASON", "PHASE53-CANARY-RAW-ERROR", "PHASE53-CANARY-MODEL-BODY", "AAAAAAAAAAAAAAAA", "PHASE53-CANARY-NESTED", "PHASE53-CANARY-BEFORE", "PHASE53-CANARY-AFTER", "phase53-cli-valid", "\"record\"", "\"data\""] { assert!(!stdout.contains(canary), "summary leaked forbidden/raw content {canary}: {stdout}"); }
    let path_text = journal.to_string_lossy().into_owned(); assert!(!stdout.contains(&path_text)); assert!(!stdout.contains("audit.journal.jsonl"));
    assert_eq!(snapshot(&journal), before, "valid CLI must not change bytes/hash/len/mtime");
    assert_eq!(entries(&dir), dir_before, "valid CLI must not create Host/fixture artifacts in directory");
    // Default cap uses HARD_MAX_BYTES; same file unchanged.
    let default_out = run_check(&journal, None); assert_eq!(default_out.status.code(), Some(0)); let ds = json_body(&default_out.stdout);
    assert_eq!(ds["valid"], json!(true)); assert_eq!(ds["max_bytes"].as_u64(), Some(HARD_MAX_BYTES)); assert_eq!(ds["final_hash"], json!(rb.last_hash)); assert_eq!(snapshot(&journal), before);
    // An existing explicitly empty file is valid empty history (count0), never a fabricated entry; CLI still does not write it.
    let empty = dir.join("empty-existing.jsonl"); fs::write(&empty, b"").unwrap(); let empty_before = snapshot(&empty);
    let eo = run_check(&empty, None); assert_eq!(eo.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&eo.stderr)); let es = json_body(&eo.stdout);
    assert_eq!(es["valid"], json!(true)); assert_eq!(es["empty"], json!(true)); assert_eq!(es["count"].as_u64(), Some(0)); assert_eq!(es["first_seq"], Value::Null); assert_eq!(es["last_seq"], Value::Null); assert_eq!(es["final_hash"], json!(GENESIS)); assert_eq!(es["bytes"].as_u64(), Some(0)); assert_eq!(es["max_bytes"].as_u64(), Some(HARD_MAX_BYTES)); assert_eq!(snapshot(&empty), empty_before, "empty read creates no history and changes no bytes");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn missing_file_and_invalid_arguments_are_typed_nonzero_without_creating_files() {
    let dir = unique("invalid");
    let missing = dir.join("does-not-exist.jsonl");
    let out = run_check(&missing, None);
    assert_eq!(typed_code(&out), "journal_missing"); assert!(!missing.exists(), "missing check must not create a valid empty journal"); assert_eq!(entries(&dir), Vec::<String>::new());
    let nested = dir.join("never-created-dir").join("missing.jsonl"); let out = run_check(&nested, None);
    assert_eq!(typed_code(&out), "journal_missing"); assert!(!nested.parent().unwrap().exists(), "missing check must not create parent dirs/files");
    let valid = make_valid_host_journal(&dir); let before = snapshot(&valid); let vs = valid.to_str().unwrap(); let vname = valid.file_name().unwrap().to_str().unwrap();
    let bad_cases: Vec<Vec<&str>> = vec![
        vec!["--audit-journal-check"],
        vec!["--audit-journal-max-bytes", "1024"],
        vec!["--audit-journal-check", vs, "--audit-journal-max-bytes", "abc"],
        vec!["--audit-journal-check", vs, "--audit-journal-max-bytes", "1023"],
        vec!["--audit-journal-check", vs, "--audit-journal-max-bytes", "67108865"],
        vec!["--audit-journal-check", vs, "--config", "unused-host-config.json"],
        vec!["--audit-journal-check", vs, "--recovery-check"],
        vec!["--audit-journal-check", vs, "--bogus-option"],
        vec!["--audit-journal-check", "   "],
    ];
    for args in bad_cases {
        let out = run_raw(&args); assert_eq!(typed_code(&out), "invalid_argument", "args={args:?}"); let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains(vs) && !stderr.contains(vname), "typed CLI diagnostic must not echo journal path: {stderr}");
        assert_eq!(snapshot(&valid), before, "invalid args must leave existing journal bytes/hash/mtime unchanged; args={args:?}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_badjson_tail_gap_tamper_oversize_lowcap_all_fail_nonzero_and_bytes_unchanged() {
    let dir = unique("corrupt"); let valid = make_valid_host_journal(&dir); let bytes = fs::read(&valid).unwrap();
    let mut cases: Vec<(&str, PathBuf, Option<u64>, &str)> = Vec::new();
    let badjson = dir.join("badjson.jsonl"); fs::write(&badjson, b"not-json\n").unwrap(); cases.push(("bad_json", badjson, None, "journal_corrupt_json"));
    let tail = dir.join("tail.jsonl"); fs::write(&tail, &bytes[..bytes.len()-5]).unwrap(); cases.push(("tail_truncated", tail, None, "journal_tail_truncated"));
    let parts: Vec<&[u8]> = bytes.split_inclusive(|b| *b == b'\n').collect(); assert_eq!(parts.len(), 6, "fixture line count"); let mut gap = Vec::new(); for (i, part) in parts.iter().enumerate() { if i != 1 { gap.extend_from_slice(part); } }
    let gap_path = dir.join("gap.jsonl"); fs::write(&gap_path, &gap).unwrap(); cases.push(("sequence_gap", gap_path, None, "journal_sequence"));
    let first_end = bytes.iter().position(|b| *b == b'\n').unwrap(); let first = &bytes[..first_end]; let marker = b"\"hash\":\""; let mark = first.windows(marker.len()).rposition(|w| w == marker).expect("first line hash field") + marker.len(); assert!(mark + 64 <= first_end);
    let mut tampered = bytes.clone(); tampered[mark] = if tampered[mark] == b'0' { b'1' } else { b'0' }; let tamper_path = dir.join("tampered.jsonl"); fs::write(&tamper_path, &tampered).unwrap(); cases.push(("tampered_checksum", tamper_path, None, "journal_checksum"));
    cases.push(("configured_cap_too_low", valid.clone(), Some(1024), "journal_oversize"));
    for (name, path, cap, expected) in cases {
        let before = snapshot(&path); let out = run_check(&path, cap); assert_eq!(typed_code(&out), expected, "case {name}"); let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains(path.to_string_lossy().as_ref()) && !stderr.contains("audit.journal.jsonl"), "typed diagnostic must not echo path: {name}: {stderr}");
        for canary in ["PHASE53-CANARY", "phase53-cli-valid", "not-json"] { assert!(!stderr.contains(canary), "typed diagnostic must not echo raw content {canary}: {name}: {stderr}"); }
        assert_eq!(snapshot(&path), before, "case {name}: bytes/hash/len/mtime must be unchanged");
    }
    let _ = fs::remove_dir_all(&dir);
}
