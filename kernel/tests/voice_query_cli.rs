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
};
use serde_json::{Value, json};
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
    c.concurrency.admission = Some(AdmissionConfig { base_rpm: 6, hard_rpm: 8, voice_rpm: 1, concurrency: 2, voice_slots: 1 });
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
fn actual_hr_host_voice_query_dedupes_started_utterance_and_never_emits_or_rewrites_a_second_request() {
    let cfg = temp("duplicate.json", &config("voice-in", true, 8192, FULL_RIGHTS));
    let first = "first operator transcript";
    let late = "late revision must not rewrite the started request";
    let out = run(&["voice-query", "--config", cfg.0.to_str().unwrap(), "--transcript", first, "--utterance-id", "7", "--transcript", late, "--utterance-id", "7"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}\nstdout: {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 3, "one actual request, one duplicate no-op, one summary: {records:?}");
    let r = &records[0];
    assert_eq!(r["event"], "voice_request");
    assert_eq!(r["seq"], 1);
    assert_eq!(r["utterance_id"], 7);
    assert_eq!(r["original_bytes"], first.len() as u64);
    assert_eq!(r["request_text_sha256"], digest(first.as_bytes()));
    assert_eq!(r["requests_so_far"], 1);
    assert_eq!(r["truncated"], false);
    let d = &records[1];
    assert_eq!(d["event"], "duplicate");
    assert_eq!(d["query_index"], 1);
    assert_eq!(d["seq"], 2);
    assert_eq!(d["utterance_id"], 7);
    assert_eq!(d["ack_kind"], "duplicate");
    assert_eq!(d["new_requests"], 0);
    assert_eq!(d["requests_so_far"], 1);
    assert_eq!(d["request_index"], Value::Null);
    let s = &records[2];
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

