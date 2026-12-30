//! Real-process tests for `hr-host voice-query`: explicit offline trusted-local
//! operator transcript -> real VoiceGate::query -> formal Host voice_indication
//! -> actual in-process ScriptedTransport ModelRequest. No mic/ASR/TTS/network.
use hyperreactor_kernel::{
    checkpoint::hex_bytes,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, Effort, ExternalSpec, Protocol, RenewMode, RpmClass, SourceKind, TargetKind, ToolSearch},
    },
    host::config::{AdmissionConfig, HostConfig, ModelConfig, ScriptModelConfig},
    native::sha256,
    voice::{MAX_UTTERANCE_BYTES_HARD, truncate_utterance},
};
use serde_json::{Value, json};
use std::io::{Read as _, Write as _};
use std::time::{Duration, Instant};
use std::{fs, path::PathBuf, process::{Command, Output, Stdio}, sync::atomic::{AtomicU64, Ordering}};
const SCHEMA: &str = "hyperreactor.kernel.voice-query/1";
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Temp(PathBuf);
impl Drop for Temp { fn drop(&mut self) { let _ = fs::remove_file(&self.0); } }
fn temp(name: &str, bytes: &[u8]) -> Temp {
    let path = std::env::temp_dir().join(format!("hr-phase127-voice-{}-{}-{name}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    fs::write(&path, bytes).unwrap();
    Temp(path)
}
fn run(args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_hr-host")).args(args).stdin(Stdio::null()).output().unwrap();
    if std::env::var_os("HR_PHASE127_TRACE").is_some() {
        eprintln!("PHASE127_PROCESS exit={:?} args={args:?}\nPHASE127_STDOUT\n{}\nPHASE127_STDERR\n{}", out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
    out
}
/// Real child process with a piped stdin: writes the operator bytes and closes
/// the pipe (EOF), or ignores a broken pipe after the bounded CLI reader exits
/// early on an oversized source. No transcript is ever placed in argv here.
fn run_with_stdin(args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hr-host"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hr-host with piped stdin");
    let mut stdin = child.stdin.take().expect("child stdin pipe");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
        // Dropping stdin closes the pipe and gives the CLI its EOF.
    });
    let out = child.wait_with_output().expect("wait for hr-host");
    writer.join().unwrap();
    out
}
/// Real child with a piped stdin that the parent deliberately keeps OPEN. It
/// writes an optional prefix but never closes the write handle while waiting;
/// stdout/stderr are drained by reader threads. Polls try_wait with a bounded
/// test-only wait limit and kills/reports a hanging child instead of hanging
/// the test suite. The pipe is dropped only after the child exits.
fn run_with_open_stdin(args: &[&str], prefix: &[u8], wait_limit: Duration) -> (Output, Duration) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hr-host"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hr-host with open piped stdin");
    let mut stdin = child.stdin.take().expect("child stdin pipe");
    if !prefix.is_empty() {
        stdin.write_all(prefix).expect("write stdin prefix");
        stdin.flush().expect("flush stdin prefix");
    }
    let mut child_stdout = child.stdout.take().expect("child stdout pipe");
    let mut child_stderr = child.stderr.take().expect("child stderr pipe");
    let stdout_reader = std::thread::spawn(move || { let mut buf = Vec::new(); let _ = child_stdout.read_to_end(&mut buf); buf });
    let stderr_reader = std::thread::spawn(move || { let mut buf = Vec::new(); let _ = child_stderr.read_to_end(&mut buf); buf });
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait hr-host") {
            break status;
        }
        if start.elapsed() > wait_limit {
            let _ = child.kill();
            let _ = child.wait();
            drop(stdin);
            panic!("hr-host did not exit within {wait_limit:?} while stdin stayed open; args={args:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let elapsed = start.elapsed();
    drop(stdin);
    let stdout = stdout_reader.join().expect("stdout reader thread");
    let stderr = stderr_reader.join().expect("stderr reader thread");
    (Output { status, stdout, stderr }, elapsed)
}
fn rows(out: &Output) -> Vec<Value> {
    std::str::from_utf8(&out.stdout).unwrap().lines().map(|line| {
        assert!(line.len() < 4096, "bounded record without raw transcript or model payload");
        serde_json::from_str(line).unwrap()
    }).collect()
}
fn digest(bytes: &[u8]) -> String { hex_bytes(&sha256(bytes)) }
fn config(channel: &str, enabled: bool, max_utterance_bytes: usize, rights: &[&str]) -> Vec<u8> {
    let mut c = HostConfig::default();
    c.device.url = "https://offline.invalid/voice-query".to_owned();
    c.model = Some(ModelConfig::Script(ScriptModelConfig {
        path: "not-read-by-explicit-offline-mode.json".to_owned(),
        model: "scripted-voice".to_owned(),
        provider: "offline-voice".to_owned(),
    }));
    c.voice.enabled = enabled;
    c.voice.channel = channel.to_owned();
    c.voice.max_utterance_bytes = max_utterance_bytes;
    // The offline session permits up to eight ordered voice queries; the test
    // voice lane must be able to accept them without hitting its one-minute RPM.
    c.concurrency.admission = Some(AdmissionConfig { base_rpm: 16, hard_rpm: 20, voice_rpm: 8, concurrency: 2, voice_slots: 1 });
    let mut t = TriggerConfig::default();
    t.source.kind = SourceKind::External;
    t.source.external = Some(ExternalSpec { channel: channel.to_owned() });
    t.target.kind = TargetKind::Llm;
    t.inference.protocol = Protocol::Functions;
    t.inference.provider = Some("offline-voice".to_owned());
    t.inference.model = Some("scripted-voice".to_owned());
    t.inference.effort = Effort::Low;
    t.inference.tool_search = ToolSearch::Off;
    t.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "static operator prompt for the voice lane".to_owned(), ..Default::default() }];
    t.input.tools.core = true;
    t.input.tools.tail = vec!["click".to_owned()];
    t.limits.max_fires = Some(10_000);
    t.limits.expires_at_us = Some(u64::MAX / 2);
    t.limits.budget.rpm_class = RpmClass::Voice;
    t.lifecycle.renew_mode = RenewMode::Auto;
    t.context.follow = false;
    let mut tv = serde_json::to_value(&t).unwrap();
    let obj = tv.as_object_mut().unwrap();
    obj.insert("ring".to_owned(), json!("reactor"));
    obj.insert("rights".to_owned(), json!(rights));
    let mut cv = serde_json::to_value(&c).unwrap();
    cv["triggers"] = json!([tv]);
    serde_json::to_vec_pretty(&cv).unwrap()
}
const FULL_RIGHTS: &[&str] = &["fire", "renew", "commit", "inference", "hid"];

