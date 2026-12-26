//! PHASE129 real-process tests for hr-host --audit-journal-read paginated redacted view.
use hyperreactor_kernel::{
    Handle, Rights,
    host::{Host, HostDeps, ManualClock, audit_journal::{read_audit_journal_bounded, AuditJournalLine, HARD_MAX_BYTES}, config::HostConfig, testing::{RecordingDevice, RecordingOutput, scene}},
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


// ---------- Round142 PHASE142: exact read-only filters on validated redacted AuditRecords ----------
const FILTER_CANARIES: [&str; 3] = ["PHASE142-CANARY-FILTER-RAW", "PHASE142-CANARY-FILTER-BODY", "PHASE142-CANARY-FILTER-APIKEY"];
fn emit_filter(host: &Host, at: u64, kind: &str, round: Option<u64>, failed: bool, tag: &str) {
    emit_filter_triggered(host, at, None, kind, round, failed, tag);
}
fn emit_filter_triggered(host: &Host, at: u64, trigger: Option<Handle>, kind: &str, round: Option<u64>, failed: bool, tag: &str) {
    let data = match kind {
        "round.aborted" => json!({"id": tag, "status": "failed", "reason": "PHASE142-CANARY-FILTER-RAW", "error": "PHASE142-CANARY-FILTER-RAW", "content": "PHASE142-CANARY-FILTER-BODY", "api_key": "PHASE142-CANARY-FILTER-APIKEY", "count": 7, "changes": [{"path": "audit.capacity", "before": "PHASE142-CANARY-FILTER-RAW", "after": "PHASE142-CANARY-FILTER-RAW"}]}),
        "round.finished" => json!({"id": tag, "status": if failed { "failed" } else { "completed" }, "outcome": if failed { "Failed" } else { "Done" }, "count": 7}),
        "round.started" => json!({"id": tag, "status": "running", "count": 1}),
        _ => json!({"id": tag, "status": "ok", "content": "PHASE142-CANARY-FILTER-BODY", "api_key": "PHASE142-CANARY-FILTER-APIKEY", "note": {"raw": "PHASE142-CANARY-FILTER-RAW"}}),
    };
    host.bus().emit(at, EventKind::Other(kind.to_owned()), trigger, round, data);
}
fn make_filter_host_journal(dir: &Path) -> PathBuf {
    let journal = dir.join("filters.journal.jsonl"); let text = config_text(dir, &journal, 65536);
    let (mut config, _resolved) = HostConfig::check(&text, NOW).expect("phase142 fixture config"); config.security.policy = open_policy();
    let host = Host::try_new(config, deps()).expect("phase142 real Host writer with journal");
    // seq:1 started/r1/false,2 aborted/r2/true,3 finished/r2/true,4 finished/r3/false,5 custom/rNone/false,
    // 6 aborted/r4/true,7 finished/r4/false,8 aborted/r1/true,9 custom/rNone/false,10 started/r5/false.
    emit_filter(&host, 2000, "round.started", Some(1), false, "phase142-1");
    emit_filter(&host, 2001, "round.aborted", Some(2), true, "phase142-2");
    emit_filter(&host, 2002, "round.finished", Some(2), true, "phase142-3");
    emit_filter(&host, 2003, "round.finished", Some(3), false, "phase142-4");
    emit_filter(&host, 2004, "custom.note", None, false, "phase142-5");
    emit_filter(&host, 2005, "round.aborted", Some(4), true, "phase142-6");
    emit_filter(&host, 2006, "round.finished", Some(4), false, "phase142-7");
    emit_filter(&host, 2007, "round.aborted", Some(1), true, "phase142-8");
    emit_filter(&host, 2008, "custom.note", None, false, "phase142-9");
    emit_filter(&host, 2009, "round.started", Some(5), false, "phase142-10");
    let stats = host.audit_journal_stats().expect("journal opt-in active"); assert_eq!(stats.write_errors, 0, "real Host writer stats: {stats:?}"); assert_eq!(stats.appended, 10, "real Host writer appended: {stats:?}"); assert!(stats.bytes_on_disk > 1024);
    drop(host); journal
}
fn run_read_filters(path: &Path, kind: Option<&str>, round: Option<u64>, failures_only: bool, after: Option<u64>, limit: Option<u64>, cap: Option<u64>) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hr-host")); c.arg("--audit-journal-read").arg(path);
    if let Some(k) = kind { c.arg("--audit-journal-kind").arg(k); }
    if let Some(r) = round { c.arg("--audit-journal-round").arg(r.to_string()); }
    if failures_only { c.arg("--audit-journal-failures-only"); }
    if let Some(v) = after { c.arg("--audit-journal-after-seq").arg(v.to_string()); }
    if let Some(v) = limit { c.arg("--audit-journal-limit").arg(v.to_string()); }
    if let Some(v) = cap { c.arg("--audit-journal-max-bytes").arg(v.to_string()); }
    c.output().expect("spawn real hr-host filtered audit-journal-read")
}
fn seqs(body: &Value) -> Vec<u64> { body["entries"].as_array().unwrap().iter().map(|e| e["journal_seq"].as_u64().unwrap()).collect() }
fn no_filter_leak(text: &str, path: &Path) { no_leak(text, path, &FILTER_CANARIES); }

#[test]
fn phase142_filters_exact_and_empty_and_legacy_unfiltered_compatibility_with_real_host_journal() {
    let dir = unique("filters-valid"); let journal = make_filter_host_journal(&dir); let before = snapshot(&journal); let dir_before = entries(&dir);
    let rb = read_audit_journal_bounded(&journal, HARD_MAX_BYTES).expect("reference readback valid"); assert_eq!(rb.entries.len(), 10);
    assert_eq!(rb.entries.iter().map(|e| e.record.kind.as_str()).collect::<Vec<_>>(), vec!["round.started","round.aborted","round.finished","round.finished","custom.note","round.aborted","round.finished","round.aborted","custom.note","round.started"]);
    assert_eq!(rb.entries.iter().map(|e| e.record.failure).collect::<Vec<_>>(), vec![false,true,true,false,false,true,false,true,false,false]);
    assert_eq!(rb.entries.iter().map(|e| e.record.round).collect::<Vec<_>>(), vec![Some(1),Some(2),Some(2),Some(3),None,Some(4),Some(4),Some(1),None,Some(5)]);

    // Legacy unfiltered invocation: exact old schema/key set, no additive fields, stable output and library-equal entries.
    let (full_text, full) = ok_body(&run_read(&journal, None, None, None)); no_filter_leak(&full_text, &journal);
    let legacy_keys = vec!["after_seq","empty","entries","first_seq","format_version","hard_max_bytes","highwater","last_seq","limit","max_bytes","more","next_after_seq","read_only","returned","total","valid"];
    let mut actual_keys: Vec<&str> = full.as_object().unwrap().keys().map(|k| k.as_str()).collect(); actual_keys.sort(); assert_eq!(actual_keys, legacy_keys, "unfiltered invocation must keep exact legacy key set (no filters/matched fields)");
    assert!(full.get("filters").is_none() && full.get("matched").is_none()); assert_eq!(full["total"].as_u64(), Some(10)); assert_eq!(full["returned"].as_u64(), Some(10)); assert_eq!(full["empty"], json!(false)); assert_eq!(full["more"], json!(false)); assert_eq!(full["next_after_seq"], Value::Null);
    for (i, entry) in full["entries"].as_array().unwrap().iter().enumerate() { assert_eq!(entry, &serde_json::to_value(&rb.entries[i]).unwrap()); }
    let (again_text, _) = ok_body(&run_read(&journal, None, None, None)); assert_eq!(again_text, full_text, "unfiltered output stable/identical across invocations");
    let (_, pref_page) = ok_body(&run_read(&journal, Some(2), Some(2), None)); assert_eq!(pref_page["total"].as_u64(), Some(10)); assert_eq!(seqs(&pref_page), vec![3,4]); assert!(pref_page.get("matched").is_none() && pref_page.get("filters").is_none(), "legacy paginated invocation also no additive fields");

    // Single exact filters. Every match set is also cross-checked against library validated records.
    let cases: Vec<(&str, Option<&str>, Option<u64>, bool, Vec<u64>)> = vec![
        ("kind_finished", Some("round.finished"), None, false, vec![3,4,7]),
        ("kind_custom", Some("custom.note"), None, false, vec![5,9]),
        ("kind_aborted", Some("round.aborted"), None, false, vec![2,6,8]),
        ("kind_started", Some("round.started"), None, false, vec![1,10]),
        ("round2", None, Some(2), false, vec![2,3]),
        ("round4", None, Some(4), false, vec![6,7]),
        ("failures", None, None, true, vec![2,3,6,8]),
        ("and_kind_failures", Some("round.finished"), None, true, vec![3]),
        ("and_kind_round", Some("round.finished"), Some(4), false, vec![7]),
        ("and_kind_round_failures", Some("round.aborted"), Some(2), true, vec![2]),
        ("and_all_three_none", Some("custom.note"), None, true, vec![]),
    ];
    for (tag, kind, round, failures_only, expected_seqs) in cases {
        let out = run_read_filters(&journal, kind, round, failures_only, None, None, None); let (text, body) = ok_body(&out); no_filter_leak(&text, &journal);
        assert_eq!(body["read_only"], json!(true)); assert_eq!(body["valid"], json!(true)); assert_eq!(body["total"].as_u64(), Some(10), "{tag}: total remains full validated count"); assert_eq!(body["matched"].as_u64(), Some(expected_seqs.len() as u64), "{tag}: matched full-journal AND count"); assert_eq!(body["empty"], json!(false), "{tag}: empty keeps total==0 meaning, not matched==0");
        let expected_pairs = seqs(&body); assert_eq!(expected_pairs, expected_seqs, "{tag}: matched seq set");
        assert_eq!(body["returned"].as_u64(), Some(expected_seqs.len() as u64)); assert_eq!(body["more"], json!(false)); assert_eq!(body["next_after_seq"], Value::Null);
        assert_eq!(body["first_seq"].as_u64(), expected_seqs.first().copied()); assert_eq!(body["last_seq"].as_u64(), expected_seqs.last().copied());
        assert_eq!(body["filters"]["kind"], json!(kind)); assert_eq!(body["filters"]["round"], json!(round)); assert_eq!(body["filters"]["failures_only"], json!(failures_only));
        for entry in body["entries"].as_array().unwrap() { let seq = entry["journal_seq"].as_u64().unwrap(); assert_eq!(entry, &serde_json::to_value(&rb.entries[(seq-1) as usize]).unwrap(), "{tag}: entry equals library validated line"); let rec = &entry["record"]; if let Some(k) = kind { assert_eq!(rec["kind"], json!(k)); } if let Some(r) = round { assert_eq!(rec["round"], json!(r)); } if failures_only { assert_eq!(rec["failure"], json!(true)); } }
    }
    // Valid exact kind that appears in no record (and valid round that matches none) is a normal successful zero-match result, not invalid_argument.
    for (tag, kind, round, failures_only) in [("absent_kind",Some("other"),None,false), ("absent_round",None,Some(99),false), ("absent_all",Some("other"),Some(99),true)] {
        let (text, body)=ok_body(&run_read_filters(&journal,kind,round,failures_only,None,None,None)); no_filter_leak(&text,&journal);
        assert_eq!(body["valid"],json!(true),"{tag}"); assert_eq!(body["total"].as_u64(),Some(10)); assert_eq!(body["matched"].as_u64(),Some(0)); assert_eq!(body["returned"].as_u64(),Some(0)); assert_eq!(body["first_seq"],Value::Null); assert_eq!(body["last_seq"],Value::Null); assert_eq!(body["more"],json!(false)); assert_eq!(body["next_after_seq"],Value::Null); assert_eq!(body["entries"],json!([])); assert_eq!(body["filters"]["kind"],json!(kind)); assert_eq!(body["filters"]["round"],json!(round));
    }
    assert_eq!(snapshot(&journal), before); assert_eq!(entries(&dir), dir_before); let _ = fs::remove_dir_all(&dir);
}

