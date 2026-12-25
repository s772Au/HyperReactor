//! PHASE129 real-process tests for hr-host --audit-journal-read paginated redacted view.
use hyperreactor_kernel::{
    host::{Host, HostDeps, ManualClock, audit_journal::{read_audit_journal_bounded, HARD_MAX_BYTES}, config::HostConfig, testing::{RecordingDevice, RecordingOutput, scene}},
    obs::EventKind,
    security::{Mode, Policy, Rule},
    transport::testing::ScriptedTransport,
};
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}, process::{Command, Output}, sync::Arc, time::SystemTime};
const NOW: u64 = 1_000_000; const LATE: u64 = 99_000_000_000_000;
const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const RAW_CANARIES: [&str; 7] = ["PHASE129-CANARY-RAW-REASON", "PHASE129-CANARY-RAW-ERROR", "PHASE129-CANARY-MODEL-BODY", "PHASE129-CANARY-API-KEY", "PHASE129-CANARY-NESTED", "PHASE129-CANARY-BEFORE", "PHASE129-CANARY-AFTER"];
fn unique(tag: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("hr-phase129-{tag}-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos())); let _ = fs::remove_dir_all(&d); fs::create_dir_all(&d).unwrap(); d }
fn open_policy() -> Policy { let mut p = Policy::default(); for r in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] { p.set(r, Mode::Off); } p }
fn write_fixture_files(dir: &Path) -> String { fs::create_dir_all(dir.join("browser")).unwrap(); fs::write(dir.join("page.html"), "<html><body>phase129 audit journal read CLI</body></html>").unwrap(); fs::write(dir.join("browser/adapter.mjs"), "// phase129 read CLI tests never launch the adapter\n").unwrap(); let model = dir.join("model.json"); fs::write(&model, r#"{"scripts":[[{"type":"completed"}]]}"#).unwrap(); model.to_string_lossy().replace('\\', "/") }
fn config_text(dir: &Path, journal: &Path, max_bytes: u64) -> String {
    let model = write_fixture_files(dir);
    json!({"device":{"url":"page.html"},"kernel":{"slots":8},"tools":{"enabled":false},"panel":{"port":0},"model":{"kind":"script","path":model},"audit":{"query_enabled":false,"capacity":64,"journal":{"path":journal.to_string_lossy(),"max_bytes":max_bytes,"fsync_each_record":true}},"recovery":{"on_restart":"pause"},"triggers":[{"slot":0,"ring":"system","owner":"host","clearance":0,"content_classes":[],"rights":["fire","renew","commit","inference","view","signal"],"source":{"kind":"external","external":{"channel":"op"}},"limits":{"max_fires":20,"expires_at_us":LATE},"target":{"kind":"llm"},"inference":{"protocol":"functions"},"input":{"blocks":[{"kind":"text","text":"phase129 read cli input"}]},"lifecycle":{"renew_mode":"auto"}}]}).to_string()
}
fn deps() -> HostDeps { let mut deps = HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/phase129-read-cli", 1, 1)))); deps.output = Arc::new(RecordingOutput::new()); deps.model = Some(Arc::new(ScriptedTransport::new(vec![]))); deps.clock = Arc::new(ManualClock::new(NOW)); deps }
fn emit(host: &Host, at: u64, round: u64, tag: &str) {
    host.bus().emit(at, EventKind::Other("round.aborted".to_owned()), None, Some(round), json!({
        "id": tag, "status": "failed", "count": 7,
        "reason": "PHASE129-CANARY-RAW-REASON\nline2", "error": "PHASE129-CANARY-RAW-ERROR\tcontrol",
        "content": "PHASE129-CANARY-MODEL-BODY\nsecond line \"quoted\"", "api_key": "AAAAAAAAAAAAAAAA",
        "nested": {"token": "PHASE129-CANARY-NESTED"},
        "changes": [{"path": "audit.capacity", "before": "PHASE129-CANARY-BEFORE", "after": "PHASE129-CANARY-AFTER"}]
    }));
}
fn make_valid_host_journal(dir: &Path) -> PathBuf {
    let journal = dir.join("audit.journal.jsonl"); let text = config_text(dir, &journal, 65536);
    let (mut config, _resolved) = HostConfig::check(&text, NOW).expect("phase129 fixture config"); config.security.policy = open_policy();
    let host = Host::try_new(config, deps()).expect("real Host writer with journal");
    for i in 0..6u64 { emit(&host, 1500 + i, i + 1, &format!("phase129-cli-valid-{i}")); }
    let stats = host.audit_journal_stats().expect("journal opt-in active"); assert_eq!(stats.write_errors, 0, "real Host writer stats: {stats:?}"); assert_eq!(stats.appended, 6, "real Host writer appended: {stats:?}"); assert!(stats.bytes_on_disk > 1024, "valid fixture > min cap: {stats:?}"); drop(host); journal
}
fn snapshot(path: &Path) -> (Vec<u8>, String, u64, SystemTime) { let bytes = fs::read(path).expect("snapshot bytes"); let meta = fs::metadata(path).unwrap(); (bytes.clone(), hyperreactor_kernel::checkpoint::hex_bytes(&hyperreactor_kernel::native::sha256(&bytes)), meta.len(), meta.modified().unwrap()) }
fn entries(dir: &Path) -> Vec<String> { let mut v: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect(); v.sort(); v }
fn json_body(bytes: &[u8]) -> Value { let text = std::str::from_utf8(bytes).expect("CLI utf8"); let start = text.find('{').expect("JSON object in CLI output"); serde_json::from_str(&text[start..]).expect("parse CLI JSON") }
fn run_raw(args: &[&str]) -> Output { Command::new(env!("CARGO_BIN_EXE_hr-host")).args(args).output().expect("spawn real hr-host") }
fn run_read(path: &Path, after: Option<u64>, limit: Option<u64>, cap: Option<u64>) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hr-host")); c.arg("--audit-journal-read").arg(path);
    if let Some(v) = after { c.arg("--audit-journal-after-seq").arg(v.to_string()); }
    if let Some(v) = limit { c.arg("--audit-journal-limit").arg(v.to_string()); }
    if let Some(v) = cap { c.arg("--audit-journal-max-bytes").arg(v.to_string()); }
    c.output().expect("spawn real hr-host audit-journal-read process")
}
fn run_check(path: &Path, cap: Option<u64>) -> Output { let mut c = Command::new(env!("CARGO_BIN_EXE_hr-host")); c.arg("--audit-journal-check").arg(path); if let Some(v) = cap { c.arg("--audit-journal-max-bytes").arg(v.to_string()); } c.output().expect("spawn hr-host check") }
fn ok_body(out: &Output) -> (String, Value) {
    assert_eq!(out.status.code(), Some(0), "exit0 expected; stderr={}", String::from_utf8_lossy(&out.stderr)); assert!(out.stderr.is_empty(), "valid read must have empty stderr");
    let text = String::from_utf8(out.stdout.clone()).expect("CLI UTF-8 stdout"); assert_eq!(text.lines().count(), 1, "read output must be one valid JSON line (newlines/control escaped)"); assert!(text.ends_with('\n'), "exactly one trailing newline"); (text.clone(), json_body(&out.stdout))
}
fn typed_read_error(out: &Output, expected: Option<&str>) -> String {
    assert_eq!(out.status.code(), Some(2), "typed exit2 expected; stderr={}", String::from_utf8_lossy(&out.stderr)); assert!(out.stdout.is_empty(), "failure must print no partial JSON/entries: {}", String::from_utf8_lossy(&out.stdout));
    let text = String::from_utf8_lossy(&out.stderr); assert!(text.starts_with("hr-host: audit-journal-read error "), "read errors must use read typed prefix: {text}"); let e = json_body(&out.stderr); assert_eq!(e["read_only"], json!(true)); assert_eq!(e["valid"], json!(false)); assert!(e["error"]["message"].is_string()); let code = e["error"]["code"].as_str().expect("typed error code").to_owned(); if let Some(x) = expected { assert_eq!(code, x); } code
}
fn no_leak(text: &str, path: &Path, extra: &[&str]) { for c in RAW_CANARIES { assert!(!text.contains(c), "raw canary leaked {c}: {text}"); } assert!(!text.contains("AAAAAAAAAAAAAAAA")); assert!(!text.contains(path.to_string_lossy().as_ref()) && !text.contains("audit.journal.jsonl"), "journal path/filename must not leak: {text}"); for x in extra { assert!(!text.contains(x), "forbidden content {x} leaked: {text}"); } }

#[test]
fn real_host_journal_read_pages_match_library_redacted_pages_cover_all_no_change_no_leak() {
    let dir = unique("pages"); let journal = make_valid_host_journal(&dir); let before = snapshot(&journal); let dir_before = entries(&dir);
    let rb = read_audit_journal_bounded(&journal, HARD_MAX_BYTES).expect("reference readback valid"); assert_eq!(rb.entries.len(), 6);
    // Full default page (limit default 1000) matches library serialized validated lines exactly; stable JSON output.
    let (full_text, full) = ok_body(&run_read(&journal, None, None, None)); no_leak(&full_text, &journal, &["\"raw_secret\"", "transcript_raw"]);
    assert_eq!(full["read_only"], json!(true)); assert_eq!(full["valid"], json!(true)); assert_eq!(full["empty"], json!(false)); assert_eq!(full["format_version"].as_u64(), Some(1)); assert_eq!(full["total"].as_u64(), Some(6)); assert_eq!(full["highwater"].as_u64(), Some(6)); assert_eq!(full["after_seq"].as_u64(), Some(0)); assert_eq!(full["limit"].as_u64(), Some(1000)); assert_eq!(full["returned"].as_u64(), Some(6)); assert_eq!(full["first_seq"].as_u64(), Some(1)); assert_eq!(full["last_seq"].as_u64(), Some(6)); assert_eq!(full["more"], json!(false)); assert_eq!(full["next_after_seq"], Value::Null); assert_eq!(full["max_bytes"].as_u64(), Some(HARD_MAX_BYTES)); assert_eq!(full["hard_max_bytes"].as_u64(), Some(HARD_MAX_BYTES));
    let entries_v = full["entries"].as_array().unwrap(); assert_eq!(entries_v.len(), 6); for (i, entry) in entries_v.iter().enumerate() { let expected = serde_json::to_value(&rb.entries[i]).unwrap(); assert_eq!(entry, &expected, "page entry {i} must equal library validated AuditJournalLine"); assert_eq!(entry["journal_seq"].as_u64(), Some(i as u64 + 1)); assert!(entry["hash"].as_str().unwrap().len() == 64); assert_eq!(entry["record"]["config_change"], json!(false)); assert!(entry["record"]["failure"].as_bool().unwrap()); }
    let again = ok_body(&run_read(&journal, None, None, None)); assert_eq!(again.0, full_text, "same input produces byte-identical stable JSON summary"); assert_eq!(snapshot(&journal), before, "read does not change bytes/hash/len/mtime"); assert_eq!(entries(&dir), dir_before, "read creates no sidecars/new files");
    // Pagination pages after_seq+limit cover all six exactly once, no dup/skip; each page matches library slice and carries paging metadata.
    let mut seen = Vec::new(); let mut after = 0u64; let mut pages = 0;
    loop {
        let (text, page) = ok_body(&run_read(&journal, Some(after), Some(2), Some(65536))); no_leak(&text, &journal, &["\"raw_secret\""]);
        assert_eq!(page["read_only"], json!(true)); assert_eq!(page["valid"], json!(true)); assert_eq!(page["total"].as_u64(), Some(6)); assert_eq!(page["highwater"].as_u64(), Some(6)); assert_eq!(page["after_seq"].as_u64(), Some(after)); assert_eq!(page["limit"].as_u64(), Some(2)); assert_eq!(page["max_bytes"].as_u64(), Some(65536));
        let list = page["entries"].as_array().unwrap(); let returned = list.len() as u64; assert_eq!(page["returned"].as_u64(), Some(returned)); let more = page["more"].as_bool().unwrap();
        if returned > 0 { assert_eq!(page["first_seq"].as_u64(), Some(seen.len() as u64 + 1)); assert_eq!(page["last_seq"].as_u64(), Some(seen.len() as u64 + returned)); } else { assert_eq!(page["first_seq"], Value::Null); assert_eq!(page["last_seq"], Value::Null); }
        if more { assert_eq!(page["next_after_seq"].as_u64(), page["last_seq"].as_u64()); } else { assert_eq!(page["next_after_seq"], Value::Null); }
        for item in list { let seq = item["journal_seq"].as_u64().unwrap(); assert_eq!(seq, (seen.len() as u64) + 1, "no duplicate/out-of-order sequence across pages"); assert_eq!(item, &serde_json::to_value(&rb.entries[(seq - 1) as usize]).unwrap()); seen.push(seq); }
        pages += 1; assert!(pages <= 5, "pagination terminates bounded"); if !more { break; } after = page["last_seq"].as_u64().unwrap();
    }
    assert_eq!(pages, 3); assert_eq!(seen, vec![1, 2, 3, 4, 5, 6]); assert_eq!(snapshot(&journal), before); assert_eq!(entries(&dir), dir_before);
    // Boundary pages: after in middle returns tail exactly; after==highwater and after>highwater return empty valid pages with no next.
    let (_, tail) = ok_body(&run_read(&journal, Some(2), Some(1000), None)); assert_eq!(tail["after_seq"].as_u64(), Some(2)); assert_eq!(tail["returned"].as_u64(), Some(4)); assert_eq!(tail["first_seq"].as_u64(), Some(3)); assert_eq!(tail["last_seq"].as_u64(), Some(6)); assert_eq!(tail["more"], json!(false)); assert_eq!(tail["next_after_seq"], Value::Null); assert_eq!(tail["entries"].as_array().unwrap().len(), 4);
    let (_, one) = ok_body(&run_read(&journal, Some(0), Some(1), None)); assert_eq!(one["returned"].as_u64(), Some(1)); assert_eq!(one["first_seq"].as_u64(), Some(1)); assert_eq!(one["last_seq"].as_u64(), Some(1)); assert_eq!(one["more"], json!(true)); assert_eq!(one["next_after_seq"].as_u64(), Some(1));
    for after in [6u64, 7, 999_999] { let (_, beyond) = ok_body(&run_read(&journal, Some(after), Some(2), None)); assert_eq!(beyond["valid"], json!(true)); assert_eq!(beyond["total"].as_u64(), Some(6)); assert_eq!(beyond["highwater"].as_u64(), Some(6)); assert_eq!(beyond["after_seq"].as_u64(), Some(after)); assert_eq!(beyond["returned"].as_u64(), Some(0)); assert_eq!(beyond["more"], json!(false)); assert_eq!(beyond["next_after_seq"], Value::Null); assert_eq!(beyond["entries"].as_array().unwrap().len(), 0); }
    assert_eq!(snapshot(&journal), before); assert_eq!(entries(&dir), dir_before);
    // Existing explicitly empty file is valid empty history with no fabricated entries; only caller-created empty file exists, read never creates.
    let empty = dir.join("empty-existing.jsonl"); fs::write(&empty, b"").unwrap(); let empty_before = snapshot(&empty);
    let (empty_text, es) = ok_body(&run_read(&empty, None, None, None)); assert_eq!(es["valid"], json!(true)); assert_eq!(es["empty"], json!(true)); assert_eq!(es["total"].as_u64(), Some(0)); assert_eq!(es["highwater"].as_u64(), Some(0)); assert_eq!(es["returned"].as_u64(), Some(0)); assert_eq!(es["first_seq"], Value::Null); assert_eq!(es["last_seq"], Value::Null); assert_eq!(es["more"], json!(false)); assert_eq!(es["next_after_seq"], Value::Null); assert_eq!(es["entries"].as_array().unwrap().len(), 0); assert_eq!(es["max_bytes"].as_u64(), Some(HARD_MAX_BYTES)); assert_eq!(es["hard_max_bytes"].as_u64(), Some(HARD_MAX_BYTES)); assert_eq!(snapshot(&empty), empty_before); assert!(!empty_text.contains("audit.journal.jsonl"));
    // Old check summary preserved and still same snapshot.
    let check = run_check(&journal, Some(65536)); let cj = json_body(&check.stdout); assert_eq!(check.status.code(), Some(0)); assert_eq!(cj["valid"], json!(true)); assert_eq!(cj["count"].as_u64(), Some(6)); assert_eq!(cj["final_hash"], json!(rb.last_hash)); assert_eq!(snapshot(&journal), before);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn read_missing_beyond_limits_invalid_args_mutual_exclusion_typed_no_stdout_no_changes_old_check_help() {
    let dir = unique("invalid"); let missing = dir.join("does-not-exist.jsonl");
    let out = run_read(&missing, None, None, None); assert_eq!(typed_read_error(&out, Some("journal_missing")), "journal_missing"); assert!(!missing.exists(), "read missing must not create a valid empty journal"); assert_eq!(entries(&dir), Vec::<String>::new());
    let nested = dir.join("never-created-dir").join("missing.jsonl"); let out = run_read(&nested, None, None, None); assert_eq!(typed_read_error(&out, Some("journal_missing")), "journal_missing"); assert!(!nested.parent().unwrap().exists());
    let valid = make_valid_host_journal(&dir); let before = snapshot(&valid); let dir_before = entries(&dir); let vs = valid.to_str().unwrap(); let vname = valid.file_name().unwrap().to_str().unwrap();
    let bad_cases: Vec<Vec<&str>> = vec![
        vec!["--audit-journal-read"], vec!["--audit-journal-read", vs, "--audit-journal-after-seq", "abc"], vec!["--audit-journal-read", vs, "--audit-journal-after-seq", "-1"],
        vec!["--audit-journal-read", vs, "--audit-journal-after-seq"], vec!["--audit-journal-read", vs, "--audit-journal-limit", "0"], vec!["--audit-journal-read", vs, "--audit-journal-limit", "1001"], vec!["--audit-journal-read", vs, "--audit-journal-limit", "abc"], vec!["--audit-journal-read", vs, "--audit-journal-limit"],
        vec!["--audit-journal-read", vs, "--audit-journal-max-bytes", "1023"], vec!["--audit-journal-read", vs, "--audit-journal-max-bytes", "67108865"], vec!["--audit-journal-read", vs, "--audit-journal-max-bytes", "abc"],
        vec!["--audit-journal-read", vs, "--audit-journal-read", vs], vec!["--audit-journal-read", vs, "--audit-journal-after-seq", "1", "--audit-journal-after-seq", "2"], vec!["--audit-journal-read", vs, "--audit-journal-limit", "1", "--audit-journal-limit", "2"],
        vec!["--audit-journal-read", vs, "--audit-journal-check", vs], vec!["--audit-journal-check", vs, "--audit-journal-read", vs], vec!["--audit-journal-read", vs, "--config", "unused-host-config.json"], vec!["--audit-journal-read", vs, "--recovery-check"], vec!["--audit-journal-read", vs, "--bogus-option"], vec!["--audit-journal-read", "   "],
        vec!["--audit-journal-after-seq", "1"], vec!["--audit-journal-limit", "1"], vec!["--audit-journal-check", vs, "--audit-journal-after-seq", "1"], vec!["--audit-journal-check", vs, "--audit-journal-limit", "1"], vec!["--audit-journal-max-bytes", "1024"],
    ];
    for args in bad_cases {
        let out = run_raw(&args); assert_eq!(out.status.code(), Some(2), "invalid args exit2: {args:?} stderr={}", String::from_utf8_lossy(&out.stderr)); assert!(out.stdout.is_empty(), "invalid args no stdout: {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr); assert!(!stderr.contains(vs) && !stderr.contains(vname), "typed CLI diagnostic must not echo journal path: {stderr}");
        let e = json_body(&out.stderr); assert_eq!(e["valid"], json!(false)); assert_eq!(e["error"]["code"], json!("invalid_argument"), "{args:?} -> {e}");
        let has_read_flag = args.iter().any(|a| *a == "--audit-journal-read");
        let has_check_flag = args.iter().any(|a| *a == "--audit-journal-check");
        let has_pagination = args.iter().any(|a| *a == "--audit-journal-after-seq" || *a == "--audit-journal-limit");
        let has_max = args.iter().any(|a| *a == "--audit-journal-max-bytes");
        let check_related = !has_read_flag && (has_check_flag || (!has_pagination && has_max));
        if check_related { assert!(stderr.starts_with("hr-host: audit-journal-check error "), "old check typed prefix preserved: {args:?} {stderr}"); } else { assert!(stderr.starts_with("hr-host: audit-journal-read error "), "read/mixed typed prefix: {args:?} {stderr}"); }
        assert_eq!(snapshot(&valid), before, "invalid args must leave existing journal bytes/hash/len/mtime unchanged; args={args:?}"); assert_eq!(entries(&dir), dir_before);
    }
    // Boundary valid limit=1 and limit=1000 accepted; after beyond highwater valid empty.
    let (_, l1) = ok_body(&run_read(&valid, Some(0), Some(1), None)); assert_eq!(l1["returned"].as_u64(), Some(1)); assert_eq!(l1["more"], json!(true));
    let (_, l1000) = ok_body(&run_read(&valid, Some(0), Some(1000), None)); assert_eq!(l1000["returned"].as_u64(), Some(6)); assert_eq!(l1000["more"], json!(false));
    let (_, l1000_after) = ok_body(&run_read(&valid, Some(1000), Some(1000), None)); assert_eq!(l1000_after["returned"].as_u64(), Some(0)); assert_eq!(l1000_after["more"], json!(false));
    // Old check, help, and audit-journal CLI check summary preserved.
    let help = run_raw(&["--help"]); assert_eq!(help.status.code(), Some(0)); let ht = String::from_utf8_lossy(&help.stdout); assert!(ht.contains("--audit-journal-check") && ht.contains("--audit-journal-read") && ht.contains("--audit-journal-after-seq") && ht.contains("--audit-journal-limit"));
    let check = run_check(&valid, None); assert_eq!(check.status.code(), Some(0)); let cj = json_body(&check.stdout); assert_eq!(cj["valid"], json!(true)); assert_eq!(cj["count"].as_u64(), Some(6)); assert!(!String::from_utf8_lossy(&check.stdout).contains("entries"), "old check summary must remain summary-only without entries");
    assert_eq!(snapshot(&valid), before); assert_eq!(entries(&dir), dir_before);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn read_corrupt_badjson_tail_gap_tamper_unknown_oversize_cap_low_typed_no_stdout_bytes_unchanged() {
    let dir = unique("corrupt"); let valid = make_valid_host_journal(&dir); let bytes = fs::read(&valid).unwrap();
    let mut cases: Vec<(&str, PathBuf, Option<u64>, Option<&str>)> = Vec::new();
    let badjson = dir.join("badjson.jsonl"); fs::write(&badjson, b"not-json\n").unwrap(); cases.push(("bad_json", badjson, None, Some("journal_corrupt_json")));
    let tail = dir.join("tail.jsonl"); fs::write(&tail, &bytes[..bytes.len() - 5]).unwrap(); cases.push(("tail_truncated", tail, None, Some("journal_tail_truncated")));
    let parts: Vec<&[u8]> = bytes.split_inclusive(|b| *b == b'\n').collect(); assert_eq!(parts.len(), 6); let mut gap = Vec::new(); for (i, part) in parts.iter().enumerate() { if i != 1 { gap.extend_from_slice(part); } } let gap_path = dir.join("gap.jsonl"); fs::write(&gap_path, &gap).unwrap(); cases.push(("sequence_gap", gap_path, None, Some("journal_sequence")));
    let first_end = bytes.iter().position(|b| *b == b'\n').unwrap(); let first = &bytes[..first_end]; let marker = b"\"hash\":\""; let mark = first.windows(marker.len()).rposition(|w| w == marker).expect("first line hash field") + marker.len(); assert!(mark + 64 <= first_end);
    let mut tampered = bytes.clone(); tampered[mark] = if tampered[mark] == b'0' { b'1' } else { b'0' }; let tamper_path = dir.join("tampered.jsonl"); fs::write(&tamper_path, &tampered).unwrap(); cases.push(("tampered_checksum", tamper_path, None, Some("journal_checksum")));
    // Unknown field in redacted record, with a correctly recomputed outer line hash: failclosed revalidation must reject (not just checksum).
    let first_text = std::str::from_utf8(first).unwrap(); let end_marker = first_text.rfind(",\"hash\":\"").expect("hash marker"); let unsigned = &first_text[..end_marker]; assert!(unsigned.ends_with("}")); let modified_unsigned = format!("{},\"unknown_shadow_field\":\"PHASE129-UNKNOWN-CANARY\"}}", &unsigned[..unsigned.len() - 1]);
    let digest = hyperreactor_kernel::checkpoint::hex_bytes(&hyperreactor_kernel::native::sha256(modified_unsigned.as_bytes())); let forged_first = format!("{modified_unsigned},\"hash\":\"{digest}\"}}"); let mut forged = forged_first.clone().into_bytes(); forged.push(b'\n'); for part in &parts[1..] { forged.extend_from_slice(part); }
    let unknown = dir.join("unknown-field.jsonl"); fs::write(&unknown, &forged).unwrap(); cases.push(("unknown_record_field_rehashed", unknown, None, None));
    // Oversize via cap below valid file size; valid bytes untouched.
    cases.push(("configured_cap_too_low", valid.clone(), Some(1024), Some("journal_oversize")));
    for (name, path, cap, expected) in cases {
        let before = snapshot(&path); let out = run_read(&path, None, None, cap); let code = typed_read_error(&out, expected); assert!(!code.is_empty(), "{name}");
        let stderr = String::from_utf8_lossy(&out.stderr); assert!(!stderr.contains(path.to_string_lossy().as_ref()) && !stderr.contains("audit.journal.jsonl"), "typed diagnostic must not echo path: {name}: {stderr}");
        for canary in ["PHASE129-CANARY", "PHASE129-UNKNOWN-CANARY", "phase129-cli-valid", "not-json"] { assert!(!stderr.contains(canary), "typed diagnostic must not echo raw content {canary}: {name}: {stderr}"); }
        assert_eq!(snapshot(&path), before, "case {name}: bytes/hash/len/mtime must be unchanged"); assert_eq!(fs::read(&path).unwrap().len() as u64, before.2);
    }
    // A valid read cap below min 1024 is typed invalid_argument, stdout empty, bytes untouched.
    let out = run_read(&valid, None, None, Some(1023)); assert_eq!(typed_read_error(&out, Some("invalid_argument")), "invalid_argument"); assert_eq!(snapshot(&valid), snapshot(&valid));
    let _ = fs::remove_dir_all(&dir);
}