#[test]
fn actual_hr_host_voice_query_sends_operator_transcript_through_formal_voice_lane_to_scripted_request() {
    let cfg = temp("valid.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let text = r#"打开设置 and "quoted" \ slash"#;
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript", text, "--utterance-id", "42", "--confidence", "0.82"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}\nstdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 2, "one actual voice request record then summary: {records:?}");
    let r = &records[0];
    assert_eq!(r["schema"], SCHEMA);
    assert_eq!(r["event"], "voice_request");
    assert!(r.get("query_final").is_none() && r.get("round_status").is_none());
    assert!(records[1].get("final_committed").is_none());
    assert_eq!(r["mode"], "offline_operator_one_shot");
    assert_eq!(r["offline_scripted"], true);
    assert_eq!(r["diagnostic_only"], false);
    assert_eq!(r["query_index"], 0);
    assert_eq!(r["seq"], 1);
    assert_eq!(r["utterance_id"], 42);
    assert_eq!(r["owner_trigger"], "T1");
    assert_eq!(r["channel"], "voice-in");
    assert_eq!(r["ack_kind"], "accepted");
    assert!(r["round"].as_u64().is_some_and(|round| round > 0));
    assert_eq!(r["original_bytes"], text.len() as u64);
    assert_eq!(r["request_text_bytes"], text.len() as u64);
    assert_eq!(r["truncated"], false);
    assert_eq!(r["original_text_sha256"], digest(text.as_bytes()));
    assert_eq!(r["request_text_sha256"], digest(text.as_bytes()));
    assert_eq!(r["confidence"].as_f64().unwrap(), 0.82);
    assert_eq!(r["request_index"], 0);
    assert_eq!(r["requests_so_far"], 1);
    assert_eq!(r["provider"], "offline-voice");
    assert_eq!(r["model"], "scripted-voice");
    assert_eq!(r["request_voice_query_count"], 1);
    assert_eq!(r["request_transcript_verified"], true);
    assert_eq!(r["route_verified"], true);
    assert!(r["at_us"].as_u64().unwrap() > 0, "elapsed monotonic invocation timestamp is observed after startup scene");
    let s = &records[1];
    assert_eq!(s["schema"], SCHEMA);
    assert_eq!(s["event"], "summary");
    assert_eq!(s["mode"], "offline_operator_one_shot");
    assert_eq!(s["offline_scripted"], true);
    assert_eq!(s["diagnostic_only"], false);
    assert_eq!(s["status"], "ok");
    assert_eq!(s["voice_enabled"], true);
    assert_eq!(s["voice_owner"], "T1");
    assert_eq!(s["channel"], "voice-in");
    assert_eq!(s["queries"], 1);
    assert_eq!(s["accepted"], 1);
    assert_eq!(s["duplicates"], 0);
    assert_eq!(s["rejected"], 0);
    assert_eq!(s["requests"], 1);
    assert_eq!(s["host_model_requests"], 1);
    assert_eq!(s["host_model_rounds"], 1);
    assert_eq!(s["provider"], "offline-voice");
    assert_eq!(s["model"], "scripted-voice");
    assert_eq!(s["route_verified"], true);
    assert_eq!(s["request_transcript_verified"], true);
    assert_eq!(s["asr_or_microphone"], false);
    assert_eq!(s["transcript_printed"], false);
    assert!(s["transport"].as_str().unwrap().contains("ScriptedTransport"));
    assert!(s["at_us_semantics"].as_str().unwrap().contains("not microphone/hardware capture"));
    let raw = String::from_utf8(out.stdout).unwrap();
    assert!(!raw.contains("打开设置") && !raw.contains("quoted"), "CLI records/hashes summary must not echo the raw transcript: {raw}");
}

#[test]
fn stdin_json_commits_eight_exact_ordered_finals_with_one_read() {
    let cfg = temp("batch.json", include_bytes!("../examples/voice-query.json"));
    let mut args = vec!["voice-query", "--config", cfg.0.to_str().unwrap(), "--stdin-json", "--final"];
    let ids = ["9", "30", "2", "4", "51", "1", "7", "8"];
    for id in ids {
        args.extend(["--utterance-id", id]);
    }
    let texts = ids.map(|id| format!("private-batch-{id}\n请继续。 \"yes\" \\"));
    let out = run_with_stdin(&args, &serde_json::to_vec(&texts).unwrap());
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private-batch-"));
    let records = rows(&out);
    assert_eq!(records.len(), 9);
    for (i, record) in records[..8].iter().enumerate() {
        assert_eq!(record["event"], "voice_request");
        assert_eq!(record["utterance_id"], ids[i].parse::<u64>().unwrap());
        assert_eq!(record["request_index"], i);
        assert_eq!(record["request_text_sha256"], digest(texts[i].as_bytes()));
        assert_eq!(record["round_status"], "committed");
    }
    assert_eq!(records[8]["event"], "summary");
    assert_eq!(records[8]["final_committed"], 8);
    assert_eq!(records[8]["host_model_requests"], 8);
}

#[test]
fn stdin_json_keeps_raw_stdin_literal_and_the_normal_duplicate_rule() {
    let cfg = temp("literal.json", include_bytes!("../examples/voice-query.json"));
    let input = br#"["one","two"]"#;
    let raw = run_with_stdin(
        &["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", "-", "--utterance-id", "1"],
        input,
    );
    assert_eq!(raw.status.code(), Some(0));
    assert_eq!(rows(&raw)[0]["request_text_sha256"], digest(input));
    let parsed = run_with_stdin(
        &["voice-query", "--config", cfg.0.to_str().unwrap(), "--stdin-json",
          "--utterance-id", "7", "--utterance-id", "7", "--stdin-timeout-ms", "5000"],
        input,
    );
    assert_eq!(parsed.status.code(), Some(0));
    let records = rows(&parsed);
    assert_eq!(records[0]["request_text_sha256"], digest(b"one"));
    assert_eq!(records[1]["event"], "duplicate");
    assert_eq!(records[2]["host_model_requests"], 1);
}

#[test]
fn stdin_json_validates_the_whole_batch_without_echo_or_partial_delivery() {
    let cfg = temp("invalid-batch.json", include_bytes!("../examples/voice-query.json"));
    let args = ["voice-query", "--config", cfg.0.to_str().unwrap(), "--stdin-json",
                "--utterance-id", "1", "--utterance-id", "2", "--final"];
    let bad = "invalid_transcript_batch";
    let mut large = br#"["private-batch","last"]"#.to_vec();
    large.resize(MAX_UTTERANCE_BYTES_HARD + 1, b' ');
    for (input, kind) in [
        ("[]".as_bytes(), bad),
        (br#"["private-batch"]"#, bad),
        (br#"["private-batch","two","three"]"#, bad),
        (br#"["private-batch",false]"#, bad),
        (br#"["private-batch",{"free":1}]"#, bad),
        (br#"["private-batch","two"] []"#, bad),
        (br#"["private-batch","unfinished"#, bad),
        (br#"["private-batch","   "]"#, "empty_transcript"),
        (&large[..], "transcript_too_large"),
    ] {
        let out = run_with_stdin(&args, input);
        assert_eq!(out.status.code(), Some(4));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("private-batch"));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("private-batch"));
        let records = rows(&out);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["kind"], kind);
        assert_eq!(records[0]["queries_planned"], 2);
        assert_eq!(records[0]["queries_processed"], 0);
        assert_eq!(records[0]["requests_emitted"], 0);
    }
}

#[test]
fn stdin_json_has_exclusive_framing_and_waits_for_eof_even_after_a_complete_array() {
    let cfg = temp("framing.json", include_bytes!("../examples/voice-query.json"));
    let mut args = vec!["voice-query", "--config", cfg.0.to_str().unwrap(), "--stdin-json"];
    let mut too_many = vec![];
    for _ in 0..9 {
        too_many.extend(["--utterance-id", "1"]);
    }
    for extra in [
        vec![], too_many, vec!["--utterance-id", "1", "--stdin-json"],
        vec!["--utterance-id", "1", "--transcript", "raw"],
        vec!["--utterance-id", "1", "--transcript-file", "-"],
        vec!["--utterance-id", "1", "--transcript-file", "unused.txt"],
    ] {
        let mut invalid = args.clone();
        invalid.extend(extra);
        let out = run(&invalid);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
    }
    args.extend(["--utterance-id", "1", "--stdin-timeout-ms", "100"]);
    let (out, _) = run_with_open_stdin(&args, br#"["private-batch"]"#, Duration::from_secs(10));
    assert_eq!(out.status.code(), Some(4));
    let records = rows(&out);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["kind"], "transcript_stdin_timeout");
    assert_eq!(records[0]["requests_emitted"], 0);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private-batch"));
}

#[test]
fn bundled_voice_config_commits_the_full_offline_batch() {
    let source = include_bytes!("../examples/voice-query.json");
    let cfg = temp("example.json", source);
    let mut args = vec!["voice-query", "--config", cfg.0.to_str().unwrap(), "--final"];
    for id in ["1", "2", "3", "4", "5", "6", "7", "8"] {
        args.extend(["--transcript", "请继续。", "--utterance-id", id]);
    }
    let out = run(&args);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let records = rows(&out);
    assert_eq!(records.len(), 9);
    for (i, record) in records[..8].iter().enumerate() {
        assert_eq!(record["event"], "voice_request");
        assert_eq!(record["utterance_id"], i + 1);
        assert_eq!(record["request_index"], i);
        assert_eq!(record["round_status"], "committed");
        assert_eq!(record["request_text_sha256"], digest("请继续。".as_bytes()));
    }
    assert_eq!(records[8]["event"], "summary");
    assert_eq!(records[8]["final_committed"], 8);
    assert_eq!(records[8]["host_model_requests"], 8);
}

#[test]
fn final_queries_report_each_verified_commit_in_order() {
    let cfg = temp("final.json", &config("voice-in", true, 5, FULL_RIGHTS));
    let out = run_with_stdin(&[
        "voice-query", "--config", cfg.0.to_str().unwrap(), "--final",
        "--transcript", "first", "--utterance-id", "12",
        "--transcript-file", "-", "--utterance-id", "47", "--confidence", "0.75",
    ], "现在继续".as_bytes());
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let records = rows(&out);
    assert_eq!(records.len(), 3);
    for (i, (id, expected)) in [(12, "first"), (47, "现")].into_iter().enumerate() {
        let r = &records[i];
        assert_eq!(r["event"], "voice_request");
        assert_eq!(r["seq"], i + 1);
        assert_eq!(r["utterance_id"], id);
        assert_eq!(r["ack_kind"], "accepted");
        assert_eq!(r["query_final"], true);
        assert_eq!(r["round_status"], "committed");
        assert!(r["round"].as_u64().is_some_and(|v| v > 0));
        assert_eq!(r["request_text_sha256"], digest(expected.as_bytes()));
        assert_eq!(r["truncated"], i == 1);
        assert_eq!(r["confidence"], 0.75);
    }
    assert_ne!(records[0]["round"], records[1]["round"]);
    assert_eq!(records[2]["event"], "summary");
    assert_eq!(records[2]["requests"], 2);
    assert_eq!(records[2]["final_committed"], 2);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("现在继续"));
}

#[test]
fn final_rejects_a_late_revision_after_the_first_commit() {
    let cfg = temp("closed.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let out = run(&[
        "voice-query", "--config", cfg.0.to_str().unwrap(),
        "--transcript", "complete", "--utterance-id", "7",
        "--transcript", "late private text", "--utterance-id", "7", "--final",
    ]);
    assert_eq!(out.status.code(), Some(4));
    let records = rows(&out);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["round_status"], "committed");
    assert_eq!(records[1]["event"], "error");
    assert_eq!(records[1]["kind"], "voice_rejected");
    assert!(records[1]["typed"].as_str().unwrap().contains("utterance_finalized"));
    assert_eq!(records[1]["queries_processed"], 2);
    assert_eq!(records[1]["requests_emitted"], 1);
    for stream in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("late private text"));
    }
}