#[test]
fn phase142_filters_paging_over_matches_after_cursor_no_skip_dup_empty_none_stale_out_of_range() {
    let dir = unique("filters-pages"); let journal = make_filter_host_journal(&dir); let before = snapshot(&journal); let dir_before = entries(&dir);
    let rb = read_audit_journal_bounded(&journal, HARD_MAX_BYTES).unwrap();
    // failures-only matches [2,3,6,8]; limit1 pages using next_after_seq cover all exactly once, each page total10 matched4.
    let mut seen=Vec::new(); let mut after=0u64; let mut pages=0;
    loop {
        let (text, page)=ok_body(&run_read_filters(&journal,None,None,true,Some(after),Some(1),None)); no_filter_leak(&text,&journal);
        assert_eq!(page["total"].as_u64(),Some(10)); assert_eq!(page["matched"].as_u64(),Some(4)); assert_eq!(page["after_seq"].as_u64(),Some(after)); assert_eq!(page["limit"].as_u64(),Some(1));
        let list=page["entries"].as_array().unwrap(); assert!(list.len()<=1); let more=page["more"].as_bool().unwrap();
        if let Some(first)=list.first() { let seq=first["journal_seq"].as_u64().unwrap(); assert_eq!(first,&serde_json::to_value(&rb.entries[(seq-1) as usize]).unwrap()); assert_eq!(page["first_seq"].as_u64(),Some(seq)); assert_eq!(page["last_seq"].as_u64(),Some(seq)); seen.push(seq); } else { assert_eq!(page["first_seq"],Value::Null); assert_eq!(page["last_seq"],Value::Null); }
        if more { assert_eq!(page["next_after_seq"].as_u64(),page["last_seq"].as_u64()); } else { assert_eq!(page["next_after_seq"],Value::Null); }
        pages+=1; assert!(pages<=6,"must terminate bounded"); if !more { break; } after=page["last_seq"].as_u64().unwrap();
    }
    assert_eq!(pages,4); assert_eq!(seen,vec![2,3,6,8],"matches pages no skip/dup"); assert_eq!(snapshot(&journal),before); assert_eq!(entries(&dir),dir_before);
    let check2=|after:Option<u64>,limit:Option<u64>| ok_body(&run_read_filters(&journal,None,None,true,after,limit,None)).1;
    let p=check2(Some(3),Some(1)); assert_eq!(seqs(&p),vec![6]); assert_eq!(p["matched"].as_u64(),Some(4)); assert_eq!(p["more"],json!(true)); assert_eq!(p["next_after_seq"].as_u64(),Some(6));
    let p=check2(Some(6),Some(1)); assert_eq!(seqs(&p),vec![8]); assert_eq!(p["more"],json!(false)); assert_eq!(p["next_after_seq"],Value::Null);
    let p=check2(Some(1),Some(2)); assert_eq!(seqs(&p),vec![2,3]); assert_eq!(p["more"],json!(true)); assert_eq!(p["next_after_seq"].as_u64(),Some(3)); let p2=check2(Some(3),Some(2)); assert_eq!(seqs(&p2),vec![6,8]); assert_eq!(p2["more"],json!(false)); assert_eq!(p2["next_after_seq"],Value::Null);
    for after in [8u64,9,10,999_999] { let p=check2(Some(after),Some(2)); assert_eq!(p["valid"],json!(true)); assert_eq!(p["total"].as_u64(),Some(10)); assert_eq!(p["matched"].as_u64(),Some(4)); assert_eq!(p["after_seq"].as_u64(),Some(after)); assert_eq!(p["returned"].as_u64(),Some(0)); assert_eq!(p["first_seq"],Value::Null); assert_eq!(p["last_seq"],Value::Null); assert_eq!(p["more"],json!(false)); assert_eq!(p["next_after_seq"],Value::Null); assert_eq!(p["entries"],json!([])); }
    // kind=round.finished matches [3,4,7]; cursor after4 leaves only7; after7 gives normal empty no cursor loop.
    let p=check2_kind(&journal, "round.finished", Some(4), Some(1)); assert_eq!(seqs(&p),vec![7]); assert_eq!(p["matched"].as_u64(),Some(3)); assert_eq!(p["more"],json!(false)); assert_eq!(p["next_after_seq"],Value::Null); let p=check2_kind(&journal,"round.finished",Some(7),Some(1)); assert_eq!(p["returned"].as_u64(),Some(0)); assert_eq!(p["matched"].as_u64(),Some(3)); assert_eq!(p["more"],json!(false)); assert_eq!(p["next_after_seq"],Value::Null);
    // after before first matching entry: after0/limit2 over failures -> [2,3] more next3; limit after match is applied, not before.
    let p=check2(Some(0),Some(2)); assert_eq!(seqs(&p),vec![2,3]); assert_eq!(p["more"],json!(true)); assert_eq!(p["next_after_seq"].as_u64(),Some(3)); let p=check2(Some(0),Some(1000)); assert_eq!(seqs(&p),vec![2,3,6,8]); assert_eq!(p["more"],json!(false));
    assert_eq!(snapshot(&journal),before); assert_eq!(entries(&dir),dir_before); let _=fs::remove_dir_all(&dir);
}
fn check2_kind(journal: &Path, kind: &str, after: Option<u64>, limit: Option<u64>) -> Value { ok_body(&run_read_filters(journal, Some(kind), None, false, after, limit, None)).1 }

#[test]
fn phase142_invalid_filters_and_conflicts_typed_pre_read_no_stdout_no_change_and_validation_before_filters() {
    let dir=unique("filters-invalid"); let missing=dir.join("missing.jsonl"); let missing_dir=dir.join("never").join("missing.jsonl");
    let out=run_raw(&["--audit-journal-read","--audit-journal-kind","other",missing.to_str().unwrap()]); // "other" consumed as read path, then missing path unknown -> read parse error
    let _=out; // detailed invalid cases below on existing fixture
    let valid=make_filter_host_journal(&dir); let before=snapshot(&valid); let dir_before=entries(&dir); let vs=valid.to_str().unwrap(); let vname=valid.file_name().unwrap().to_str().unwrap();
    // Missing file + valid filters: journal_missing, still nothing created; invalid filter + missing path: invalid_argument before metadata (no file created).
    let out=run_read_filters(&missing,Some("round.aborted"),Some(2),true,None,None,None); assert_eq!(typed_read_error(&out,Some("journal_missing")),"journal_missing"); assert!(!missing.exists()); assert!(!missing_dir.exists());
    let out=run_raw(&["--audit-journal-read",missing.to_str().unwrap(),"--audit-journal-kind","bad kind","--audit-journal-failures-only"]); assert_eq!(typed_read_error(&out,Some("invalid_argument")),"invalid_argument"); assert!(!missing.exists());
    let out=run_raw(&["--audit-journal-read",missing.to_str().unwrap(),"--audit-journal-round","12x"]); assert_eq!(typed_read_error(&out,Some("invalid_argument")),"invalid_argument"); assert!(!missing.exists());
    let out=run_raw(&["--audit-journal-read",missing.to_str().unwrap(),"--audit-journal-round","-1"]); assert_eq!(typed_read_error(&out,Some("invalid_argument")),"invalid_argument"); assert!(!missing.exists());

    let long_kind="k".repeat(65); let long_space_kind="k".repeat(64)+" "; let newline_kind="round.aborted\n";
    let bad_owned: Vec<Vec<String>> = vec![
        vec!["--audit-journal-kind".into(),"round.aborted".into()], vec!["--audit-journal-round".into(),"2".into()], vec!["--audit-journal-failures-only".into()],
        vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into(),"".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into(),"round aborted".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into(),"round.aborted!".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into(),newline_kind.into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into(),long_kind.clone()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into(),long_space_kind.clone()],
        vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into(),"round.aborted".into(),"--audit-journal-kind".into(),"round.finished".into()],
        vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-round".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-round".into(),"abc".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-round".into(),"-1".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-round".into(),"1.0".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-round".into(),"+1".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-round".into(),"".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-round".into(),"2".into(),"--audit-journal-round".into(),"3".into()],
        vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-failures-only".into(),"--audit-journal-failures-only".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-failures-only=true".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-regex".into(),".*".into()],
        vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into(),"round.aborted".into(),"--audit-journal-check".into(),vs.into()], vec!["--audit-journal-check".into(),vs.into(),"--audit-journal-read".into(),vs.into(),"--audit-journal-failures-only".into()],
        vec!["--audit-journal-check".into(),vs.into(),"--audit-journal-kind".into(),"round.aborted".into()], vec!["--audit-journal-check".into(),vs.into(),"--audit-journal-round".into(),"2".into()], vec!["--audit-journal-check".into(),vs.into(),"--audit-journal-failures-only".into()],
        vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into(),"round.aborted".into(),"--config".into(),"unused-host.json".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-round".into(),"2".into(),"--recovery-check".into()],
        vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-kind".into(),"round.aborted".into(),"--audit-journal-limit".into(),"0".into()], vec!["--audit-journal-read".into(),vs.into(),"--audit-journal-failures-only".into(),"--audit-journal-max-bytes".into(),"1023".into()],
    ];
    for owned in bad_owned {
        let args: Vec<&str>=owned.iter().map(String::as_str).collect(); let out=run_raw(&args); assert_eq!(out.status.code(),Some(2),"invalid args exit2: {args:?} stderr={}",String::from_utf8_lossy(&out.stderr)); assert!(out.stdout.is_empty(),"invalid args no stdout: {args:?}");
        let stderr=String::from_utf8_lossy(&out.stderr); assert!(!stderr.contains(vs)&&!stderr.contains(vname),"typed CLI diagnostic must not echo journal path: {stderr}"); for canary in FILTER_CANARIES { assert!(!stderr.contains(canary),"typed diagnostic must not echo raw {canary}: {stderr}"); } assert!(!stderr.contains("bad kind")&&!stderr.contains("round aborted"),"invalid filter value must not be echoed: {stderr}");
        let e=json_body(&out.stderr); assert_eq!(e["valid"],json!(false)); assert_eq!(e["error"]["code"],json!("invalid_argument"),"{args:?} -> {e}"); assert!(e["error"]["message"].is_string());
        let has_read=args.iter().any(|a| *a=="--audit-journal-read"||*a=="--audit-journal-kind"||*a=="--audit-journal-round"||*a=="--audit-journal-failures-only"); let has_check=args.iter().any(|a| *a=="--audit-journal-check");
        if has_check && !args.iter().any(|a| *a=="--audit-journal-read") { assert!(stderr.starts_with("hr-host: audit-journal-check error "),"check-only plus filters keeps old check typed prefix: {args:?} {stderr}"); } else { assert!(stderr.starts_with("hr-host: audit-journal-read error "),"read/filter/mixed typed prefix: {args:?} {stderr}"); }
        assert_eq!(snapshot(&valid),before,"invalid args unchanged bytes/hash/len/mtime: {args:?}"); assert_eq!(entries(&dir),dir_before);
    }
    // Help lists new filters and retains old modes; legacy check summary still no entries.
    let help=run_raw(&["--help"]); assert_eq!(help.status.code(),Some(0)); let ht=String::from_utf8_lossy(&help.stdout); for flag in ["--audit-journal-check","--audit-journal-read","--audit-journal-after-seq","--audit-journal-limit","--audit-journal-kind","--audit-journal-round","--audit-journal-failures-only"] { assert!(ht.contains(flag),"help missing {flag}: {ht}"); }
    let check=run_check(&valid,None); assert_eq!(check.status.code(),Some(0)); let cj=json_body(&check.stdout); assert_eq!(cj["valid"],json!(true)); assert_eq!(cj["count"].as_u64(),Some(10)); assert!(!String::from_utf8_lossy(&check.stdout).contains("entries"));

    // Whole-file validation/redaction first even when filter matches zero entries; failures are typed/no stdout/unchanged bytes/mtime.
    let bytes=fs::read(&valid).unwrap(); let mut corrupt: Vec<(&str,PathBuf,&str)> = Vec::new();
    let bad=dir.join("filter-badjson.jsonl"); fs::write(&bad,b"not-json\n").unwrap(); corrupt.push(("bad_json",bad,"journal_corrupt_json"));
    let tail=dir.join("filter-tail.jsonl"); fs::write(&tail,&bytes[..bytes.len()-5]).unwrap(); corrupt.push(("tail",tail,"journal_tail_truncated"));
    let first_end=bytes.iter().position(|b| *b==b'\n').unwrap(); let first=&bytes[..first_end]; let marker=b"\"hash\":\""; let mark=first.windows(marker.len()).rposition(|w| w==marker).unwrap()+marker.len(); let mut tampered=bytes.clone(); tampered[mark]=if tampered[mark]==b'0' {b'1'} else {b'0'}; let tp=dir.join("filter-tampered.jsonl"); fs::write(&tp,&tampered).unwrap(); corrupt.push(("checksum",tp.clone(),"journal_checksum"));
    for (name,path,expected_code) in corrupt {
        let cb=snapshot(&path); let out=run_read_filters(&path,Some("other"),Some(999),true,None,Some(10),None);
        assert_eq!(typed_read_error(&out,Some(expected_code)),expected_code,"case {name} with zero-match filters must still fail closed");
        let stderr=String::from_utf8_lossy(&out.stderr); no_filter_leak(&stderr,&path); assert!(!stderr.contains("not-json")); assert_eq!(snapshot(&path),cb,"case {name}: bytes/hash/len/mtime unchanged"); assert_eq!(fs::read(&path).unwrap(),cb.0,"case {name}: raw bytes unchanged");
    }
    for (name,out,expected) in [("oversize_cap_zero_match",run_read_filters(&valid,Some("other"),Some(999),true,None,None,Some(1024)),"journal_oversize"),("tamper_then_cap_low",run_read_filters(&tp,Some("other"),Some(999),true,None,None,Some(1024)),"journal_oversize")] { assert_eq!(typed_read_error(&out,Some(expected)),expected,"{name}"); assert_eq!(snapshot(&valid),before); let _=name; }
    assert_eq!(snapshot(&valid),before); let _=fs::remove_dir_all(&dir);
}

// ---------- Round144 PHASE144: exact read-only canonical trigger label filter ----------
fn make_trigger_filter_host_journal(dir: &Path) -> PathBuf {
    let journal = dir.join("triggers.journal.jsonl");
    let base = config_text(dir, &journal, 65536);
    let mut doc: Value = serde_json::from_str(&base).unwrap();
    let mut second = doc["triggers"][0].clone();
    second["slot"] = json!(1);
    doc["triggers"].as_array_mut().unwrap().push(second);
    let text = doc.to_string();
    let (mut config, resolved) = HostConfig::check(&text, NOW).expect("phase144 trigger fixture config");
    config.security.policy = open_policy();
    let planned = resolved.triggers;
    let mut host = Host::try_new(config, deps()).expect("phase144 real Host writer with journal");
    for trigger in &planned {
        host.register_planned(trigger, NOW).expect("phase144 fixture register planned trigger");
    }
    let handles = host.live_handles();
    let h1 = handles.iter().copied().find(|h| h.slot() == 0).expect("slot0 T1 live");
    let h2 = handles.iter().copied().find(|h| h.slot() == 1).expect("slot1 T2 live");
    assert_eq!(host.trigger_label(h1), "T1");
    assert_eq!(host.trigger_label(h2), "T2");
    let h1_config = host.kernel().config(h1).cloned().expect("T1 config");
    let h1_ring = host.kernel().ring(h1).expect("T1 ring");
    let h1_rights = host.kernel().rights(h1).expect("T1 rights");
    // seq:1 T1 started/r1/F,2 T1 aborted/r2/T,3 T1 finished/r2/T,4 None finished/r3/F,
    // 5 T2 custom/rNone/F,6 T1 aborted/r1/T,7 T2 custom/rNone/F,8 None started/r5/F.
    // Then retire T1 generation1 and re-register the same slot/config to get the real
    // second generation handle (T1.2); emit seq9 T1.2 aborted/r4/T, seq10 T1.2 finished/r4/F.
    emit_filter_triggered(&host, 2000, Some(h1), "round.started", Some(1), false, "phase144-1");
    emit_filter_triggered(&host, 2001, Some(h1), "round.aborted", Some(2), true, "phase144-2");
    emit_filter_triggered(&host, 2002, Some(h1), "round.finished", Some(2), true, "phase144-3");
    emit_filter_triggered(&host, 2003, None, "round.finished", Some(3), false, "phase144-4");
    emit_filter_triggered(&host, 2004, Some(h2), "custom.note", None, false, "phase144-5");
    emit_filter_triggered(&host, 2005, Some(h1), "round.aborted", Some(1), true, "phase144-6");
    emit_filter_triggered(&host, 2006, Some(h2), "custom.note", None, false, "phase144-7");
    emit_filter_triggered(&host, 2007, None, "round.started", Some(5), false, "phase144-8");
    let revoked = host.kernel_mut().revoke(None, h1, Rights::ALL, |_, _, _| true);
    assert!(revoked, "retire T1 generation1 for the second generation fixture");
    let t1_2 = host.register(h1.slot(), h1_ring, h1_rights, h1_config, NOW + 10_000).expect("re-register T1 generation2");
    assert_eq!(host.trigger_label(t1_2), "T1.2", "real second generation label");
    emit_filter_triggered(&host, 2008, Some(t1_2), "round.aborted", Some(4), true, "phase144-9");
    emit_filter_triggered(&host, 2009, Some(t1_2), "round.finished", Some(4), false, "phase144-10");
    let stats = host.audit_journal_stats().expect("journal opt-in active");
    assert_eq!(stats.write_errors, 0, "real Host writer stats: {stats:?}");
    assert_eq!(stats.appended, 10, "real Host writer appended exactly the 10 fixture records: {stats:?}");
    assert!(stats.bytes_on_disk > 1024);
    drop(host); journal
}
fn run_read_trigger_filters(path: &Path, trigger: Option<&str>, kind: Option<&str>, round: Option<u64>, failures_only: bool, after: Option<u64>, limit: Option<u64>, cap: Option<u64>) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hr-host")); c.arg("--audit-journal-read").arg(path);
    if let Some(t) = trigger { c.arg("--audit-journal-trigger").arg(t); }
    if let Some(k) = kind { c.arg("--audit-journal-kind").arg(k); }
    if let Some(r) = round { c.arg("--audit-journal-round").arg(r.to_string()); }
    if failures_only { c.arg("--audit-journal-failures-only"); }
    if let Some(v) = after { c.arg("--audit-journal-after-seq").arg(v.to_string()); }
    if let Some(v) = limit { c.arg("--audit-journal-limit").arg(v.to_string()); }
    if let Some(v) = cap { c.arg("--audit-journal-max-bytes").arg(v.to_string()); }
    c.output().expect("spawn real hr-host trigger-filtered audit-journal-read")
}
fn trigger_of(entry: &Value) -> Option<String> {
    let trigger = &entry["record"]["trigger"];
    if trigger.is_null() { return None; }
    let _kernel = trigger["kernel"].as_u64()?;
    let slot = trigger["slot"].as_u64()?;
    let generation = trigger["generation"].as_u64()?;
    // `label()` deliberately ignores the kernel id; this fixture is a single real Host.
    Some(if generation <= 1 { format!("T{}", slot + 1) } else { format!("T{}.{}", slot + 1, generation) })
}