#[test]
fn final_prevalidates_all_sources_and_cannot_be_repeated() {
    let cfg = temp("preflight.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let mut args = vec![
        "voice-query", "--config", cfg.0.to_str().unwrap(), "--final",
        "--transcript", "first", "--utterance-id", "1",
        "--transcript", "  ", "--utterance-id", "2",
    ];
    let out = run(&args);
    assert_eq!(out.status.code(), Some(4));
    let records = rows(&out);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["kind"], "empty_transcript");
    assert_eq!(records[0]["requests_emitted"], 0);
    args.push("--final");
    let twice = run(&args);
    assert_eq!(twice.status.code(), Some(2));
    assert!(twice.stdout.is_empty());
}

#[test]
fn actual_hr_host_voice_query_dedupes_started_utterance_and_never_emits_or_rewrites_a_second_request() {
    let cfg = temp("duplicate.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    check_duplicate_owner(&cfg, "T1");
}

fn check_duplicate_owner(cfg: &Temp, owner: &str) {
    let first = "first operator transcript";
    let late = "late revision must not rewrite the started request";
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript", first, "--utterance-id", "7", "--transcript", late, "--utterance-id", "7"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}\nstdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 3, "one actual request, one duplicate no-op, one summary: {records:?}");
    let r = &records[0];
    assert_eq!(r["owner_trigger"], owner);
    assert_eq!(r["event"], "voice_request");
    assert_eq!(r["seq"], 1);
    assert_eq!(r["utterance_id"], 7);
    assert_eq!(r["original_bytes"], first.len() as u64);
    assert_eq!(r["request_text_sha256"], digest(first.as_bytes()));
    assert_eq!(r["requests_so_far"], 1);
    assert_eq!(r["truncated"], false);
    let d = &records[1];
    assert_eq!(d["owner_trigger"], owner);
    assert_eq!(d["event"], "duplicate");
    assert_eq!(d["query_index"], 1);
    assert_eq!(d["seq"], 2);
    assert_eq!(d["utterance_id"], 7);
    assert_eq!(d["ack_kind"], "duplicate");
    assert_eq!(d["new_requests"], 0);
    assert_eq!(d["requests_so_far"], 1);
    assert_eq!(d["request_index"], Value::Null);
    let s = &records[2];
    assert_eq!(s["voice_owner"], owner);
    assert_eq!(s["event"], "summary");
    assert_eq!(s["status"], "ok");
    assert_eq!(s["queries"], 2);
    assert_eq!(s["accepted"], 1);
    assert_eq!(s["duplicates"], 1);
    assert_eq!(s["rejected"], 0);
    assert_eq!(s["requests"], 1);
    assert_eq!(s["host_model_requests"], 1);
    assert_eq!(s["host_model_rounds"], 1);
    let raw = String::from_utf8(out.stdout).unwrap();
    assert!(!raw.contains(first) && !raw.contains(late), "neither transcript is echoed in output");
}

#[test]
fn voice_query_reports_the_bound_member_between_two_shared_subscribers() {
    let mut doc: Value = serde_json::from_slice(&config("voice-in", true, 8192, FULL_RIGHTS)).unwrap();
    let mut peer = doc["triggers"][0].clone();
    peer["source"]["external"]["channel"] = json!("background");
    peer["limits"]["budget"]["rpm_class"] = json!("shared");
    let mut owner = doc["triggers"][0].take();
    owner["root_grants"] = json!([
        {"holder":"T1", "target":"self", "right":"read"},
        {"holder":"self", "target":"T3", "right":"get"}
    ]);
    doc["triggers"] = json!([peer, owner, peer]);
    let cfg = temp("shared.json", &serde_json::to_vec(&doc).unwrap());
    check_duplicate_owner(&cfg, "T2");

    // A broken peer reference must fail before the operator input is read.
    doc["triggers"][1]["root_grants"][1]["target"] = json!("T4");
    let bad = temp("missing-peer.json", &serde_json::to_vec(&doc).unwrap());
    let out = run(&["voice-query", "--config", bad.0.to_str().unwrap(),
        "--transcript-file", "-", "--utterance-id", "7"]);
    let records = rows(&out);
    assert_eq!(out.status.code(), Some(4), "{records:?}");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["kind"], "config_invalid");
    assert_eq!(records[0]["queries_processed"], 0);
    assert_eq!(records[0]["requests_emitted"], 0);
}

#[test]
fn actual_hr_host_voice_query_truncates_overlong_operator_text_on_utf8_boundary_and_proves_actual_request() {
    // 12 raw bytes, config limit 4 bytes: 4 is not a UTF-8 boundary, so the
    // actual request must carry only the first 3-byte character and say so.
    let cfg = temp("overlong.json", &config("voice-in", true, 4, FULL_RIGHTS));
    let text = "你好世界";
    let expected = "你";
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript", text, "--utterance-id", "9"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}\nstdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 2);
    let r = &records[0];
    assert_eq!(r["event"], "voice_request");
    assert_eq!(r["utterance_id"], 9);
    assert_eq!(r["original_bytes"], 12);
    assert_eq!(r["request_text_bytes"], 3);
    assert_eq!(r["truncated"], true);
    assert_eq!(r["original_text_sha256"], digest(text.as_bytes()));
    assert_eq!(r["request_text_sha256"], digest(expected.as_bytes()));
    assert_eq!(r["confidence"], Value::Null);
    assert_eq!(r["request_transcript_verified"], true);
    assert_eq!(r["requests_so_far"], 1);
    let s = &records[1];
    assert_eq!(s["event"], "summary");
    assert_eq!(s["status"], "ok");
    assert_eq!(s["accepted"], 1);
    assert_eq!(s["requests"], 1);
    let raw = String::from_utf8(out.stdout).unwrap();
    assert!(!raw.contains(text) && !raw.contains(expected), "truncated and original text are not printed, only digest/length flags");

    // A config bound that truncates the first character away must not send an
    // empty request. The real Host rejects it as empty_after_limit.
    let cfg2 = temp("empty-after-limit.json", &config("voice-in", true, 1, FULL_RIGHTS));
    let out2 = run(&["voice-query", "--config", cfg2.0.to_str().unwrap(), "--transcript", "你", "--utterance-id", "10"]);
    assert_eq!(out2.status.code(), Some(4), "stderr: {} stdout: {}", String::from_utf8_lossy(&out2.stderr), String::from_utf8_lossy(&out2.stdout));
    let rows2 = rows(&out2);
    assert_eq!(rows2.len(), 1, "only a typed error, no request record and no success summary: {rows2:?}");
    assert_eq!(rows2[0]["event"], "error");
    assert_eq!(rows2[0]["kind"], "voice_rejected");
    assert!(rows2[0]["typed"].as_str().unwrap().contains("empty_after_limit"), "{}", rows2[0]["typed"]);
    assert_eq!(rows2[0]["requests_emitted"], 0);
    assert_eq!(rows2[0]["queries_processed"], 1);
    assert!(out2.stderr.len() > 0);
}