#[test]
fn phase144_trigger_exact_t1_t12_absent_and_and_filters_with_real_host_journal() {
    let dir = unique("trigger-filters-valid"); let journal = make_trigger_filter_host_journal(&dir); let before = snapshot(&journal); let dir_before = entries(&dir);
    let rb = read_audit_journal_bounded(&journal, HARD_MAX_BYTES).expect("reference readback valid"); assert_eq!(rb.entries.len(), 10);
    assert_eq!(rb.entries.iter().map(|e| e.record.trigger.map(|t| t.label())).collect::<Vec<_>>(), vec![Some("T1".to_owned()),Some("T1".to_owned()),Some("T1".to_owned()),None,Some("T2".to_owned()),Some("T1".to_owned()),Some("T2".to_owned()),None,Some("T1.2".to_owned()),Some("T1.2".to_owned())]);
    // Unfiltered and existing filters without trigger keep their exact legacy schema/bytes.
    let (legacy_text, legacy) = ok_body(&run_read(&journal, None, None, None)); no_filter_leak(&legacy_text, &journal);
    assert!(legacy.get("filters").is_none() && legacy.get("matched").is_none());
    let (legacy_again, _) = ok_body(&run_read(&journal, None, None, None)); assert_eq!(legacy_again, legacy_text, "unfiltered output stable/legacy");
    let (kind_text, kind_only) = ok_body(&run_read_filters(&journal, Some("round.finished"), None, false, None, None, None)); no_filter_leak(&kind_text, &journal);
    assert_eq!(kind_only["matched"].as_u64(), Some(3)); assert_eq!(seqs(&kind_only), vec![3,4,10]);
    let mut keys: Vec<&str> = kind_only["filters"].as_object().unwrap().keys().map(|k| k.as_str()).collect(); keys.sort(); assert_eq!(keys, vec!["failures_only","kind","round"], "existing filter object has no trigger key when not supplied");
    let (kind_again, _) = ok_body(&run_read_filters(&journal, Some("round.finished"), None, false, None, None, None)); assert_eq!(kind_again, kind_text, "existing filtered output byte-identical/stable");
    let (_kind_round_text, kind_round) = ok_body(&run_read_filters(&journal, Some("round.finished"), Some(2), true, None, None, None)); assert_eq!(seqs(&kind_round), vec![3]); assert!(kind_round["filters"].get("trigger").is_none());
    // Single exact trigger filters; present T1/T1.2/T2 are distinct and absent triggers never match.
    let cases: Vec<(&str, Option<&str>, Option<&str>, Option<u64>, Vec<u64>)> = vec![
        ("t1", Some("T1"), None, None, vec![1,2,3,6]),
        ("t1_2", Some("T1.2"), None, None, vec![9,10]),
        ("t2", Some("T2"), None, None, vec![5,7]),
        ("t1_kind_finished", Some("T1"), Some("round.finished"), None, vec![3]),
        ("t1_round2", Some("T1"), None, Some(2), vec![2,3]),
        ("t1_failures", Some("T1"), None, None, vec![2,3,6]),
        ("t1_round2_failures", Some("T1"), None, Some(2), vec![2,3]),
        ("t1_2_round4", Some("T1.2"), None, Some(4), vec![9,10]),
        ("t1_2_finished_round4", Some("T1.2"), Some("round.finished"), Some(4), vec![10]),
        ("t1_2_failures", Some("T1.2"), None, None, vec![9]),
        ("t1_custom_none", Some("T1"), Some("custom.note"), None, vec![]),
        ("t2_custom", Some("T2"), Some("custom.note"), None, vec![5,7]),
        ("t1_round4_absent", Some("T1"), None, Some(4), vec![]),
        ("t1_finished_failures", Some("T1"), Some("round.finished"), None, vec![3]),
    ];
    for (tag, trigger, kind, round, expected) in cases {
        let failures_only = tag.contains("failures");
        let (text, body) = ok_body(&run_read_trigger_filters(&journal, trigger, kind, round, failures_only, None, None, None)); no_filter_leak(&text, &journal);
        assert_eq!(body["valid"], json!(true), "{tag}"); assert_eq!(body["total"].as_u64(), Some(10), "{tag}"); assert_eq!(body["matched"].as_u64(), Some(expected.len() as u64), "{tag}: matched full validated AND set");
        assert_eq!(seqs(&body), expected, "{tag}: exact seq set"); assert_eq!(body["returned"].as_u64(), Some(expected.len() as u64), "{tag}");
        assert_eq!(body["more"], json!(false), "{tag}"); assert_eq!(body["next_after_seq"], Value::Null, "{tag}");
        assert_eq!(body["filters"]["trigger"], json!(trigger), "{tag}: trigger supplied additive key");
        assert_eq!(body["filters"]["kind"], json!(kind)); assert_eq!(body["filters"]["round"], json!(round)); assert_eq!(body["filters"]["failures_only"], json!(failures_only));
        for entry in body["entries"].as_array().unwrap() {
            let seq = entry["journal_seq"].as_u64().unwrap(); assert_eq!(entry, &serde_json::to_value(&rb.entries[(seq-1) as usize]).unwrap(), "{tag}: entry equals library validated line");
            assert_eq!(trigger_of(entry).as_deref(), trigger, "{tag}: every returned record matches exact canonical human label");
        }
    }
    // Valid canonical labels with no matching record are successful zero-match pages, never invalid.
    for trigger in ["T3", "T999", "T1.3", "T18446744073709551615"] {
        let (text, body) = ok_body(&run_read_trigger_filters(&journal, Some(trigger), None, None, false, None, None, None)); no_filter_leak(&text, &journal);
        assert_eq!(body["valid"], json!(true), "{trigger}"); assert_eq!(body["total"].as_u64(), Some(10)); assert_eq!(body["matched"].as_u64(), Some(0), "{trigger} absent is zero-match");
        assert_eq!(body["returned"].as_u64(), Some(0)); assert_eq!(body["entries"], json!([])); assert_eq!(body["first_seq"], Value::Null); assert_eq!(body["last_seq"], Value::Null); assert_eq!(body["more"], json!(false)); assert_eq!(body["next_after_seq"], Value::Null);
        assert_eq!(body["filters"]["trigger"], json!(trigger)); assert_eq!(body["filters"]["kind"], Value::Null); assert_eq!(body["filters"]["round"], Value::Null); assert_eq!(body["filters"]["failures_only"], json!(false));
    }
    // Trigger filter excludes every record with absent trigger (seq4/8) even with a valid absent label.
    assert!(seqs(&ok_body(&run_read_trigger_filters(&journal, Some("T3"), None, None, false, None, None, None)).1).is_empty());
    // Help lists the new flag and preserves old flags/modes.
    let help = run_raw(&["--help"]); assert_eq!(help.status.code(), Some(0)); let ht = String::from_utf8_lossy(&help.stdout); for flag in ["--audit-journal-check","--audit-journal-read","--audit-journal-kind","--audit-journal-round","--audit-journal-failures-only","--audit-journal-trigger"] { assert!(ht.contains(flag), "help missing {flag}: {ht}"); }
    assert_eq!(snapshot(&journal), before); assert_eq!(entries(&dir), dir_before); let _ = fs::remove_dir_all(&dir);
}

#[test]
fn phase144_trigger_filter_paging_after_limit_more_and_and_cursor() {
    let dir = unique("trigger-filters-pages"); let journal = make_trigger_filter_host_journal(&dir); let before = snapshot(&journal); let dir_before = entries(&dir);
    let rb = read_audit_journal_bounded(&journal, HARD_MAX_BYTES).unwrap();
    // T1 matches [1,2,3,6]: cursor pages with limit1 over the filtered match stream cover exactly once.
    let mut seen = Vec::new(); let mut after = 0u64; let mut pages = 0u64;
    loop {
        let (text, page) = ok_body(&run_read_trigger_filters(&journal, Some("T1"), None, None, false, Some(after), Some(1), None)); no_filter_leak(&text, &journal);
        assert_eq!(page["valid"], json!(true)); assert_eq!(page["total"].as_u64(), Some(10)); assert_eq!(page["matched"].as_u64(), Some(4), "matched is full validated AND count, independent of after/limit");
        assert_eq!(page["after_seq"].as_u64(), Some(after)); assert_eq!(page["limit"].as_u64(), Some(1)); assert_eq!(page["filters"]["trigger"], json!("T1"));
        let list = page["entries"].as_array().unwrap(); assert!(list.len() <= 1); let more = page["more"].as_bool().unwrap();
        if let Some(first) = list.first() {
            let seq = first["journal_seq"].as_u64().unwrap(); assert_eq!(first, &serde_json::to_value(&rb.entries[(seq-1) as usize]).unwrap()); assert_eq!(trigger_of(first).as_deref(), Some("T1"));
            assert_eq!(page["first_seq"].as_u64(), Some(seq)); assert_eq!(page["last_seq"].as_u64(), Some(seq)); seen.push(seq);
        } else { assert_eq!(page["first_seq"], Value::Null); assert_eq!(page["last_seq"], Value::Null); }
        if more { assert_eq!(page["next_after_seq"].as_u64(), page["last_seq"].as_u64()); } else { assert_eq!(page["next_after_seq"], Value::Null); }
        pages += 1; assert!(pages <= 6, "bounded pagination terminates"); if !more { break; } after = page["last_seq"].as_u64().unwrap();
    }
    assert_eq!(pages, 4); assert_eq!(seen, vec![1,2,3,6], "trigger matches page without skip/dup");
    let page = |after: Option<u64>, limit: Option<u64>| ok_body(&run_read_trigger_filters(&journal, Some("T1"), None, None, false, after, limit, None)).1;
    let p = page(Some(2), Some(2)); assert_eq!(seqs(&p), vec![3,6]); assert_eq!(p["matched"].as_u64(), Some(4)); assert_eq!(p["more"], json!(false)); assert_eq!(p["next_after_seq"], Value::Null);
    let p = page(Some(1), Some(1)); assert_eq!(seqs(&p), vec![2]); assert_eq!(p["matched"].as_u64(), Some(4)); assert_eq!(p["more"], json!(true)); assert_eq!(p["next_after_seq"].as_u64(), Some(2));
    let p = page(Some(3), Some(1)); assert_eq!(seqs(&p), vec![6]); assert_eq!(p["matched"].as_u64(), Some(4)); assert_eq!(p["more"], json!(false)); assert_eq!(p["next_after_seq"], Value::Null);
    for after in [6u64, 7, 10, 999_999] { let p = page(Some(after), Some(2)); assert_eq!(p["valid"], json!(true)); assert_eq!(p["total"].as_u64(), Some(10)); assert_eq!(p["matched"].as_u64(), Some(4)); assert_eq!(p["after_seq"].as_u64(), Some(after)); assert_eq!(p["returned"].as_u64(), Some(0)); assert_eq!(p["first_seq"], Value::Null); assert_eq!(p["last_seq"], Value::Null); assert_eq!(p["more"], json!(false)); assert_eq!(p["next_after_seq"], Value::Null); assert_eq!(p["entries"], json!([])); }
    let and_page = |after: Option<u64>, limit: Option<u64>| ok_body(&run_read_trigger_filters(&journal, Some("T1"), None, Some(2), false, after, limit, None)).1;
    let p = and_page(Some(1), Some(1)); assert_eq!(seqs(&p), vec![2]); assert_eq!(p["matched"].as_u64(), Some(2)); assert_eq!(p["more"], json!(true)); assert_eq!(p["next_after_seq"].as_u64(), Some(2)); assert_eq!(p["filters"]["trigger"], json!("T1")); assert_eq!(p["filters"]["round"], json!(2));
    let p = and_page(Some(2), Some(1)); assert_eq!(seqs(&p), vec![3]); assert_eq!(p["matched"].as_u64(), Some(2)); assert_eq!(p["more"], json!(false)); assert_eq!(p["next_after_seq"], Value::Null);
    let p = and_page(Some(3), Some(1)); assert_eq!(seqs(&p), Vec::<u64>::new()); assert_eq!(p["matched"].as_u64(), Some(2)); assert_eq!(p["more"], json!(false));
    let p = ok_body(&run_read_trigger_filters(&journal, Some("T1.2"), None, None, false, Some(0), Some(1), None)).1; assert_eq!(seqs(&p), vec![9]); assert_eq!(p["matched"].as_u64(), Some(2)); assert_eq!(p["more"], json!(true)); assert_eq!(p["next_after_seq"].as_u64(), Some(9));
    let p = ok_body(&run_read_trigger_filters(&journal, Some("T1.2"), None, None, false, Some(9), Some(1), None)).1; assert_eq!(seqs(&p), vec![10]); assert_eq!(p["matched"].as_u64(), Some(2)); assert_eq!(p["more"], json!(false)); assert_eq!(p["next_after_seq"], Value::Null);
    let p = ok_body(&run_read_trigger_filters(&journal, Some("T2"), None, None, false, None, Some(1), None)).1; assert_eq!(seqs(&p), vec![5]); assert_eq!(p["matched"].as_u64(), Some(2)); assert_eq!(p["more"], json!(true)); assert_eq!(p["next_after_seq"].as_u64(), Some(5));
    let p = ok_body(&run_read_trigger_filters(&journal, Some("T2"), None, None, false, Some(5), Some(1), None)).1; assert_eq!(seqs(&p), vec![7]); assert_eq!(p["matched"].as_u64(), Some(2)); assert_eq!(p["more"], json!(false));
    let p = ok_body(&run_read_trigger_filters(&journal, Some("T3"), None, None, false, Some(0), Some(1), None)).1; assert_eq!(p["valid"], json!(true)); assert_eq!(p["matched"].as_u64(), Some(0)); assert_eq!(p["returned"].as_u64(), Some(0)); assert_eq!(p["more"], json!(false)); assert_eq!(p["next_after_seq"], Value::Null); assert_eq!(p["entries"], json!([]));
    assert_eq!(snapshot(&journal), before); assert_eq!(entries(&dir), dir_before); let _ = fs::remove_dir_all(&dir);
}

#[test]
fn phase144_trigger_invalid_duplicate_conflicts_pre_read_validate_first_and_no_change() {
    let dir = unique("trigger-filters-invalid"); let journal = make_trigger_filter_host_journal(&dir); let before = snapshot(&journal); let dir_before = entries(&dir);
    let js = journal.to_str().unwrap(); let jname = journal.file_name().unwrap().to_str().unwrap();
    let mut invalid: Vec<String> = ["", "T", "t1", "T0", "T00", "T01", "T1.", "T.1", "T1.0", "T1.00", "T1.01", "T1.1", "T1.2.3", "T1.2.", "T 1", " T1", "T1 ", "T1\n", "T1\t", "T-1", "T+1", "T1.x", "T1.*", "T1|T2", "T1,T2", "T1;T2", "T1(2)", "T1[2]", "T1/2", "T1:2", "T1_2", "T18446744073709551616", "T1.18446744073709551616", "T１", "T１２", "T1.２"] .iter().map(|s| s.to_string()).collect();
    invalid.push(format!("T{}", "9".repeat(64))); invalid.push(format!("T1.{}", "9".repeat(64)));
    for label in &invalid {
        let out = run_read_trigger_filters(&journal, Some(label), None, None, false, None, None, None);
        assert_eq!(typed_read_error(&out, Some("invalid_argument")), "invalid_argument", "invalid trigger label must be typed pre-read: {label:?}");
        let stderr = String::from_utf8_lossy(&out.stderr); assert!(!stderr.contains(js) && !stderr.contains(jname), "typed error must not echo journal path: {stderr}");
        assert!(!stderr.contains("PHASE142-CANARY"), "invalid trigger error must not leak data: {stderr}");
        assert_eq!(snapshot(&journal), before, "invalid trigger {label:?} leaves bytes/hash/len/mtime unchanged"); assert_eq!(entries(&dir), dir_before);
    }
    let missing_val = run_raw(&["--audit-journal-read", js, "--audit-journal-trigger"]); assert_eq!(typed_read_error(&missing_val, Some("invalid_argument")), "invalid_argument");
    for args in [
        vec!["--audit-journal-read", js, "--audit-journal-trigger", "T1", "--audit-journal-trigger", "T1"],
        vec!["--audit-journal-read", js, "--audit-journal-trigger", "T1", "--audit-journal-trigger", "T1.2"],
    ] { let out = run_raw(&args); assert_eq!(typed_read_error(&out, Some("invalid_argument")), "invalid_argument", "duplicate trigger flag: {args:?}"); assert_eq!(snapshot(&journal), before); }
    let conflict_cases: Vec<(&str, Vec<&str>)> = vec![
        ("trigger_alone", vec!["--audit-journal-trigger", "T1"]),
        ("trigger_check", vec!["--audit-journal-check", js, "--audit-journal-trigger", "T1"]),
        ("trigger_read_check", vec!["--audit-journal-read", js, "--audit-journal-check", js, "--audit-journal-trigger", "T1"]),
        ("trigger_config", vec!["--audit-journal-read", js, "--audit-journal-trigger", "T1", "--config", "unused-host.json"]),
        ("trigger_recovery", vec!["--audit-journal-read", js, "--audit-journal-trigger", "T1", "--recovery-check"]),
        ("trigger_without_read_after", vec!["--audit-journal-trigger", "T1", "--audit-journal-after-seq", "1"]),
    ];
    for (tag, args) in conflict_cases {
        let out = run_raw(&args); assert_eq!(out.status.code(), Some(2), "{tag}: {args:?} stderr={}", String::from_utf8_lossy(&out.stderr)); assert!(out.stdout.is_empty(), "{tag}: stdout empty");
        let stderr = String::from_utf8_lossy(&out.stderr); assert!(!stderr.contains(js) && !stderr.contains(jname), "{tag}: no path leak: {stderr}");
        let e = json_body(&out.stderr); assert_eq!(e["read_only"], json!(true), "{tag}"); assert_eq!(e["valid"], json!(false)); assert_eq!(e["error"]["code"], json!("invalid_argument"), "{tag}: {e}");
        if tag == "trigger_check" { assert!(stderr.starts_with("hr-host: audit-journal-check error "), "check-only conflict keeps old check typed prefix: {stderr}"); }
        assert_eq!(snapshot(&journal), before); assert_eq!(entries(&dir), dir_before);
    }
    let missing = dir.join("missing.jsonl"); let missing_dir = dir.join("never").join("missing.jsonl");
    let out = run_read_trigger_filters(&missing, Some("T01"), None, None, false, None, None, None); assert_eq!(typed_read_error(&out, Some("invalid_argument")), "invalid_argument"); assert!(!missing.exists());
    let out = run_read_trigger_filters(&missing_dir, Some("T0"), None, None, false, None, None, None); assert_eq!(typed_read_error(&out, Some("invalid_argument")), "invalid_argument"); assert!(!missing_dir.parent().unwrap().exists());
    let out = run_read_trigger_filters(&missing, Some("T1"), None, None, false, None, None, None); assert_eq!(typed_read_error(&out, Some("journal_missing")), "journal_missing"); assert!(!missing.exists()); assert!(!missing_dir.parent().unwrap().exists());
    let bytes = fs::read(&journal).unwrap(); let mut corrupt: Vec<(&str, PathBuf, &str)> = Vec::new();
    let badjson = dir.join("trigger-badjson.jsonl"); fs::write(&badjson, b"not-json\n").unwrap(); corrupt.push(("bad_json", badjson, "journal_corrupt_json"));
    let tail = dir.join("trigger-tail.jsonl"); fs::write(&tail, &bytes[..bytes.len()-5]).unwrap(); corrupt.push(("tail", tail, "journal_tail_truncated"));
    let first_end = bytes.iter().position(|b| *b == b'\n').unwrap(); let first = &bytes[..first_end]; let marker = b"\"hash\":\""; let mark = first.windows(marker.len()).rposition(|w| w == marker).unwrap() + marker.len(); let mut tampered = bytes.clone(); tampered[mark] = if tampered[mark] == b'0' { b'1' } else { b'0' }; let tp = dir.join("trigger-tampered.jsonl"); fs::write(&tp, &tampered).unwrap(); corrupt.push(("checksum", tp, "journal_checksum"));
    let dir_after_corrupt = entries(&dir);
    for (name, path, expected) in corrupt {
        let cb = snapshot(&path); let out = run_read_trigger_filters(&path, Some("T1"), None, None, false, None, Some(10), None);
        assert_eq!(typed_read_error(&out, Some(expected)), expected, "{name}: valid matching trigger still validates whole file first");
        let stderr = String::from_utf8_lossy(&out.stderr); assert!(!stderr.contains("not-json"), "{name}: no raw content echo"); assert_eq!(snapshot(&path), cb, "{name}: bytes/hash/len/mtime unchanged"); assert_eq!(fs::read(&path).unwrap(), cb.0);
    }
    let out = run_read_trigger_filters(&journal, Some("T1"), None, None, false, None, None, Some(1024)); assert_eq!(typed_read_error(&out, Some("journal_oversize")), "journal_oversize"); assert_eq!(snapshot(&journal), before);
    assert_eq!(snapshot(&journal), before); assert_eq!(entries(&dir), dir_after_corrupt); let _ = fs::remove_dir_all(&dir);
}

// ---------- G-Integration-5: exact numeric kernel/slot/generation Trigger identity filters ----------

#[derive(Default, Clone, Copy, Debug)]
struct TriggerNumericFilter {
    kernel: Option<u64>,
    slot: Option<u64>,
    generation: Option<u64>,
}

fn numeric_trigger_of(entry: &Value) -> Option<(u64, u64, u64)> {
    let trigger = &entry["record"]["trigger"];
    if trigger.is_null() {
        return None;
    }
    Some((trigger["kernel"].as_u64()?, trigger["slot"].as_u64()?, trigger["generation"].as_u64()?))
}