#[test]
fn actual_hr_host_voice_query_empty_operator_transcript_is_gate_rejected_before_host_and_emits_no_request() {
    let cfg = temp("empty.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript", "", "--utterance-id", "3"]);
    assert_eq!(out.status.code(), Some(4), "stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let records = rows(&out);
    assert_eq!(records.len(), 1, "no request record and no summary for an empty transcript: {records:?}");
    assert_eq!(records[0]["event"], "error");
    assert_eq!(records[0]["kind"], "empty_transcript");
    assert!(records[0]["typed"].as_str().unwrap().contains("empty_transcript"));
    assert_eq!(records[0]["requests_emitted"], 0);
    assert_eq!(records[0]["queries_processed"], 0);
    assert!(out.stderr.len() > 0);
}

#[test]
fn actual_hr_host_voice_query_disabled_or_missing_inference_right_has_zero_requests_and_no_fake_summary() {
    let transcript = "must never reach a model when voice is disabled or unauthorized";
    for (name, enabled, rights, expected_reason) in [
        ("disabled.json", false, FULL_RIGHTS, "voice_disabled"),
        ("no-inference.json", true, &["fire", "renew", "commit"][..], "no_inference"),
    ] {
        let cfg = temp(name, &config("voice-in", enabled, 8192, rights));
        let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript", transcript, "--utterance-id", "5"]);
        assert_eq!(out.status.code(), Some(4), "{name} stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
        let records = rows(&out);
        assert_eq!(records.len(), 1, "{name}: only a typed error with no request/summary: {records:?}");
        let e = &records[0];
        assert_eq!(e["event"], "error");
        assert_eq!(e["kind"], "voice_rejected");
        assert!(e["typed"].as_str().unwrap().contains(expected_reason), "{name}: {}", e["typed"]);
        assert_eq!(e["requests_emitted"], 0);
        assert_eq!(e["queries_processed"], 1);
        assert!(out.stderr.len() > 0);
        let raw = String::from_utf8(out.stdout).unwrap();
        assert!(!raw.contains("voice_request") && !raw.contains("summary"), "{name}: no fake success");
        assert!(!raw.contains(transcript), "{name}: transcript is not echoed");
    }
}

#[test]
fn actual_hr_host_voice_query_refuses_model_routes_before_host_and_never_opens_a_second_endpoint() {
    let mut doc: Value = serde_json::from_slice(&config("voice-in", true, 8192, FULL_RIGHTS)).unwrap();
    doc["model_routes"] = json!([{
        "model": {"kind": "script", "path": "unused-extra-route.json", "model": "other-model", "provider": "offline-other"}
    }]);
    let cfg = temp("routes.json", &serde_json::to_vec_pretty(&doc).unwrap());
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript", "must not be sent to any route", "--utterance-id", "1"]);
    assert_eq!(out.status.code(), Some(4), "stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let records = rows(&out);
    assert_eq!(records.len(), 1, "typed error only, no request record and no fake summary: {records:?}");
    assert_eq!(records[0]["event"], "error");
    assert_eq!(records[0]["kind"], "unsupported_config");
    assert!(records[0]["typed"].as_str().unwrap().contains("model_routes"), "{}", records[0]["typed"]);
    assert_eq!(records[0]["requests_emitted"], 0);
    assert!(out.stderr.len() > 0);
}

#[test]
fn offline_voice_query_refuses_extra_anchor_requests_before_reading_a_transcript() {
    let mut doc: Value = serde_json::from_slice(&config("voice-in", true, 8192, FULL_RIGHTS)).unwrap();
    doc["capture"]["change"]["voice_query_anchor"] = json!(true);
    let mut observer = doc["triggers"][0].clone();
    observer["source"] = json!({"kind": "frame_change", "frame_change": {"feed": 1}});
    observer["limits"]["budget"]["rpm_class"] = json!("shared");
    observer["capture"]["feeds"] = json!([{
        "id": 1, "formats": ["raw"], "window": {"latest": {"count": 1, "max_age_ms": 1000}}
    }]);
    observer["rights"] = json!(["fire", "renew", "commit", "inference", "view", "capture"]);
    doc["triggers"].as_array_mut().unwrap().push(observer);
    let cfg = temp("anchored.json", &serde_json::to_vec(&doc).unwrap());
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(),
        "--transcript-file", "-", "--utterance-id", "1"]);
    assert_eq!(out.status.code(), Some(4));
    let records = rows(&out);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["kind"], "unsupported_config", "{records:?}");
    assert!(records[0]["typed"].as_str().unwrap().contains("voice_query_anchor"));
    assert_eq!(records[0]["requests_emitted"], 0);

    doc["capture"]["change"]["enabled"] = json!(false);
    let cfg = temp("no-watching.json", &serde_json::to_vec(&doc).unwrap());
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(),
        "--transcript", "local input", "--utterance-id", "1"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(rows(&out)[0]["event"], "voice_request");
}

// ---- Phase131: explicit local transcript-file inputs ------------------------