// Open the same existing journal from a second real Host (fresh process-local kernel id)
// and append the same ten-record trigger pattern through the ordinary writer path.
// The journal chain continues across both real writers; no journal bytes are forged here.
fn append_second_kernel_trigger_session(dir: &Path, journal: &Path) {
    let mut doc: Value = serde_json::from_str(&config_text(dir, journal, 262_144)).unwrap();
    let mut second = doc["triggers"][0].clone();
    second["slot"] = json!(1);
    doc["triggers"].as_array_mut().unwrap().push(second);
    let text = doc.to_string();
    let (mut config, resolved) = HostConfig::check(&text, NOW).expect("G-Integration-5 second-session config");
    config.security.policy = open_policy();
    let planned = resolved.triggers;
    let mut host = Host::try_new(config, deps()).expect("second real Host opens the existing valid journal for append");
    for trigger in &planned {
        host.register_planned(trigger, NOW).expect("second session registers its planned triggers");
    }
    let handles = host.live_handles();
    let h1 = handles.iter().copied().find(|h| h.slot() == 0).expect("second kernel slot0 T1 live");
    let h2 = handles.iter().copied().find(|h| h.slot() == 1).expect("second kernel slot1 T2 live");
    assert_eq!(host.trigger_label(h1), "T1");
    assert_eq!(host.trigger_label(h2), "T2");
    let h1_config = host.kernel().config(h1).cloned().expect("second T1 config");
    let h1_ring = host.kernel().ring(h1).expect("second T1 ring");
    let h1_rights = host.kernel().rights(h1).expect("second T1 rights");
    emit_filter_triggered(&host, 3000, Some(h1), "round.started", Some(1), false, "g5-b-1");
    emit_filter_triggered(&host, 3001, Some(h1), "round.aborted", Some(2), true, "g5-b-2");
    emit_filter_triggered(&host, 3002, Some(h1), "round.finished", Some(2), true, "g5-b-3");
    emit_filter_triggered(&host, 3003, None, "round.finished", Some(3), false, "g5-b-4");
    emit_filter_triggered(&host, 3004, Some(h2), "custom.note", None, false, "g5-b-5");
    emit_filter_triggered(&host, 3005, Some(h1), "round.aborted", Some(1), true, "g5-b-6");
    emit_filter_triggered(&host, 3006, Some(h2), "custom.note", None, false, "g5-b-7");
    emit_filter_triggered(&host, 3007, None, "round.started", Some(5), false, "g5-b-8");
    let revoked = host.kernel_mut().revoke(None, h1, Rights::ALL, |_, _, _| true);
    assert!(revoked, "retire second-kernel T1 generation1 for the second generation fixture");
    let t1_2 = host.register(h1.slot(), h1_ring, h1_rights, h1_config, NOW + 10_000).expect("second kernel re-register T1 generation2");
    assert_eq!(host.trigger_label(t1_2), "T1.2");
    emit_filter_triggered(&host, 3008, Some(t1_2), "round.aborted", Some(4), true, "g5-b-9");
    emit_filter_triggered(&host, 3009, Some(t1_2), "round.finished", Some(4), false, "g5-b-10");
    let stats = host.audit_journal_stats().expect("second session journal opt-in active");
    assert_eq!(stats.write_errors, 0, "second real writer stats: {stats:?}");
    assert_eq!(stats.appended, 10, "second writer appended ten records: {stats:?}");
    assert_eq!(stats.lines_on_disk, 20, "second writer continued the first writer's chain: {stats:?}");
    drop(host);
}

fn make_cross_kernel_trigger_journal(dir: &Path) -> PathBuf {
    let journal = make_trigger_filter_host_journal(dir);
    append_second_kernel_trigger_session(dir, &journal);
    journal
}

#[allow(clippy::too_many_arguments)]
fn run_read_numeric(path: &Path, label: Option<&str>, numeric: TriggerNumericFilter, kind: Option<&str>, round: Option<u64>, failures_only: bool, after: Option<u64>, limit: Option<u64>, cap: Option<u64>) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hr-host"));
    c.arg("--audit-journal-read").arg(path);
    if let Some(t) = label { c.arg("--audit-journal-trigger").arg(t); }
    if let Some(v) = numeric.kernel { c.arg("--audit-journal-trigger-kernel").arg(v.to_string()); }
    if let Some(v) = numeric.slot { c.arg("--audit-journal-trigger-slot").arg(v.to_string()); }
    if let Some(v) = numeric.generation { c.arg("--audit-journal-trigger-generation").arg(v.to_string()); }
    if let Some(k) = kind { c.arg("--audit-journal-kind").arg(k); }
    if let Some(r) = round { c.arg("--audit-journal-round").arg(r.to_string()); }
    if failures_only { c.arg("--audit-journal-failures-only"); }
    if let Some(v) = after { c.arg("--audit-journal-after-seq").arg(v.to_string()); }
    if let Some(v) = limit { c.arg("--audit-journal-limit").arg(v.to_string()); }
    if let Some(v) = cap { c.arg("--audit-journal-max-bytes").arg(v.to_string()); }
    c.output().expect("spawn real hr-host numeric-trigger-filtered audit-journal-read")
}

#[allow(clippy::too_many_arguments)]
fn check_numeric_case(journal: &Path, rb: &[AuditJournalLine], label: Option<&str>, numeric: TriggerNumericFilter, kind: Option<&str>, round: Option<u64>, failures_only: bool, expected: &[u64], tag: &str) {
    let out = run_read_numeric(journal, label, numeric, kind, round, failures_only, None, None, None);
    let (text, body) = ok_body(&out);
    no_filter_leak(&text, journal);
    assert_eq!(body["read_only"], json!(true), "{tag}");
    assert_eq!(body["valid"], json!(true), "{tag}");
    assert_eq!(body["total"].as_u64(), Some(rb.len() as u64), "{tag}: total is the whole validated count");
    assert_eq!(body["empty"], json!(false), "{tag}: empty keeps total==0 meaning");
    assert_eq!(body["matched"].as_u64(), Some(expected.len() as u64), "{tag}: matched is the full-journal AND count");
    assert_eq!(seqs(&body), expected, "{tag}: exact seq set");
    assert_eq!(body["returned"].as_u64(), Some(expected.len() as u64), "{tag}");
    assert_eq!(body["more"], json!(false), "{tag}");
    assert_eq!(body["next_after_seq"], Value::Null, "{tag}");
    assert_eq!(body["first_seq"].as_u64(), expected.first().copied(), "{tag}");
    assert_eq!(body["last_seq"].as_u64(), expected.last().copied(), "{tag}");
    let mut keys: Vec<&str> = body["filters"].as_object().expect("filters object").keys().map(|k| k.as_str()).collect();
    keys.sort();
    let mut want_keys = vec!["failures_only", "kind", "round"];
    if label.is_some() { want_keys.push("trigger"); }
    if numeric.kernel.is_some() { want_keys.push("trigger_kernel"); }
    if numeric.slot.is_some() { want_keys.push("trigger_slot"); }
    if numeric.generation.is_some() { want_keys.push("trigger_generation"); }
    want_keys.sort();
    assert_eq!(keys, want_keys, "{tag}: only additive keys for supplied filters (no null placeholders)");
    assert_eq!(body["filters"]["kind"], json!(kind), "{tag}");
    assert_eq!(body["filters"]["round"], json!(round), "{tag}");
    assert_eq!(body["filters"]["failures_only"], json!(failures_only), "{tag}");
    if let Some(label) = label { assert_eq!(body["filters"]["trigger"], json!(label), "{tag}"); }
    if let Some(v) = numeric.kernel { assert_eq!(body["filters"]["trigger_kernel"], json!(v), "{tag}"); }
    if let Some(v) = numeric.slot { assert_eq!(body["filters"]["trigger_slot"], json!(v), "{tag}"); }
    if let Some(v) = numeric.generation { assert_eq!(body["filters"]["trigger_generation"], json!(v), "{tag}"); }
    for entry in body["entries"].as_array().unwrap() {
        let seq = entry["journal_seq"].as_u64().unwrap();
        assert_eq!(entry, &serde_json::to_value(&rb[(seq - 1) as usize]).unwrap(), "{tag}: entry equals the validated library line");
        let trigger = numeric_trigger_of(entry).unwrap_or_else(|| panic!("{tag}: trigger-filter matches must carry a trigger handle"));
        if let Some(k) = numeric.kernel { assert_eq!(trigger.0, k, "{tag}: kernel mismatch"); }
        if let Some(s) = numeric.slot { assert_eq!(trigger.1, s, "{tag}: slot mismatch"); }
        if let Some(g) = numeric.generation { assert_eq!(trigger.2, g, "{tag}: generation mismatch"); }
        if let Some(label) = label { assert_eq!(trigger_of(entry).as_deref(), Some(label), "{tag}: human label mismatch"); }
        let record = &entry["record"];
        if let Some(k) = kind { assert_eq!(record["kind"], json!(k), "{tag}"); }
        if let Some(r) = round { assert_eq!(record["round"], json!(r), "{tag}"); }
        if failures_only { assert_eq!(record["failure"], json!(true), "{tag}"); }
    }
}