#[test]
fn actual_hr_host_voice_query_reads_unicode_newlines_quotes_from_transcript_file_and_verifies_actual_request() {
    let cfg = temp("file-default.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let text = "打开设置\n第二行 \"quoted\" \\ slash";
    let transcript = temp("unicode-newline-quotes.txt", text.as_bytes());
    let path = transcript.0.to_str().unwrap().to_owned();
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", &path, "--utterance-id", "43"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}\nstdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 2, "one verified actual request then summary: {records:?}");
    let r = &records[0];
    assert_eq!(r["schema"], SCHEMA);
    assert_eq!(r["event"], "voice_request");
    assert_eq!(r["query_index"], 0);
    assert_eq!(r["seq"], 1);
    assert_eq!(r["utterance_id"], 43);
    assert_eq!(r["owner_trigger"], "T1");
    assert_eq!(r["channel"], "voice-in");
    assert_eq!(r["ack_kind"], "accepted");
    assert_eq!(r["original_bytes"], text.len() as u64);
    assert_eq!(r["request_text_bytes"], text.len() as u64);
    assert_eq!(r["truncated"], false);
    assert_eq!(r["original_text_sha256"], digest(text.as_bytes()));
    assert_eq!(r["request_text_sha256"], digest(text.as_bytes()));
    assert_eq!(r["confidence"], Value::Null);
    assert_eq!(r["request_index"], 0);
    assert_eq!(r["requests_so_far"], 1);
    assert_eq!(r["provider"], "offline-voice");
    assert_eq!(r["model"], "scripted-voice");
    assert_eq!(r["request_voice_query_count"], 1);
    assert_eq!(r["request_transcript_verified"], true);
    assert_eq!(r["route_verified"], true);
    let s = &records[1];
    assert_eq!(s["event"], "summary");
    assert_eq!(s["status"], "ok");
    assert_eq!(s["queries"], 1);
    assert_eq!(s["accepted"], 1);
    assert_eq!(s["requests"], 1);
    assert_eq!(s["host_model_requests"], 1);
    assert_eq!(s["host_model_rounds"], 1);
    assert_eq!(s["transcript_printed"], false);
    let raw = String::from_utf8(out.stdout).unwrap();
    assert!(!raw.contains(text), "raw transcript must not be echoed: {raw}");
    for part in ["打开设置", "第二行", "quoted", "slash", &path] {
        assert!(!raw.contains(part), "output must not echo transcript fragment/path {part:?}: {raw}");
    }
    assert_eq!(fs::read(&transcript.0).unwrap(), text.as_bytes(), "file content is read only and unchanged");
}

#[test]
fn actual_hr_host_voice_query_pairs_multiple_transcript_files_in_order_and_proves_utf8_bounds() {
    let max_bytes = 24usize;
    let cfg = temp("multi-files.json", &config("voice-in", true, max_bytes, FULL_RIGHTS));
    let texts = [
        "第一 \"quoted\"\nline2 end",
        "second file with unicode 你好\nend",
        "third short",
    ];
    let ids = [11u64, 12, 13];
    let files: Vec<_> = texts.iter().enumerate().map(|(i, text)| temp(&format!("multi-{i}.txt"), text.as_bytes())).collect();
    let paths: Vec<String> = files.iter().map(|file| file.0.to_str().unwrap().to_owned()).collect();
    let out = run(&[
        "voice-query", "--config", cfg.0.to_str().unwrap(),
        "--transcript-file", &paths[0], "--utterance-id", "11",
        "--transcript-file", &paths[1], "--utterance-id", "12",
        "--transcript-file", &paths[2], "--utterance-id", "13",
        "--confidence", "0.35",
    ]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}\nstdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 4, "three actual request records plus summary: {records:?}");
    for (index, (text, id)) in texts.iter().zip(ids).enumerate() {
        let (expected_text, original_bytes, truncated) = truncate_utterance(text, max_bytes);
        assert_eq!(original_bytes, text.len());
        assert!(!expected_text.is_empty(), "test input must not truncate to empty");
        let r = &records[index];
        assert_eq!(r["event"], "voice_request");
        assert_eq!(r["query_index"], index as u64);
        assert_eq!(r["seq"], index as u64 + 1);
        assert_eq!(r["utterance_id"], id);
        assert_eq!(r["original_bytes"], text.len() as u64);
        assert_eq!(r["request_text_bytes"], expected_text.len() as u64);
        assert_eq!(r["truncated"], truncated);
        assert_eq!(r["original_text_sha256"], digest(text.as_bytes()));
        assert_eq!(r["request_text_sha256"], digest(expected_text.as_bytes()));
        assert_eq!(r["confidence"].as_f64().unwrap(), 0.35);
        assert_eq!(r["request_index"], index as u64);
        assert_eq!(r["requests_so_far"], index as u64 + 1);
        assert_eq!(r["request_transcript_verified"], true);
        assert_eq!(r["route_verified"], true);
    }
    assert!(records[0]["truncated"] == true && records[1]["truncated"] == true, "the first two files exceed the 24-byte bound");
    assert_eq!(records[2]["truncated"], false, "the short third file fits the bound");
    let s = &records[3];
    assert_eq!(s["event"], "summary");
    assert_eq!(s["status"], "ok");
    assert_eq!(s["queries"], 3);
    assert_eq!(s["accepted"], 3);
    assert_eq!(s["duplicates"], 0);
    assert_eq!(s["rejected"], 0);
    assert_eq!(s["requests"], 3);
    assert_eq!(s["host_model_requests"], 3);
    assert_eq!(s["host_model_rounds"], 3);
    let raw = String::from_utf8(out.stdout).unwrap();
    for text in &texts { assert!(!raw.contains(text), "multi-file transcript echoed: {raw}"); }
    for path in &paths { assert!(!raw.contains(path), "file path echoed in output: {path:?}"); }
}