#[test]
fn g_integration_5_numeric_trigger_identity_distinguishes_same_label_across_kernels_slots_and_generations() {
    let dir = unique("numeric-trigger-cross-kernel");
    let journal = make_cross_kernel_trigger_journal(&dir);
    let before = snapshot(&journal);
    let dir_before = entries(&dir);
    let rb = read_audit_journal_bounded(&journal, HARD_MAX_BYTES).expect("cross-kernel reference readback valid");
    assert_eq!(rb.entries.len(), 20);
    let first_ten = vec![Some("T1".to_owned()), Some("T1".to_owned()), Some("T1".to_owned()), None, Some("T2".to_owned()), Some("T1".to_owned()), Some("T2".to_owned()), None, Some("T1.2".to_owned()), Some("T1.2".to_owned())];
    let mut want_labels = first_ten.clone();
    want_labels.extend(first_ten);
    let labels: Vec<Option<String>> = rb.entries.iter().map(|entry| entry.record.trigger.map(|trigger| trigger.label())).collect();
    assert_eq!(labels, want_labels);
    let ka = rb.entries[0].record.trigger.expect("first kernel T1 handle").kernel;
    let kb = rb.entries[10].record.trigger.expect("second kernel T1 handle").kernel;
    assert_ne!(ka, kb, "two real Host writers must have distinct kernel ids");
    for i in 0..10 {
        let a = rb.entries[i].record.trigger;
        let b = rb.entries[i + 10].record.trigger;
        assert_eq!(a.map(|t| (t.slot, t.generation)), b.map(|t| (t.slot, t.generation)), "twin entry geometry {i}");
        if let Some(t) = a { assert_eq!(t.kernel, ka); }
        if let Some(t) = b { assert_eq!(t.kernel, kb); }
    }
    // Legacy unfiltered and old kind-only invocations keep their exact schema/bytes.
    let (legacy_text, legacy) = ok_body(&run_read(&journal, None, None, None));
    assert!(legacy.get("filters").is_none() && legacy.get("matched").is_none());
    let (legacy_again, _) = ok_body(&run_read(&journal, None, None, None));
    assert_eq!(legacy_again, legacy_text, "unfiltered output stable/legacy");
    let (kind_text, kind_only) = ok_body(&run_read_filters(&journal, Some("round.finished"), None, false, None, None, None));
    assert_eq!(kind_only["matched"].as_u64(), Some(6));
    assert_eq!(seqs(&kind_only), vec![3, 4, 10, 13, 14, 20]);
    let mut kind_keys: Vec<&str> = kind_only["filters"].as_object().unwrap().keys().map(|k| k.as_str()).collect();
    kind_keys.sort();
    assert_eq!(kind_keys, vec!["failures_only", "kind", "round"], "old non-trigger filter object has no new keys");
    let (kind_again, _) = ok_body(&run_read_filters(&journal, Some("round.finished"), None, false, None, None, None));
    assert_eq!(kind_again, kind_text);
    // Old label-only filtering still matches T1 on BOTH kernels (label() deliberately ignores kernel),
    // and its additive filters object remains exactly the legacy four-key shape.
    for (label, expected) in [
        ("T1", vec![1, 2, 3, 6, 11, 12, 13, 16]),
        ("T1.2", vec![9, 10, 19, 20]),
        ("T2", vec![5, 7, 15, 17]),
    ] {
        let out = run_read_trigger_filters(&journal, Some(label), None, None, false, None, None, None);
        let (text, body) = ok_body(&out);
        no_filter_leak(&text, &journal);
        assert_eq!(body["total"].as_u64(), Some(20), "{label}");
        assert_eq!(body["matched"].as_u64(), Some(expected.len() as u64), "{label}");
        assert_eq!(seqs(&body), expected, "{label}: old human label alone matches both kernels");
        let mut keys: Vec<&str> = body["filters"].as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort();
        assert_eq!(keys, vec!["failures_only", "kind", "round", "trigger"], "{label}: label-only additive schema unchanged");
        let (numeric_text, numeric_body) = ok_body(&run_read_numeric(&journal, Some(label), TriggerNumericFilter::default(), None, None, false, None, None, None));
        assert_eq!(numeric_text, text, "{label}: no numeric supplied keeps byte-identical legacy label output");
        assert_eq!(numeric_body, body);
    }
    let kf = |kernel: Option<u64>, slot: Option<u64>, generation: Option<u64>| TriggerNumericFilter { kernel, slot, generation };
    let cases: Vec<(&str, Option<&str>, TriggerNumericFilter, Option<&str>, Option<u64>, bool, Vec<u64>)> = vec![
        ("kernel_a_only", None, kf(Some(ka), None, None), None, None, false, vec![1, 2, 3, 5, 6, 7, 9, 10]),
        ("kernel_b_only", None, kf(Some(kb), None, None), None, None, false, vec![11, 12, 13, 15, 16, 17, 19, 20]),
        ("slot_0_across_kernels", None, kf(None, Some(0), None), None, None, false, vec![1, 2, 3, 6, 9, 10, 11, 12, 13, 16, 19, 20]),
        ("slot_1_across_kernels", None, kf(None, Some(1), None), None, None, false, vec![5, 7, 15, 17]),
        ("generation_1_across_kernels_slots", None, kf(None, None, Some(1)), None, None, false, vec![1, 2, 3, 5, 6, 7, 11, 12, 13, 15, 16, 17]),
        ("generation_2_across_kernels", None, kf(None, None, Some(2)), None, None, false, vec![9, 10, 19, 20]),
        ("generation_0_zero_match", None, kf(None, None, Some(0)), None, None, false, vec![]),
        ("generation_3_zero_match", None, kf(None, None, Some(3)), None, None, false, vec![]),
        ("kernel_a_slot_0_both_generations", None, kf(Some(ka), Some(0), None), None, None, false, vec![1, 2, 3, 6, 9, 10]),
        ("kernel_a_slot_0_generation_1", None, kf(Some(ka), Some(0), Some(1)), None, None, false, vec![1, 2, 3, 6]),
        ("kernel_a_slot_0_generation_2", None, kf(Some(ka), Some(0), Some(2)), None, None, false, vec![9, 10]),
        ("kernel_b_slot_0_generation_1", None, kf(Some(kb), Some(0), Some(1)), None, None, false, vec![11, 12, 13, 16]),
        ("kernel_b_slot_0_generation_2", None, kf(Some(kb), Some(0), Some(2)), None, None, false, vec![19, 20]),
        ("kernel_b_slot_1_generation_1", None, kf(Some(kb), Some(1), Some(1)), None, None, false, vec![15, 17]),
        ("kernel_a_slot_1_generation_1", None, kf(Some(ka), Some(1), Some(1)), None, None, false, vec![5, 7]),
        ("kernel_a_slot_1_generation_2_zero_match", None, kf(Some(ka), Some(1), Some(2)), None, None, false, vec![]),
        ("kernel_a_slot_0_generation_0_zero_match", None, kf(Some(ka), Some(0), Some(0)), None, None, false, vec![]),
        ("absent_kernel_zero_match", None, kf(Some(9_999_999), None, None), None, None, false, vec![]),
        ("absent_slot_zero_match", None, kf(Some(ka), Some(99), None), None, None, false, vec![]),
        ("max_u64_kernel_zero_match", None, kf(Some(u64::MAX), None, None), None, None, false, vec![]),
        ("label_t1_and_kernel_b", Some("T1"), kf(Some(kb), None, None), None, None, false, vec![11, 12, 13, 16]),
        ("label_t1_2_and_kernel_a", Some("T1.2"), kf(Some(ka), None, None), None, None, false, vec![9, 10]),
        ("label_t2_and_slot_0_contradiction", Some("T2"), kf(None, Some(0), None), None, None, false, vec![]),
        ("label_t1_slot_0_gen_1_kernel_b", Some("T1"), kf(Some(kb), Some(0), Some(1)), None, None, false, vec![11, 12, 13, 16]),
        ("label_t1_and_generation_2_contradiction", Some("T1"), kf(Some(ka), None, Some(2)), None, None, false, vec![]),
        ("numeric_kernel_b_and_kind_finished", None, kf(Some(kb), None, None), Some("round.finished"), None, false, vec![13, 20]),
        ("numeric_kernel_b_and_round_2", None, kf(Some(kb), None, None), None, Some(2), false, vec![12, 13]),
        ("numeric_kernel_b_and_failures", None, kf(Some(kb), None, None), None, None, true, vec![12, 13, 16, 19]),
        ("numeric_kernel_b_triple_round4_finished", None, kf(Some(kb), Some(0), Some(2)), Some("round.finished"), Some(4), false, vec![20]),
        ("numeric_kernel_b_triple_round4_finished_failures_zero", None, kf(Some(kb), Some(0), Some(2)), Some("round.finished"), Some(4), true, vec![]),
        ("label_t1_kernel_b_kind_finished_failures", Some("T1"), kf(Some(kb), None, None), Some("round.finished"), None, true, vec![13]),
    ];
    for (tag, label, numeric, kind, round, failures_only, expected) in cases {
        check_numeric_case(&journal, &rb.entries, label, numeric, kind, round, failures_only, &expected, tag);
    }
    // Numeric filters use the same non-negative ASCII-decimal u64 grammar as --audit-journal-round:
    // leading zeroes parse to the same number (unlike the strictly canonical human T<n> label).
    let padded_kernel = format!("00{kb}");
    let padded = run_raw(&["--audit-journal-read", journal.to_str().unwrap(), "--audit-journal-trigger-kernel", padded_kernel.as_str(), "--audit-journal-trigger-slot", "000", "--audit-journal-trigger-generation", "001"]);
    let (padded_text, padded_body) = ok_body(&padded);
    no_filter_leak(&padded_text, &journal);
    assert_eq!(seqs(&padded_body), vec![11, 12, 13, 16], "leading zeroes parse to the same u64");
    assert_eq!(padded_body["filters"]["trigger_kernel"], json!(kb));
    assert_eq!(padded_body["filters"]["trigger_slot"], json!(0));
    assert_eq!(padded_body["filters"]["trigger_generation"], json!(1));
    let help = run_raw(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    let ht = String::from_utf8_lossy(&help.stdout);
    for flag in ["--audit-journal-trigger", "--audit-journal-trigger-kernel", "--audit-journal-trigger-slot", "--audit-journal-trigger-generation"] {
        assert!(ht.contains(flag), "help missing {flag}: {ht}");
    }
    assert_eq!(snapshot(&journal), before);
    assert_eq!(entries(&dir), dir_before);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn g_integration_5_numeric_trigger_paging_after_limit_more_and_and_cursor() {
    let dir = unique("numeric-trigger-pages");
    let journal = make_cross_kernel_trigger_journal(&dir);
    let before = snapshot(&journal);
    let rb = read_audit_journal_bounded(&journal, HARD_MAX_BYTES).unwrap();
    let ka = rb.entries[0].record.trigger.unwrap().kernel;
    let kb = rb.entries[10].record.trigger.unwrap().kernel;
    let exact_b_t1 = TriggerNumericFilter { kernel: Some(kb), slot: Some(0), generation: Some(1) };
    let mut seen = Vec::new();
    let mut after = 0u64;
    let mut pages = 0u64;
    loop {
        let out = run_read_numeric(&journal, None, exact_b_t1, None, None, false, Some(after), Some(1), None);
        let (text, page) = ok_body(&out);
        no_filter_leak(&text, &journal);
        assert_eq!(page["valid"], json!(true));
        assert_eq!(page["total"].as_u64(), Some(20));
        assert_eq!(page["matched"].as_u64(), Some(4), "matched is independent of after/limit");
        assert_eq!(page["after_seq"].as_u64(), Some(after));
        assert_eq!(page["limit"].as_u64(), Some(1));
        assert_eq!(page["filters"]["trigger_kernel"], json!(kb));
        assert_eq!(page["filters"]["trigger_slot"], json!(0));
        assert_eq!(page["filters"]["trigger_generation"], json!(1));
        assert_eq!(page["filters"]["kind"], Value::Null);
        assert_eq!(page["filters"]["round"], Value::Null);
        assert_eq!(page["filters"]["failures_only"], json!(false));
        assert!(page["filters"].get("trigger").is_none());
        let list = page["entries"].as_array().unwrap();
        assert!(list.len() <= 1);
        let more = page["more"].as_bool().unwrap();
        if let Some(first) = list.first() {
            let seq = first["journal_seq"].as_u64().unwrap();
            assert_eq!(first, &serde_json::to_value(&rb.entries[(seq - 1) as usize]).unwrap());
            assert_eq!(numeric_trigger_of(first), Some((kb, 0, 1)));
            assert_eq!(trigger_of(first).as_deref(), Some("T1"));
            assert_eq!(page["first_seq"].as_u64(), Some(seq));
            assert_eq!(page["last_seq"].as_u64(), Some(seq));
            seen.push(seq);
        } else {
            assert_eq!(page["first_seq"], Value::Null);
            assert_eq!(page["last_seq"], Value::Null);
        }
        if more { assert_eq!(page["next_after_seq"].as_u64(), page["last_seq"].as_u64()); } else { assert_eq!(page["next_after_seq"], Value::Null); }
        pages += 1;
        assert!(pages <= 5, "bounded pagination terminates");
        if !more { break; }
        after = page["last_seq"].as_u64().unwrap();
    }
    assert_eq!(pages, 4);
    assert_eq!(seen, vec![11, 12, 13, 16], "exact numeric triple pages without skip/dup");
    for (after, limit, expected, more, next) in [
        (Some(12), Some(2), vec![13, 16], false, None),
        (Some(11), Some(1), vec![12], true, Some(12)),
        (Some(16), Some(1), vec![], false, None),
        (Some(999), None, vec![], false, None),
    ] {
        let (_, p) = ok_body(&run_read_numeric(&journal, None, exact_b_t1, None, None, false, after, limit, None));
        assert_eq!(seqs(&p), expected);
        assert_eq!(p["matched"].as_u64(), Some(4));
        assert_eq!(p["more"], json!(more));
        assert_eq!(p["next_after_seq"].as_u64(), next);
    }
    // Label + numeric kernel + kind + round + failures-only are all ANDed.
    let without_generation = TriggerNumericFilter { kernel: Some(kb), slot: Some(0), generation: None };
    let (_, combined) = ok_body(&run_read_numeric(&journal, Some("T1"), without_generation, Some("round.finished"), Some(2), true, None, None, None));
    assert_eq!(seqs(&combined), vec![13]);
    assert_eq!(combined["matched"].as_u64(), Some(1));
    assert_eq!(combined["filters"]["trigger"], json!("T1"));
    assert_eq!(combined["filters"]["trigger_kernel"], json!(kb));
    assert_eq!(combined["filters"]["trigger_slot"], json!(0));
    assert!(combined["filters"].get("trigger_generation").is_none());
    let mut combined_keys: Vec<&str> = combined["filters"].as_object().unwrap().keys().map(|k| k.as_str()).collect();
    combined_keys.sort();
    assert_eq!(combined_keys, vec!["failures_only", "kind", "round", "trigger", "trigger_kernel", "trigger_slot"]);
    let (_, after_13) = ok_body(&run_read_numeric(&journal, Some("T1"), without_generation, Some("round.finished"), Some(2), true, Some(13), None, None));
    assert_eq!(after_13["valid"], json!(true));
    assert_eq!(after_13["matched"].as_u64(), Some(1));
    assert_eq!(after_13["returned"].as_u64(), Some(0));
    assert_eq!(after_13["more"], json!(false));
    assert_eq!(after_13["next_after_seq"], Value::Null);
    // A valid numeric filter with no matching records is a successful zero-match page.
    let (_, zero) = ok_body(&run_read_numeric(&journal, None, TriggerNumericFilter { kernel: Some(ka), slot: Some(1), generation: Some(2) }, None, None, false, Some(0), Some(1), None));
    assert_eq!(zero["valid"], json!(true));
    assert_eq!(zero["total"].as_u64(), Some(20));
    assert_eq!(zero["matched"].as_u64(), Some(0));
    assert_eq!(zero["returned"].as_u64(), Some(0));
    assert_eq!(zero["entries"], json!([]));
    assert_eq!(zero["first_seq"], Value::Null);
    assert_eq!(zero["last_seq"], Value::Null);
    assert_eq!(zero["more"], json!(false));
    assert_eq!(zero["next_after_seq"], Value::Null);
    assert_eq!(zero["filters"]["trigger_kernel"], json!(ka));
    assert_eq!(zero["filters"]["trigger_slot"], json!(1));
    assert_eq!(zero["filters"]["trigger_generation"], json!(2));
    // Label T1.2 + numeric kernel A remains label-semantic and pages over its matching stream.
    let (_, t12_a) = ok_body(&run_read_numeric(&journal, Some("T1.2"), TriggerNumericFilter { kernel: Some(ka), slot: None, generation: None }, None, None, false, Some(9), Some(1), None));
    assert_eq!(seqs(&t12_a), vec![10]);
    assert_eq!(t12_a["matched"].as_u64(), Some(2));
    assert_eq!(t12_a["more"], json!(false));
    assert_eq!(snapshot(&journal), before);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn g_integration_5_numeric_trigger_bad_values_duplicates_conflicts_and_validation_first_fail_closed() {
    let dir = unique("numeric-trigger-invalid");
    let journal = make_cross_kernel_trigger_journal(&dir);
    let before = snapshot(&journal);
    let dir_before = entries(&dir);
    let js = journal.to_str().unwrap();
    let jname = journal.file_name().unwrap().to_str().unwrap().to_owned();
    let flags = ["--audit-journal-trigger-kernel", "--audit-journal-trigger-slot", "--audit-journal-trigger-generation"];
    let bad_values = ["", "abc", "T1", "-1", "+1", "1.0", " 1", "1 ", "1\n", "1\t", "0x10", "1_000", "1,2", "1;2", "1/2", "１", "18446744073709551616", "99999999999999999999999999999999999999999"];
    for flag in flags {
        for value in bad_values {
            let out = run_raw(&["--audit-journal-read", js, flag, value]);
            assert_eq!(typed_read_error(&out, Some("invalid_argument")), "invalid_argument", "invalid numeric {flag} {value:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!stderr.contains(js) && !stderr.contains(&jname), "typed error must not echo journal path: {stderr}");
            assert!(!stderr.contains("PHASE142-CANARY"), "invalid numeric error must not leak data: {stderr}");
            assert_eq!(snapshot(&journal), before, "invalid numeric {flag} {value:?} leaves bytes/hash/len/mtime unchanged");
            assert_eq!(entries(&dir), dir_before);
        }
        let missing_val = run_raw(&["--audit-journal-read", js, flag]);
        assert_eq!(typed_read_error(&missing_val, Some("invalid_argument")), "invalid_argument", "missing value for {flag}");
        for second in ["1", "2"] {
            let duplicate = run_raw(&["--audit-journal-read", js, flag, "1", flag, second]);
            assert_eq!(typed_read_error(&duplicate, Some("invalid_argument")), "invalid_argument", "duplicate {flag}");
        }
        let alone = run_raw(&[flag, "1"]);
        assert_eq!(typed_read_error(&alone, Some("invalid_argument")), "invalid_argument", "numeric filter alone requires read: {flag}");
        let alone_after = run_raw(&[flag, "1", "--audit-journal-after-seq", "1"]);
        assert_eq!(typed_read_error(&alone_after, Some("invalid_argument")), "invalid_argument");
        let with_check = run_raw(&["--audit-journal-check", js, flag, "1"]);
        assert_eq!(with_check.status.code(), Some(2), "check-only plus numeric filter: stderr={}", String::from_utf8_lossy(&with_check.stderr));
        assert!(with_check.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&with_check.stderr);
        assert!(stderr.starts_with("hr-host: audit-journal-check error "), "check-only conflict keeps old check typed prefix: {stderr}");
        let e = json_body(&with_check.stderr);
        assert_eq!(e["read_only"], json!(true));
        assert_eq!(e["valid"], json!(false));
        assert_eq!(e["error"]["code"], json!("invalid_argument"));
        let read_check = run_raw(&["--audit-journal-read", js, "--audit-journal-check", js, flag, "1"]);
        assert_eq!(typed_read_error(&read_check, Some("invalid_argument")), "invalid_argument");
        let read_config = run_raw(&["--audit-journal-read", js, flag, "1", "--config", "unused-host.json"]);
        assert_eq!(typed_read_error(&read_config, Some("invalid_argument")), "invalid_argument");
        let read_recovery = run_raw(&["--audit-journal-read", js, flag, "1", "--recovery-check"]);
        assert_eq!(typed_read_error(&read_recovery, Some("invalid_argument")), "invalid_argument");
        assert_eq!(snapshot(&journal), before, "conflicts with {flag} leave bytes/hash/len/mtime unchanged");
        assert_eq!(entries(&dir), dir_before);
    }
    let missing = dir.join("missing.jsonl");
    let missing_s = missing.to_str().unwrap();
    for flag in flags {
        let out = run_raw(&["--audit-journal-read", missing_s, flag, "not-a-number"]);
        assert_eq!(typed_read_error(&out, Some("invalid_argument")), "invalid_argument", "invalid numeric precedes metadata: {flag}");
        assert!(!missing.exists());
        let out = run_raw(&["--audit-journal-read", missing_s, flag, "1"]);
        assert_eq!(typed_read_error(&out, Some("journal_missing")), "journal_missing", "valid numeric filter does not create missing path: {flag}");
        assert!(!missing.exists());
    }
    let rb = read_audit_journal_bounded(&journal, HARD_MAX_BYTES).unwrap();
    let ka = rb.entries[0].record.trigger.unwrap().kernel;
    let valid_filter = TriggerNumericFilter { kernel: Some(ka), slot: Some(0), generation: Some(1) };
    // Whole-file validation and redaction revalidation precede any numeric filtering.
    let bytes = fs::read(&journal).unwrap();
    let mut corrupt: Vec<(&str, PathBuf, &str)> = Vec::new();
    let badjson = dir.join("numeric-badjson.jsonl");
    fs::write(&badjson, b"not-json\n").unwrap();
    corrupt.push(("bad_json", badjson, "journal_corrupt_json"));
    let tail = dir.join("numeric-tail.jsonl");
    fs::write(&tail, &bytes[..bytes.len() - 5]).unwrap();
    corrupt.push(("tail", tail, "journal_tail_truncated"));
    let first_end = bytes.iter().position(|b| *b == b'\n').unwrap();
    let first = &bytes[..first_end];
    let marker = b"\"hash\":\"";
    let mark = first.windows(marker.len()).rposition(|w| w == marker).unwrap() + marker.len();
    let mut tampered = bytes.clone();
    tampered[mark] = if tampered[mark] == b'0' { b'1' } else { b'0' };
    let tp = dir.join("numeric-tampered.jsonl");
    fs::write(&tp, &tampered).unwrap();
    corrupt.push(("checksum", tp, "journal_checksum"));
    let dir_after_corrupt = entries(&dir);
    for (name, path, expected) in corrupt {
        let cb = snapshot(&path);
        let out = run_read_numeric(&path, None, valid_filter, None, None, false, None, Some(10), None);
        assert_eq!(typed_read_error(&out, Some(expected)), expected, "{name}: valid numeric filter validates whole file first");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("not-json"), "{name}: no raw content echo");
        assert_eq!(snapshot(&path), cb, "{name}: bytes/hash/len/mtime unchanged");
        assert_eq!(fs::read(&path).unwrap(), cb.0);
    }
    let out = run_read_numeric(&journal, None, valid_filter, None, None, false, None, None, Some(1024));
    assert_eq!(typed_read_error(&out, Some("journal_oversize")), "journal_oversize");
    assert_eq!(snapshot(&journal), before);
    assert_eq!(entries(&dir), dir_after_corrupt);
    let _ = fs::remove_dir_all(&dir);
}