#[test]
fn actual_hr_host_voice_query_file_inputs_keep_duplicate_same_id_semantics_without_a_second_request() {
    let cfg = temp("file-duplicate.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let first = "first file transcript";
    let late = "late file revision must not rewrite the started request";
    let f1 = temp("dup-first.txt", first.as_bytes());
    let f2 = temp("dup-late.txt", late.as_bytes());
    let p1 = f1.0.to_str().unwrap().to_owned();
    let p2 = f2.0.to_str().unwrap().to_owned();
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", &p1, "--utterance-id", "17", "--transcript-file", &p2, "--utterance-id", "17"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}\nstdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 3, "one actual request, one duplicate no-op, one summary: {records:?}");
    let r = &records[0];
    assert_eq!(r["event"], "voice_request");
    assert_eq!(r["seq"], 1);
    assert_eq!(r["utterance_id"], 17);
    assert_eq!(r["original_bytes"], first.len() as u64);
    assert_eq!(r["request_text_sha256"], digest(first.as_bytes()));
    assert_eq!(r["requests_so_far"], 1);
    let d = &records[1];
    assert_eq!(d["event"], "duplicate");
    assert_eq!(d["seq"], 2);
    assert_eq!(d["utterance_id"], 17);
    assert_eq!(d["ack_kind"], "duplicate");
    assert_eq!(d["new_requests"], 0);
    assert_eq!(d["requests_so_far"], 1);
    assert_eq!(d["request_index"], Value::Null);
    let s = &records[2];
    assert_eq!(s["event"], "summary");
    assert_eq!(s["queries"], 2);
    assert_eq!(s["accepted"], 1);
    assert_eq!(s["duplicates"], 1);
    assert_eq!(s["requests"], 1);
    assert_eq!(s["host_model_requests"], 1);
    assert_eq!(s["host_model_rounds"], 1);
    let raw = String::from_utf8(out.stdout).unwrap();
    assert!(!raw.contains(first) && !raw.contains(late));
    assert!(!raw.contains(&p1) && !raw.contains(&p2));
}

#[test]
fn actual_hr_host_voice_query_mixes_inline_and_file_pairs_in_order_and_rejects_both_for_one_pair() {
    let cfg = temp("mixed.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let inline = "inline pair transcript";
    let file_text = "file pair transcript 你好";
    let file = temp("mixed-file.txt", file_text.as_bytes());
    let file_path = file.0.to_str().unwrap().to_owned();
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript", inline, "--utterance-id", "21", "--transcript-file", &file_path, "--utterance-id", "22"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}\nstdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let records = rows(&out);
    assert_eq!(records.len(), 3, "two actual requests then summary: {records:?}");
    assert_eq!(records[0]["utterance_id"], 21);
    assert_eq!(records[0]["original_text_sha256"], digest(inline.as_bytes()));
    assert_eq!(records[0]["request_index"], 0);
    assert_eq!(records[1]["utterance_id"], 22);
    assert_eq!(records[1]["original_text_sha256"], digest(file_text.as_bytes()));
    assert_eq!(records[1]["request_index"], 1);
    assert_eq!(records[2]["event"], "summary");
    assert_eq!(records[2]["queries"], 2);
    assert_eq!(records[2]["accepted"], 2);
    assert_eq!(records[2]["requests"], 2);
    let raw = String::from_utf8(out.stdout).unwrap();
    assert!(!raw.contains(inline) && !raw.contains(file_text) && !raw.contains(&file_path));

    // Two sources for one pair: two source flags but one utterance id. The
    // parser rejects it as usage (exit2, no JSON records, no Host).
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript", "must not be sent", "--transcript-file", &file_path, "--utterance-id", "30"]);
    assert_eq!(out.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty(), "usage refusal has no formal request/error records");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("cannot share one pair") || stderr.contains("each transcript source"), "{stderr}");
    assert!(!stderr.contains("must not be sent") && !stderr.contains(&file_path), "usage refusal must not echo inline/file input: {stderr}");
}

#[test]
fn actual_hr_host_voice_query_empty_transcript_file_is_gate_rejected_before_host_with_zero_requests() {
    let cfg = temp("empty-file.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let empty = temp("empty.txt", b"");
    let path = empty.0.to_str().unwrap().to_owned();
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", &path, "--utterance-id", "31"]);
    assert_eq!(out.status.code(), Some(4), "stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let records = rows(&out);
    assert_eq!(records.len(), 1, "no request record and no summary for an empty file: {records:?}");
    let e = &records[0];
    assert_eq!(e["event"], "error");
    assert_eq!(e["kind"], "empty_transcript");
    assert!(e["typed"].as_str().unwrap().contains("empty_transcript"));
    assert_eq!(e["queries_planned"], 1);
    assert_eq!(e["queries_processed"], 0);
    assert_eq!(e["requests_emitted"], 0);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stdout.contains("voice_request") && !stdout.contains("summary"));
    assert!(!stdout.contains(&path) && !stderr.contains(&path), "file path not echoed");
}

#[test]
fn actual_hr_host_voice_query_rejects_transcript_file_over_hard_limit_via_bounded_read_before_host() {
    let cfg = temp("over-file.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let marker = b"DO-NOT-ECHO-HARD-LIMIT-MARKER";
    let mut bytes = marker.to_vec();
    bytes.resize(MAX_UTTERANCE_BYTES_HARD + 65_536, b'a');
    let file = temp("over-hard-limit.txt", &bytes);
    let path = file.0.to_str().unwrap().to_owned();
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", &path, "--utterance-id", "41"]);
    assert_eq!(out.status.code(), Some(4), "stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let records = rows(&out);
    assert_eq!(records.len(), 1, "typed error only; no request and no fake summary: {records:?}");
    let e = &records[0];
    assert_eq!(e["event"], "error");
    assert_eq!(e["kind"], "transcript_too_large");
    let typed = e["typed"].as_str().unwrap();
    assert!(typed.contains(&MAX_UTTERANCE_BYTES_HARD.to_string()), "{typed}");
    assert!(typed.contains(&(MAX_UTTERANCE_BYTES_HARD + 1).to_string()), "bounded read cap is named: {typed}");
    assert_eq!(e["queries_planned"], 1);
    assert_eq!(e["queries_processed"], 0);
    assert_eq!(e["requests_emitted"], 0);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stdout.contains("voice_request") && !stdout.contains("summary"));
    let marker_text = std::str::from_utf8(marker).unwrap();
    assert!(!stdout.contains(marker_text) && !stderr.contains(marker_text), "over-limit file content not echoed");
    assert!(!stdout.contains(&path) && !stderr.contains(&path), "over-limit file path not echoed");
    assert!(stdout.len() < 4096 && stderr.len() < 4096, "bounded error records");
}

#[test]
fn actual_hr_host_voice_query_missing_directory_or_non_utf8_transcript_file_is_typed_path_free_with_zero_requests() {
    let cfg = temp("bad-files.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let missing = std::env::temp_dir().join(format!("hr-phase131-definitely-missing-{}-{}.txt", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_file(&missing);
    let directory = std::env::temp_dir();
    let invalid_utf8 = temp("not-utf8.bin", &[0xff, 0xfe, 0x80, b'x']);
    for (path, expected_kind) in [
        (missing.to_str().unwrap().to_owned(), "transcript_file_not_found"),
        (directory.to_str().unwrap().to_owned(), "transcript_file_not_regular"),
        (invalid_utf8.0.to_str().unwrap().to_owned(), "transcript_file_not_utf8"),
    ] {
        let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", &path, "--utterance-id", "51"]);
        assert_eq!(out.status.code(), Some(4), "{expected_kind} stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
        let records = rows(&out);
        assert_eq!(records.len(), 1, "{expected_kind}: typed error only, no request/summary: {records:?}");
        let e = &records[0];
        assert_eq!(e["event"], "error");
        assert_eq!(e["kind"], expected_kind);
        assert_eq!(e["queries_planned"], 1);
        assert_eq!(e["queries_processed"], 0);
        assert_eq!(e["requests_emitted"], 0);
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stdout.contains("voice_request") && !stdout.contains("summary"));
        assert!(!stdout.contains(&path) && !stderr.contains(&path), "{expected_kind}: path must not leak: stdout={stdout} stderr={stderr}");
        assert!(stdout.len() < 4096 && stderr.len() < 4096, "{expected_kind}: bounded error");
    }
}

// ---- Phase132: literal --transcript-file - reads bounded stdin --------------

#[test]
fn actual_hr_host_voice_query_reads_unicode_newlines_quotes_from_stdin_and_verifies_actual_request() {
    let cfg = temp("stdin-default.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let text = "stdin 打开设置\n第二行 \"quoted\" \\ slash";
    let out = run_with_stdin(
        &["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", "-", "--utterance-id", "44"],
        text.as_bytes(),
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}\nstdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 2, "one verified actual request then summary: {records:?}");
    let r = &records[0];
    assert_eq!(r["schema"], SCHEMA);
    assert_eq!(r["event"], "voice_request");
    assert_eq!(r["query_index"], 0);
    assert_eq!(r["seq"], 1);
    assert_eq!(r["utterance_id"], 44);
    assert_eq!(r["owner_trigger"], "T1");
    assert_eq!(r["channel"], "voice-in");
    assert_eq!(r["ack_kind"], "accepted");
    assert_eq!(r["original_bytes"], text.len() as u64);
    assert_eq!(r["request_text_bytes"], text.len() as u64);
    assert_eq!(r["truncated"], false);
    assert_eq!(r["original_text_sha256"], digest(text.as_bytes()));
    assert_eq!(r["request_text_sha256"], digest(text.as_bytes()));
    assert_eq!(r["confidence"], Value::Null);
    assert_eq!(r["request_index"], 0);
    assert_eq!(r["requests_so_far"], 1);
    assert_eq!(r["provider"], "offline-voice");
    assert_eq!(r["model"], "scripted-voice");
    assert_eq!(r["request_voice_query_count"], 1);
    assert_eq!(r["request_transcript_verified"], true);
    assert_eq!(r["route_verified"], true);
    let s = &records[1];
    assert_eq!(s["event"], "summary");
    assert_eq!(s["status"], "ok");
    assert_eq!(s["queries"], 1);
    assert_eq!(s["accepted"], 1);
    assert_eq!(s["requests"], 1);
    assert_eq!(s["host_model_requests"], 1);
    assert_eq!(s["host_model_rounds"], 1);
    assert_eq!(s["transcript_printed"], false);
    let raw = String::from_utf8(out.stdout).unwrap();
    for part in ["stdin 打开设置", "第二行", "quoted", "slash"] {
        assert!(!raw.contains(part), "stdin transcript fragment must not be echoed {part:?}: {raw}");
    }
}

#[test]
fn actual_hr_host_voice_query_mixes_inline_file_and_stdin_pairs_in_order() {
    let max_bytes = 24usize;
    let cfg = temp("stdin-mixed.json", &config("voice-in", true, max_bytes, FULL_RIGHTS));
    let inline = "inline 第一段 \"quoted\"\nline2 end";
    let from_stdin = "stdin 第二段 你好\n\"quoted2\"";
    let from_file = "third file 第三段";
    let file = temp("stdin-mixed-file.txt", from_file.as_bytes());
    let file_path = file.0.to_str().unwrap().to_owned();
    let out = run_with_stdin(
        &[
            "voice-query", "--config", cfg.0.to_str().unwrap(),
            "--transcript", inline, "--utterance-id", "31",
            "--transcript-file", "-", "--utterance-id", "32",
            "--transcript-file", &file_path, "--utterance-id", "33",
            "--confidence", "0.25",
        ],
        from_stdin.as_bytes(),
    );
    assert_eq!(out.status.code(), Some(0), "stderr: {}\nstdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 4, "three actual requests in pair order then summary: {records:?}");
    let texts = [inline, from_stdin, from_file];
    let ids = [31u64, 32, 33];
    for (index, (text, id)) in texts.iter().zip(ids).enumerate() {
        let (expected_text, original_bytes, truncated) = truncate_utterance(text, max_bytes);
        assert!(!expected_text.is_empty());
        let r = &records[index];
        assert_eq!(r["event"], "voice_request");
        assert_eq!(r["query_index"], index as u64);
        assert_eq!(r["seq"], index as u64 + 1);
        assert_eq!(r["utterance_id"], id);
        assert_eq!(r["original_bytes"], text.len() as u64);
        assert_eq!(r["original_bytes"], original_bytes as u64);
        assert_eq!(r["request_text_bytes"], expected_text.len() as u64);
        assert_eq!(r["truncated"], truncated);
        assert_eq!(r["original_text_sha256"], digest(text.as_bytes()));
        assert_eq!(r["request_text_sha256"], digest(expected_text.as_bytes()));
        assert_eq!(r["confidence"].as_f64().unwrap(), 0.25);
        assert_eq!(r["request_index"], index as u64);
        assert_eq!(r["requests_so_far"], index as u64 + 1);
        assert_eq!(r["request_transcript_verified"], true);
        assert_eq!(r["route_verified"], true);
    }
    assert!(records[0]["truncated"] == true && records[1]["truncated"] == true);
    assert_eq!(records[2]["truncated"], false);
    let s = &records[3];
    assert_eq!(s["event"], "summary");
    assert_eq!(s["status"], "ok");
    assert_eq!(s["queries"], 3);
    assert_eq!(s["accepted"], 3);
    assert_eq!(s["requests"], 3);
    assert_eq!(s["host_model_requests"], 3);
    assert_eq!(s["host_model_rounds"], 3);
    let raw = String::from_utf8(out.stdout).unwrap();
    for text in texts { assert!(!raw.contains(text), "mixed transcript echoed: {raw}"); }
    assert!(!raw.contains(&file_path));
}

#[test]
fn actual_hr_host_voice_query_empty_stdin_is_gate_rejected_before_host_with_zero_requests() {
    let cfg = temp("stdin-empty.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let out = run_with_stdin(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", "-", "--utterance-id", "51"], b"");
    assert_eq!(out.status.code(), Some(4), "stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let records = rows(&out);
    assert_eq!(records.len(), 1, "no request record and no summary for empty stdin: {records:?}");
    let e = &records[0];
    assert_eq!(e["event"], "error");
    assert_eq!(e["kind"], "empty_transcript");
    assert!(e["typed"].as_str().unwrap().contains("empty_transcript"));
    assert_eq!(e["queries_planned"], 1);
    assert_eq!(e["queries_processed"], 0);
    assert_eq!(e["requests_emitted"], 0);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains("voice_request") && !stdout.contains("summary"));
    assert!(out.stderr.len() > 0);
}

#[test]
fn actual_hr_host_voice_query_oversize_stdin_is_bounded_transcript_too_large_before_host() {
    let cfg = temp("stdin-over.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let marker = b"STDIN-DO-NOT-ECHO-HARD-LIMIT-MARKER";
    let mut bytes = marker.to_vec();
    bytes.resize(MAX_UTTERANCE_BYTES_HARD + 65_536, b'a');
    let out = run_with_stdin(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", "-", "--utterance-id", "52"], &bytes);
    assert_eq!(out.status.code(), Some(4), "stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let records = rows(&out);
    assert_eq!(records.len(), 1, "typed error only, no request/summary: {records:?}");
    let e = &records[0];
    assert_eq!(e["event"], "error");
    assert_eq!(e["kind"], "transcript_too_large");
    let typed = e["typed"].as_str().unwrap();
    assert!(typed.contains("stdin"));
    assert!(typed.contains(&MAX_UTTERANCE_BYTES_HARD.to_string()), "{typed}");
    assert!(typed.contains(&(MAX_UTTERANCE_BYTES_HARD + 1).to_string()), "bounded stdin read cap is named: {typed}");
    assert_eq!(e["queries_planned"], 1);
    assert_eq!(e["queries_processed"], 0);
    assert_eq!(e["requests_emitted"], 0);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stdout.contains("voice_request") && !stdout.contains("summary"));
    let marker_text = std::str::from_utf8(marker).unwrap();
    assert!(!stdout.contains(marker_text) && !stderr.contains(marker_text), "oversized stdin content must not be echoed");
    assert!(stdout.len() < 4096 && stderr.len() < 4096, "bounded error records");
}

#[test]
fn actual_hr_host_voice_query_invalid_utf8_stdin_is_typed_path_and_raw_free_with_zero_requests() {
    let cfg = temp("stdin-utf8.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let out = run_with_stdin(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", "-", "--utterance-id", "53"], &[0xff, 0xfe, 0x80, b'x']);
    assert_eq!(out.status.code(), Some(4), "stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let records = rows(&out);
    assert_eq!(records.len(), 1, "typed error only, no request/summary: {records:?}");
    let e = &records[0];
    assert_eq!(e["event"], "error");
    assert_eq!(e["kind"], "transcript_file_not_utf8");
    assert!(e["typed"].as_str().unwrap().contains("stdin"));
    assert!(e["typed"].as_str().unwrap().contains("not valid UTF-8"));
    assert_eq!(e["queries_planned"], 1);
    assert_eq!(e["queries_processed"], 0);
    assert_eq!(e["requests_emitted"], 0);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains("voice_request") && !stdout.contains("summary"));
    assert!(out.stderr.len() > 0);
    assert!(stdout.len() < 4096 && out.stderr.len() < 4096);
}

#[test]
fn actual_hr_host_voice_query_rejects_multiple_stdin_sources_as_usage_without_starting_host() {
    let cfg = temp("stdin-multiple.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let out = run_with_stdin(
        &["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", "-", "--utterance-id", "61", "--transcript-file", "-", "--utterance-id", "62"],
        b"STDIN-SECOND-SOURCE-MUST-NOT-BE-USED",
    );
    assert_eq!(out.status.code(), Some(2), "stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(out.stdout.is_empty(), "usage refusal has no formal request/error JSON records");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("at most one") && stderr.contains("stdin"), "{stderr}");
    assert!(!stderr.contains("STDIN-SECOND-SOURCE-MUST-NOT-BE-USED"));
    assert!(!stderr.contains("voice_request") && !stderr.contains("summary"));
    assert!(stderr.len() < 4096);
}

// ---- Phase133: explicit stdin wall-clock timeout and worker cleanup ----------

#[test]
fn actual_hr_host_voice_query_times_out_open_stdin_promptly_typed_zero_host() {
    let cfg = temp("stdin-timeout-open.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let cfg_path = cfg.0.to_str().unwrap().to_owned();
    // The parent keeps stdin write handle open, writes zero bytes and never sends EOF.
    let (out, elapsed) = run_with_open_stdin(
        &["voice-query", "--config", &cfg_path, "--transcript-file", "-", "--utterance-id", "71", "--stdin-timeout-ms", "100"],
        b"",
        Duration::from_secs(10),
    );
    eprintln!("PHASE133_OPEN_STDIN_TIMEOUT elapsed={elapsed:?} code={:?}", out.status.code());
    assert_eq!(out.status.code(), Some(4), "elapsed={elapsed:?} stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(elapsed < Duration::from_secs(5), "100ms stdin timeout must terminate the CLI promptly, not wait for EOF: elapsed={elapsed:?}");
    let records = rows(&out);
    assert_eq!(records.len(), 1, "stdout must be only the typed error; no request and no summary: {records:?}");
    let e = &records[0];
    assert_eq!(e["schema"], SCHEMA);
    assert_eq!(e["event"], "error");
    assert_eq!(e["kind"], "transcript_stdin_timeout");
    let typed = e["typed"].as_str().unwrap();
    assert!(typed.contains("100 ms"), "{typed}");
    assert!(typed.contains("no Host was constructed") && typed.contains("no request was sent"), "{typed}");
    assert!(typed.contains("not cooperatively cancelled"), "{typed}");
    assert_eq!(e["queries_planned"], 1);
    assert_eq!(e["queries_processed"], 0);
    assert_eq!(e["requests_emitted"], 0);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(stdout.lines().count(), 1, "stdout only error JSONL record: {stdout}");
    assert!(!stdout.contains("voice_request") && !stdout.contains("summary"));
    assert!(stderr.contains("100 ms") && !stderr.contains("voice_request") && !stderr.contains("summary"));
    assert!(!stdout.contains(&cfg_path) && !stderr.contains(&cfg_path), "no config/path echo in timeout failure");
    assert!(stdout.len() < 4096 && stderr.len() < 4096, "bounded timeout failure");
}

#[test]
fn actual_hr_host_voice_query_small_stdin_before_custom_timeout_is_accepted_and_verified() {
    let cfg = temp("stdin-timeout-valid.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let text = "timeout-mode small stdin 你好\n\"quoted\"";
    // Custom 5000ms and the inclusive upper bound 600000ms are both accepted;
    // closed small input arrives before either timer and traverses the real path.
    for timeout_ms in ["5000", "600000"] {
        let out = run_with_stdin(
            &["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript-file", "-", "--utterance-id", "72", "--stdin-timeout-ms", timeout_ms],
            text.as_bytes(),
        );
        assert_eq!(out.status.code(), Some(0), "timeout={timeout_ms} stderr: {} stdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
        assert!(out.stderr.is_empty());
        let records = rows(&out);
        assert_eq!(records.len(), 2, "actual voice request then summary: {records:?}");
        let r = &records[0];
        assert_eq!(r["event"], "voice_request");
        assert_eq!(r["utterance_id"], 72);
        assert_eq!(r["original_bytes"], text.len() as u64);
        assert_eq!(r["request_text_bytes"], text.len() as u64);
        assert_eq!(r["truncated"], false);
        assert_eq!(r["original_text_sha256"], digest(text.as_bytes()));
        assert_eq!(r["request_text_sha256"], digest(text.as_bytes()));
        assert_eq!(r["confidence"], Value::Null);
        assert_eq!(r["request_index"], 0);
        assert_eq!(r["requests_so_far"], 1);
        assert_eq!(r["provider"], "offline-voice");
        assert_eq!(r["model"], "scripted-voice");
        assert_eq!(r["request_transcript_verified"], true);
        assert_eq!(r["route_verified"], true);
        let s = &records[1];
        assert_eq!(s["event"], "summary");
        assert_eq!(s["status"], "ok");
        assert_eq!(s["queries"], 1);
        assert_eq!(s["accepted"], 1);
        assert_eq!(s["requests"], 1);
        assert_eq!(s["host_model_requests"], 1);
        assert_eq!(s["host_model_rounds"], 1);
        let raw = String::from_utf8(out.stdout).unwrap();
        assert!(!raw.contains(text), "stdin transcript echoed: {raw}");
    }
}

#[test]
fn actual_hr_host_voice_query_stdin_timeout_argument_validation_is_usage_exit2_without_host() {
    let cfg = temp("stdin-timeout-args.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let cfg_path = cfg.0.to_str().unwrap().to_owned();
    let regular = temp("stdin-timeout-regular.txt", b"regular file must not enable timeout flag");
    let regular_path = regular.0.to_str().unwrap().to_owned();
    let args = |parts: &[&str]| -> Vec<String> { parts.iter().map(|part| part.to_string()).collect() };
    let cases = vec![
        (args(&["voice-query", "--config", &cfg_path, "--transcript-file", "-", "--utterance-id", "81", "--stdin-timeout-ms", "0"]), "1..=600000"),
        (args(&["voice-query", "--config", &cfg_path, "--transcript-file", "-", "--utterance-id", "81", "--stdin-timeout-ms", "600001"]), "1..=600000"),
        (args(&["voice-query", "--config", &cfg_path, "--transcript-file", "-", "--utterance-id", "81", "--stdin-timeout-ms", "-1"]), "1..=600000"),
        (args(&["voice-query", "--config", &cfg_path, "--transcript-file", "-", "--utterance-id", "81", "--stdin-timeout-ms", "100", "--stdin-timeout-ms", "100"]), "may be given once"),
        (args(&["voice-query", "--config", &cfg_path, "--transcript-file", "-", "--utterance-id", "81", "--stdin-timeout-ms"]), "needs a value"),
        (args(&["voice-query", "--config", &cfg_path, "--transcript", "inline input must not use stdin timeout", "--utterance-id", "81", "--stdin-timeout-ms", "100"]), "only valid together with a literal --transcript-file - stdin source"),
        (args(&["voice-query", "--config", &cfg_path, "--transcript-file", &regular_path, "--utterance-id", "81", "--stdin-timeout-ms", "100"]), "only valid together with a literal --transcript-file - stdin source"),
    ];
    for (case, needle) in cases {
        let refs: Vec<&str> = case.iter().map(String::as_str).collect();
        let out = run(&refs);
        assert_eq!(out.status.code(), Some(2), "case={case:?} stderr={} stdout={}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
        assert!(out.stdout.is_empty(), "usage refusal has no formal JSON/Host/request: {case:?} stdout={}", String::from_utf8_lossy(&out.stdout));
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains(needle), "case={case:?} stderr={stderr}");
        assert!(!stderr.contains("inline input must not use stdin timeout") && !stderr.contains(&regular_path) && !stderr.contains(&cfg_path));
        assert!(!stderr.contains("voice_request") && !stderr.contains("summary"));
        assert!(stderr.len() < 4096, "bounded usage refusal");
    }
}

#[test]
fn voice_query_usage_errors_exit_two_before_config_or_stdin_and_help_prints_usage() {
    let usage = concat!(
        "usage: hr-host voice-query --config <host.json> ",
        "((--transcript <text> | --transcript-file <path|->) --utterance-id <ID> ... ",
        "| --stdin-json --utterance-id <ID> [--utterance-id <ID> ...]) ",
        "[--confidence <0..1>] [--final] [--stdin-timeout-ms <1..=600000>]",
    );
    let check_out = |out: &Output, label: &str, needle: &str| {
        assert_eq!(out.status.code(), Some(2), "{label}");
        assert!(
            out.stdout.is_empty(),
            "{label}: usage refusal must not emit JSON stdout"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(needle),
            "{label}: missing {needle}: {stderr}"
        );
        assert!(stderr.contains(usage), "{label}: missing usage: {stderr}");
        assert!(
            !stderr.contains("cannot read host config"),
            "{label} reached config I/O: {stderr}"
        );
        assert!(
            !stderr.contains("PHASE127-USAGE-CANARY"),
            "{label} echoed transcript canary: {stderr}"
        );
        assert!(
            !stderr.contains("voice_request") && !stderr.contains("summary"),
            "{label}: {stderr}"
        );
        assert!(stderr.len() < 4096, "{label}: bounded usage refusal");
    };
    let check = |args: &[&str], needle: &str| {
        let out = run(args);
        check_out(&out, &format!("{args:?}"), needle);
    };
    for help in ["--help", "-h"] {
        let out = run(&["voice-query", help]);
        assert_eq!(out.status.code(), Some(0), "{help}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), usage, "{help}");
        assert!(out.stderr.is_empty(), "{help}");
    }
    check(&["voice-query"], "--config is required");
    check(&["voice-query", "--config"], "--config needs a value");
    check(
        &["voice-query", "--config", "missing.json", "--transcript"],
        "--transcript needs a value",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--utterance-id",
            "1",
        ],
        "a transcript source and --utterance-id are required",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--transcript",
            "PHASE127-USAGE-CANARY",
        ],
        "a transcript source and --utterance-id are required",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--transcript",
            "PHASE127-USAGE-CANARY",
            "--utterance-id",
            "1",
            "--bogus",
        ],
        "unknown voice-query argument `--bogus`",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--config",
            "other.json",
            "--transcript",
            "PHASE127-USAGE-CANARY",
            "--utterance-id",
            "1",
        ],
        "--config may be given once",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--stdin-json",
            "--stdin-json",
            "--utterance-id",
            "1",
        ],
        "--stdin-json may be given once",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--transcript",
            "PHASE127-USAGE-CANARY",
            "--utterance-id",
            "1",
            "--final",
            "--final",
        ],
        "--final may be given once",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--transcript",
            "PHASE127-USAGE-CANARY",
            "--utterance-id",
            "1",
            "--confidence",
            "0.5",
            "--confidence",
            "0.5",
        ],
        "--confidence may be given once",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--transcript",
            "PHASE127-USAGE-CANARY",
            "--utterance-id",
            "1",
            "--confidence",
            "abc",
        ],
        "`abc` is not a confidence number",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--transcript",
            "PHASE127-USAGE-CANARY",
            "--utterance-id",
            "abc",
        ],
        "`abc` is not a positive utterance id",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--transcript-file",
            "",
            "--utterance-id",
            "1",
        ],
        "--transcript-file needs a nonempty path or literal `-` for stdin",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--transcript",
            "PHASE127-USAGE-CANARY",
            "--utterance-id",
            "1",
            "--stdin-timeout-ms",
            "abc",
        ],
        "must be an integer in 1..=600000",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--stdin-json",
            "--transcript",
            "PHASE127-USAGE-CANARY",
            "--utterance-id",
            "1",
        ],
        "--stdin-json cannot be combined with --transcript or --transcript-file",
    );
    check(
        &[
            "voice-query",
            "--config",
            "missing.json",
            "--transcript",
            "PHASE127-USAGE-CANARY",
            "--transcript",
            "PHASE127-USAGE-CANARY",
            "--utterance-id",
            "1",
        ],
        "needs exactly one matching --utterance-id",
    );
    let mut too_many = vec![
        "voice-query".to_owned(),
        "--config".to_owned(),
        "missing.json".to_owned(),
        "--stdin-json".to_owned(),
    ];
    for id in 1..=9 {
        too_many.push("--utterance-id".to_owned());
        too_many.push(id.to_string());
    }
    let refs: Vec<&str> = too_many.iter().map(String::as_str).collect();
    let out = run(&refs);
    check_out(
        &out,
        "too many utterance ids",
        "at most 8 ordered utterance pairs",
    );
}
