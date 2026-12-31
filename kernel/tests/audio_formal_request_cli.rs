//! Real-process tests for `hr-host audio-request`: explicit offline one-shot local
//! WAVE -> ordinary Host stage/deliver -> actual in-process recording transport request.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hyperreactor_kernel::{
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, Effort, ExternalSpec, Protocol, RenewMode, SourceKind,
            TargetKind, ToolSearch,
        },
    },
    host::config::{HostConfig, ModelConfig, ScriptModelConfig},
    media::audio::AUDIO_WAV_DATA_URL_PREFIX,
};
use serde_json::{Value, json};
use std::{
    fs,
    process::{Command, Output, Stdio},
    sync::atomic::Ordering,
};

#[path = "audio_harness/shared.rs"]
mod shared;

use shared::*;

const SCHEMA: &str = "hyperreactor.kernel.audio-file-formal-request/1";
fn temp(name: &str, bytes: &[u8]) -> Temp {
    let path = std::env::temp_dir().join(format!(
        "hr-phase125-formal-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&path, bytes).unwrap();
    Temp(path)
}
fn run(args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_hr-host"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    if std::env::var_os("HR_PHASE125_TRACE").is_some() {
        eprintln!(
            "PHASE125_PROCESS exit={:?} args={args:?}\nPHASE125_STDOUT\n{}\nPHASE125_STDERR\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    out
}
fn rows(out: &Output) -> Vec<Value> {
    let text = std::str::from_utf8(&out.stdout).unwrap();
    text.lines()
        .map(|line| {
            assert!(
                line.len() < 2048,
                "bounded formal record without base64 payload"
            );
            serde_json::from_str(line).unwrap()
        })
        .collect()
}
/// Configuration is parsed by the real binary from this JSON; only public Host/contract types are used to build it.
fn config(channel: &str, rights: &[&str]) -> Vec<u8> {
    config_limits(channel, rights, 10_000)
}
fn config_limits(channel: &str, rights: &[&str], max_fires: u32) -> Vec<u8> {
    let mut c = HostConfig::default();
    c.device.url = "https://offline.invalid/audio-request".to_owned();
    c.model = Some(ModelConfig::Script(ScriptModelConfig {
        path: "not-read-by-explicit-offline-mode.json".to_owned(),
        model: "scripted-audio".to_owned(),
        provider: "offline-audio".to_owned(),
    }));
    let mut t = TriggerConfig::default();
    t.source.kind = SourceKind::External;
    t.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    t.target.kind = TargetKind::Llm;
    t.inference.protocol = Protocol::Functions;
    t.inference.provider = Some("offline-audio".to_owned());
    t.inference.model = Some("scripted-audio".to_owned());
    t.inference.effort = Effort::Low;
    t.inference.tool_search = ToolSearch::Off;
    t.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "process this local WAV chunk as formal audio input".to_owned(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Audio,
            source: Some("program:18446744073709551615.capture".to_owned()),
            ..Default::default()
        },
    ];
    t.input.tools.core = true;
    t.input.tools.tail = vec!["click".to_owned()];
    t.limits.max_fires = Some(max_fires);
    t.limits.expires_at_us = Some(u64::MAX / 2);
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
#[test]
fn audio_request_rejects_the_event_wildcard_before_any_dispatch() {
    let file = riff(&[
        chunk(b"fmt ", &pcm_fmt(1, 1, 16_000, 16)),
        chunk(b"data", &pcm_bytes(&[1, -2, 3, -4])),
    ]);
    let wav = temp("wildcard.wav", &file);
    let rights = ["fire", "renew", "commit", "inference", "hid", "view"];
    let mut both: Value = serde_json::from_slice(&config("*", &rights)).unwrap();
    let mut next: Value = serde_json::from_slice(&config("second", &rights)).unwrap();
    both["triggers"].as_array_mut().unwrap().push(next["triggers"][0].take());
    let cfg = temp("wildcard.json", &serde_json::to_vec(&both).unwrap());
    for (trigger, channel) in [("T1", "*"), ("T2", "second")] {
        let out = run(&[
            "audio-request",
            "--config", cfg.0.to_str().unwrap(),
            "--wav", wav.0.to_str().unwrap(),
            "--trigger", trigger,
            "--channel", channel,
            "--feed", "1",
        ]);
        assert_eq!(out.status.code(), Some(4));
        let records = rows(&out);
        assert_eq!(records.len(), 1);
        let error = &records[0];
        assert_eq!(error["event"], "error");
        assert_eq!(error["kind"], "channel_not_exclusive", "{error}");
        assert_eq!(error["requests_emitted"], 0);
        assert_eq!(error["chunks_emitted"], 0);
    }
}

#[test]
fn audio_request_routes_to_the_second_trigger_with_the_same_feed_number() {
    let file = riff(&[
        chunk(b"fmt ", &pcm_fmt(1, 1, 16_000, 16)),
        chunk(b"data", &pcm_bytes(&[7, -4, 2, -1])),
    ]);
    let wav = temp("two-triggers.wav", &file);
    let rights = ["fire", "renew", "commit", "inference", "hid", "view"];
    let mut both: Value = serde_json::from_slice(&config("first", &rights)).unwrap();
    let mut next: Value = serde_json::from_slice(&config("second", &rights)).unwrap();
    both["triggers"].as_array_mut().unwrap().push(next["triggers"][0].take());
    let cfg = temp("two-triggers.json", &serde_json::to_vec(&both).unwrap());
    let out = run(&[
        "audio-request",
        "--config", cfg.0.to_str().unwrap(),
        "--wav", wav.0.to_str().unwrap(),
        "--trigger", "T2",
        "--channel", "second",
        "--feed", "1",
        "--max-chunk-bytes", "4",
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let records = rows(&out);
    assert_eq!(records.len(), 3);
    for record in &records {
        assert_eq!(record["target_trigger"], "T2");
        assert_eq!(record["channel"], "second");
    }
    assert_eq!(records[0]["event"], "formal_request");
    assert_eq!(records[1]["event"], "formal_request");
    assert_eq!(records[2]["host_model_requests"], 2);
    assert!(records.iter().all(|r| r.get("delivery").is_none()));
}

fn shared_requests(trigger: &str, channel: &str, fires: u32, flags: &[&str]) -> Output {
    let file = riff(&[
        chunk(b"fmt ", &pcm_fmt(1, 1, 16_000, 16)),
        chunk(b"data", &pcm_bytes(&[7, -4, 2, -1])),
    ]);
    let wav = temp("shared.wav", &file);
    let rights = ["fire", "renew", "commit", "inference", "hid", "view"];
    // Same route, same feed number. Only the middle subscription has the
    // requested allowance, so a misrouted second chunk cannot pass unnoticed.
    let mut cfg: Value = serde_json::from_slice(&config_limits("speech", &rights, 1)).unwrap();
    let target: Value = serde_json::from_slice(&config_limits("speech", &rights, fires)).unwrap();
    let any: Value = serde_json::from_slice(&config_limits("*", &rights, 1)).unwrap();
    let triggers = cfg["triggers"].as_array_mut().unwrap();
    triggers.push(target["triggers"][0].clone());
    triggers.push(any["triggers"][0].clone());
    let cfg = temp("shared.json", &serde_json::to_vec(&cfg).unwrap());
    let mut args = vec![
        "audio-request",
        "--config",
        cfg.0.to_str().unwrap(),
        "--wav",
        wav.0.to_str().unwrap(),
        "--trigger",
        trigger,
        "--channel",
        channel,
        "--max-chunk-bytes",
        "4",
    ];
    args.extend_from_slice(flags);
    run(&args)
}

#[test]
fn direct_audio_request_only_delivers_to_the_selected_shared_subscription() {
    let out = shared_requests("T2", "speech", 2, &["--direct"]);
    assert!(out.status.success(), "{out:?}");
    let records = rows(&out);
    assert_eq!(records.len(), 3);
    for r in &records {
        assert_eq!(r["schema"], SCHEMA);
        assert_eq!(r["target_trigger"], "T2");
        assert_eq!(r["delivery"], "direct");
        assert_eq!(r["channel"], "speech");
    }
    for (i, r) in records[..2].iter().enumerate() {
        assert_eq!(r["event"], "formal_request");
        assert_eq!(r["request_index"], i);
        assert_eq!(r["audio_input_count"], 1);
        assert!(r["round"].is_u64());
    }
    assert_ne!(records[0]["round"], records[1]["round"]);
    assert_ne!(
        records[0]["pcm_s16le_sha256"],
        records[1]["pcm_s16le_sha256"]
    );
    assert_eq!(records[2]["event"], "summary");
    assert_eq!(records[2]["requests"], 2);
    assert_eq!(records[2]["host_model_requests"], 2);
    assert_eq!(records[2]["host_model_rounds"], 2);
}

#[test]
fn unrelated_startup_requests_are_never_counted_as_audio_chunks() {
    let file = riff(&[
        chunk(b"fmt ", &pcm_fmt(1, 1, 16_000, 16)),
        chunk(b"data", &pcm_bytes(&[7, -4, 2, -1])),
    ]);
    let wav = temp("startup.wav", &file);
    let rights = ["fire", "renew", "commit", "inference", "hid", "view"];
    let mut cfg: Value = serde_json::from_slice(&config_limits("speech", &rights, 1)).unwrap();
    let mut timer = cfg["triggers"][0].clone();
    timer["source"] = json!({"kind": "once", "at_ms": 0});
    timer["input"]["blocks"] = json!([{"kind": "text", "text": "startup"}]);
    cfg["triggers"].as_array_mut().unwrap().push(timer);
    let cfg = temp("startup.json", &serde_json::to_vec(&cfg).unwrap());
    for direct in [false, true] {
        let mut args = vec![
            "audio-request",
            "--config",
            cfg.0.to_str().unwrap(),
            "--wav",
            wav.0.to_str().unwrap(),
            "--trigger",
            "T1",
            "--channel",
            "speech",
        ];
        if direct {
            args.push("--direct");
        }
        let out = run(&args);
        assert_eq!(out.status.code(), Some(4), "{out:?}");
        let records = rows(&out);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["kind"], "unexpected_requests", "{records:?}");
        assert!(records[0]["requests_emitted"].as_u64().unwrap() > 0);
        assert_eq!(records[0]["chunks_emitted"], 0, "{records:?}");
    }
}

#[test]
fn direct_audio_request_does_not_retry_on_a_peer_after_retirement() {
    let out = shared_requests("T2", "speech", 1, &["--direct"]);
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let records = rows(&out);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["event"], "formal_request");
    assert_eq!(records[1]["event"], "error");
    assert_eq!(records[1]["kind"], "target_unavailable");
    assert_eq!(records[1]["requests_emitted"], 1);
    assert_eq!(records[1]["chunks_emitted"], 1);
}

#[test]
fn direct_audio_request_still_requires_an_exact_named_channel() {
    for (target, channel, flags, kind) in [
        ("T2", "speech", &[][..], "channel_not_exclusive"),
        ("T3", "*", &["--direct"], "channel_not_exclusive"),
        ("T3", "speech", &["--direct"], "trigger_channel_mismatch"),
        ("T2", "other", &["--direct"], "trigger_channel_mismatch"),
    ] {
        let out = shared_requests(target, channel, 2, flags);
        assert_eq!(out.status.code(), Some(4), "{out:?}");
        let records = rows(&out);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["kind"], kind);
        assert_eq!(records[0]["requests_emitted"], 0);
    }
}

#[test]
fn actual_hr_host_audio_request_stages_each_real_pcm16_chunk_and_emits_one_formal_scripted_request()
{
    let samples: Vec<i16> = vec![
        0, 1, -1, 100, -100, 32767, -32768, 1234, -2345, 30000, -30000, 7, -7, 42,
    ];
    let file = riff(&[
        chunk(b"JUNK", &[0x11, 0x22, 0x33]),
        chunk(b"fmt ", &pcm_fmt(1, 2, 44_100, 16)),
        chunk(b"data", &pcm_bytes(&samples)),
        chunk(b"LIST", &[1, 2, 3, 4, 5]),
    ]);
    let wav = temp("classic-pcm16.wav", &file);
    let cfg = temp(
        "offline.json",
        &config(
            "wav-in",
            &["fire", "renew", "commit", "inference", "hid", "view"],
        ),
    );
    let out = run(&[
        "audio-request",
        "--config",
        cfg.0.to_str().unwrap(),
        "--wav",
        wav.0.to_str().unwrap(),
        "--trigger",
        "T1",
        "--channel",
        "wav-in",
        "--feed",
        "1",
        "--max-chunk-bytes",
        "8",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {} stdout: {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 5);
    let shapes = [(0usize, 0usize, 4usize), (1, 2, 4), (2, 4, 4), (3, 6, 2)];
    let mut previous_captured = 0u64;
    let mut previous_delivered = 0u64;
    for (index, first_frame, count) in shapes {
        let r = &records[index];
        let pcm = pcm_bytes(&samples[first_frame * 2..first_frame * 2 + count]);
        let canonical = canonical_wav(44_100, 2, &pcm);
        let url = format!("{AUDIO_WAV_DATA_URL_PREFIX}{}", STANDARD.encode(&canonical));
        assert_eq!(r["schema"], SCHEMA);
        assert_eq!(r["event"], "formal_request");
        assert_eq!(r["mode"], "offline_operator_one_shot");
        assert_eq!(r["offline_scripted"], true);
        assert_eq!(r["diagnostic_only"], false);
        assert_eq!(r["target_trigger"], "T1");
        assert_eq!(r["channel"], "wav-in");
        assert_eq!(r["feed"], 1);
        assert_eq!(r["chunk_index"], index as u64);
        assert_eq!(r["first_frame"], first_frame as u64);
        assert_eq!(r["frames"], (count / 2) as u64);
        assert_eq!(r["sample_rate"], 44_100);
        assert_eq!(r["channels"], 2);
        assert_eq!(r["request_index"], index as u64);
        assert_eq!(r["requests_so_far"], index as u64 + 1);
        assert_eq!(r["provider"], "offline-audio");
        assert_eq!(r["model"], "scripted-audio");
        assert_eq!(r["audio_input_count"], 1);
        assert_eq!(r["request_audio_url_bytes"], url.len() as u64);
        assert_eq!(r["request_audio_url_sha256"], digest(url.as_bytes()));
        assert_eq!(r["canonical_wav_bytes"], canonical.len() as u64);
        assert_eq!(r["canonical_wav_sha256"], digest(&canonical));
        assert_eq!(r["pcm_s16le_bytes"], pcm.len() as u64);
        assert_eq!(r["pcm_s16le_sha256"], digest(&pcm));
        let captured = r["captured_us"].as_u64().unwrap();
        let delivered = r["delivered_at_us"].as_u64().unwrap();
        assert!(captured > 0 && delivered >= captured);
        assert!(captured >= previous_captured && captured >= previous_delivered);
        previous_captured = captured;
        previous_delivered = delivered;
    }
    let s = &records[4];
    assert_eq!(s["schema"], SCHEMA);
    assert_eq!(s["event"], "summary");
    assert_eq!(s["mode"], "offline_operator_one_shot");
    assert_eq!(s["diagnostic_only"], false);
    assert_eq!(s["offline_scripted"], true);
    assert_eq!(s["status"], "ok");
    assert_eq!(s["end"], "eof");
    assert_eq!(s["target_trigger"], "T1");
    assert_eq!(s["channel"], "wav-in");
    assert_eq!(s["feed"], 1);
    assert_eq!(s["chunks"], 4);
    assert_eq!(s["requests"], 4);
    assert_eq!(s["host_model_requests"], 4);
    assert_eq!(s["host_model_rounds"], 4);
    assert_eq!(s["frames"], 7);
    assert_eq!(s["total_frames"], 7);
    assert_eq!(s["sample_rate"], 44_100);
    assert_eq!(s["channels"], 2);
    assert_eq!(s["chunk_bytes_bound"], 8);
    assert_eq!(s["max_frames_per_chunk"], 2);
    assert_eq!(s["file_bytes"], file.len() as u64);
    assert_eq!(s["data_bytes"], 28);
    assert_eq!(s["bytes_read"], 88);
    assert!(88 < file.len() as u64);
    assert_eq!(s["pcm_s16le_bytes_total"], 28);
    assert_eq!(s["canonical_wav_bytes_total"], 3 * 52 + 48);
    assert_eq!(s["audio_history_or_transcript"], false);
    assert!(
        s["captured_us_semantics"]
            .as_str()
            .unwrap()
            .contains("not microphone/hardware capture")
    );
    assert!(
        s["transport"]
            .as_str()
            .unwrap()
            .contains("ScriptedTransport")
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("data:audio/wav"));
    assert!(!text.contains("base64,"));
    assert!(text.len() < 8000);
}

#[test]
fn actual_hr_host_audio_request_formally_delivers_extensible_pcm12_and_float32_stream_chunks() {
    let cfg = temp(
        "formats.json",
        &config(
            "wav-formats",
            &["fire", "renew", "commit", "inference", "hid", "view"],
        ),
    );
    let raw12: Vec<u32> = vec![
        0x0000, 0x1000, 0x7ff0, 0x8000, 0xfff0, 0x1230, 0x0000, 0xabc0, 0x8000, 0x7ff0,
    ];
    let ext_samples: Vec<i16> = raw12.iter().map(|v| *v as u16 as i16).collect();
    let ext_data: Vec<u8> = raw12
        .iter()
        .flat_map(|v| (*v as u16).to_le_bytes())
        .collect();
    let ext_file = riff(&[
        chunk(b"JUNK", &[9, 8, 7]),
        chunk(b"fmt ", &ext_pcm12_fmt(2, 48_000)),
        chunk(b"data", &ext_data),
        chunk(b"LIST", &[0xaa]),
    ]);
    let float_samples = [0.0f32, 0.25, -0.25, 1.0, -1.0];
    let float_expected = [0i16, 8192, -8192, 32767, -32768];
    let float_data: Vec<u8> = float_samples.iter().flat_map(|v| v.to_le_bytes()).collect();
    let float_file = riff(&[
        chunk(b"fmt ", &pcm_fmt(3, 1, 16_000, 32)),
        chunk(b"data", &float_data),
    ]);
    let cases = [
        (
            "extensible-pcm12",
            ext_file,
            ext_samples,
            48_000u32,
            2u16,
            vec![(0usize, 4usize), (4, 4), (8, 2)],
        ),
        (
            "classic-float32",
            float_file,
            float_expected.to_vec(),
            16_000,
            1,
            vec![(0, 2), (2, 2), (4, 1)],
        ),
    ];
    for (name, file, expected, rate, channels, slices) in cases {
        let wav = temp(&format!("{name}.wav"), &file);
        let out = run(&[
            "audio-request",
            "--config",
            cfg.0.to_str().unwrap(),
            "--wav",
            wav.0.to_str().unwrap(),
            "--trigger",
            "T1",
            "--channel",
            "wav-formats",
            "--feed",
            "1",
            "--max-chunk-bytes",
            "8",
        ]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{name} stderr: {} stdout: {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(out.stderr.is_empty());
        let records = rows(&out);
        assert_eq!(records.len(), 4);
        let mut first_frame = 0usize;
        for (index, (offset, count)) in slices.iter().enumerate() {
            let r = &records[index];
            let pcm = pcm_bytes(&expected[*offset..*offset + *count]);
            let canonical = canonical_wav(rate, channels, &pcm);
            let url = format!("{AUDIO_WAV_DATA_URL_PREFIX}{}", STANDARD.encode(&canonical));
            assert_eq!(r["event"], "formal_request", "{name}");
            assert_eq!(r["diagnostic_only"], false);
            assert_eq!(r["offline_scripted"], true);
            assert_eq!(r["target_trigger"], "T1");
            assert_eq!(r["channel"], "wav-formats");
            assert_eq!(r["chunk_index"], index as u64);
            assert_eq!(r["first_frame"], first_frame as u64);
            assert_eq!(r["frames"], (*count / channels as usize) as u64);
            assert_eq!(r["sample_rate"], rate);
            assert_eq!(r["channels"], channels);
            assert_eq!(r["request_index"], index as u64);
            assert_eq!(r["requests_so_far"], index as u64 + 1);
            assert_eq!(r["audio_input_count"], 1);
            assert_eq!(r["provider"], "offline-audio");
            assert_eq!(r["model"], "scripted-audio");
            assert_eq!(r["request_audio_url_bytes"], url.len() as u64);
            assert_eq!(r["request_audio_url_sha256"], digest(url.as_bytes()));
            assert_eq!(r["canonical_wav_bytes"], canonical.len() as u64);
            assert_eq!(r["canonical_wav_sha256"], digest(&canonical));
            assert_eq!(r["pcm_s16le_bytes"], pcm.len() as u64);
            assert_eq!(r["pcm_s16le_sha256"], digest(&pcm));
            first_frame += *count / channels as usize;
        }
        let s = &records[3];
        assert_eq!(s["event"], "summary");
        assert_eq!(s["status"], "ok");
        assert_eq!(s["end"], "eof");
        assert_eq!(s["chunks"], 3);
        assert_eq!(s["requests"], 3);
        assert_eq!(s["host_model_requests"], 3);
        assert_eq!(s["host_model_rounds"], 3);
        assert_eq!(s["frames"], 5);
        assert_eq!(s["total_frames"], 5);
        assert_eq!(
            s["bytes_read"],
            if name == "extensible-pcm12" {
                file.len() as u64 - 6
            } else {
                file.len() as u64
            }
        );
        assert_eq!(s["pcm_s16le_bytes_total"], expected.len() as u64 * 2);
        assert!(s["canonical_wav_bytes_total"].as_u64().unwrap() >= expected.len() as u64 * 2);
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(!text.contains("data:audio/wav"));
        assert!(!text.contains("base64,"));
    }
}

#[test]
fn actual_hr_host_audio_request_stops_at_configured_max_fires_without_fabricating_remaining_requests()
 {
    let samples: Vec<i16> = vec![
        0, 1, -1, 100, -100, 32767, -32768, 1234, -2345, 30000, -30000, 7, -7, 42,
    ];
    let file = riff(&[
        chunk(b"fmt ", &pcm_fmt(1, 2, 44_100, 16)),
        chunk(b"data", &pcm_bytes(&samples)),
    ]);
    let wav = temp("quota.wav", &file);
    let cfg = temp(
        "one-fire.json",
        &config_limits(
            "wav-in",
            &["fire", "renew", "commit", "inference", "hid", "view"],
            1,
        ),
    );
    let out = run(&[
        "audio-request",
        "--config",
        cfg.0.to_str().unwrap(),
        "--wav",
        wav.0.to_str().unwrap(),
        "--trigger",
        "T1",
        "--channel",
        "wav-in",
        "--feed",
        "1",
        "--max-chunk-bytes",
        "8",
    ]);
    assert_eq!(
        out.status.code(),
        Some(4),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let records: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records.len(),
        2,
        "exactly one real request record then a typed refusal, no summary for remaining chunks"
    );
    assert_eq!(records[0]["event"], "formal_request");
    assert_eq!(records[0]["chunk_index"], 0);
    assert_eq!(records[0]["request_index"], 0);
    assert_eq!(records[0]["requests_so_far"], 1);
    let err = &records[1];
    assert_eq!(err["event"], "error");
    assert_eq!(err["kind"], "target_unavailable");
    assert_eq!(err["chunks_emitted"], 1);
    assert_eq!(err["requests_emitted"], 1);
    assert_eq!(err["diagnostic_only"], false);
    assert!(
        err["typed"]
            .as_str()
            .unwrap()
            .contains("no longer live/stageable")
    );
    assert!(
        err["typed"]
            .as_str()
            .unwrap()
            .contains("no request fabricated")
    );
    assert!(!text.contains("\"event\":\"summary\""));
    assert_eq!(
        records
            .iter()
            .filter(|r| r["event"] == "formal_request")
            .count(),
        1
    );
    let pcm = pcm_bytes(&samples[..4]);
    let canonical = canonical_wav(44_100, 2, &pcm);
    let url = format!("{AUDIO_WAV_DATA_URL_PREFIX}{}", STANDARD.encode(&canonical));
    assert_eq!(records[0]["canonical_wav_sha256"], digest(&canonical));
    assert_eq!(
        records[0]["request_audio_url_sha256"],
        digest(url.as_bytes())
    );
}

#[test]
fn actual_hr_host_audio_request_refuses_missing_fire_right_nonzero_without_request_or_fake_success()
{
    let file = riff(&[
        chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 8)),
        chunk(b"data", &[128, 128]),
    ]);
    let wav = temp("rights.wav", &file);
    let cfg = temp(
        "no-fire.json",
        &config("wav-in", &["renew", "commit", "inference", "hid", "view"]),
    );
    let out = run(&[
        "audio-request",
        "--config",
        cfg.0.to_str().unwrap(),
        "--wav",
        wav.0.to_str().unwrap(),
        "--trigger",
        "T1",
        "--channel",
        "wav-in",
        "--feed",
        "1",
    ]);
    let text = String::from_utf8_lossy(&out.stdout);
    let records: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(out.status.code(), Some(4));
    let last = records.last().expect("typed error JSON line");
    assert_eq!(last["event"], "error");
    assert_eq!(last["diagnostic_only"], false);
    assert_eq!(last["requests_emitted"], 0);
    assert_eq!(last["chunks_emitted"], 0);
    assert!(
        text.lines().all(|line| {
            let v: Value = serde_json::from_str(line).unwrap();
            v["event"] != "formal_request" && v["event"] != "summary"
        }),
        "no formal_request/summary may be fabricated: {text}"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("hr-host: audio-request:"));
    assert_eq!(
        last["kind"], "config_invalid",
        "real config validation refuses no-fire before Host startup"
    );
    assert!(last["typed"].as_str().unwrap().contains("needs `fire`"));
}

#[test]
fn audio_request_usage_errors_exit_two_without_host_or_json() {
    let usage = "usage: hr-host audio-request --config <host.json> --wav <local.wav> --trigger <T#> --channel <channel> [--feed N] [--max-chunk-bytes N] [--direct]";
    let base = [
        "--config",
        "missing.json",
        "--wav",
        "missing.wav",
        "--trigger",
        "T1",
        "--channel",
        "wav-in",
    ];
    let check = |args: &[&str], needle: &str| {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(
            out.stdout.is_empty(),
            "usage error must not emit JSON stdout: {args:?}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(needle),
            "{args:?}: missing {needle}: {stderr}"
        );
        assert!(stderr.contains(usage), "{args:?}: missing usage: {stderr}");
        assert!(
            !stderr.contains("cannot read host config"),
            "{args:?} reached config I/O: {stderr}"
        );
    };
    for help in ["--help", "-h"] {
        let out = run(&["audio-request", help]);
        assert_eq!(out.status.code(), Some(0), "{help}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), usage);
        assert!(out.stderr.is_empty(), "{help}");
    }
    check(&["audio-request"], "--channel is required");
    check(
        &[
            "audio-request",
            "--wav",
            "x.wav",
            "--trigger",
            "T1",
            "--channel",
            "c",
        ],
        "--config is required",
    );
    check(
        &[
            "audio-request",
            "--config",
            "x.json",
            "--trigger",
            "T1",
            "--channel",
            "c",
        ],
        "--wav is required",
    );
    check(
        &[
            "audio-request",
            "--config",
            "x.json",
            "--wav",
            "x.wav",
            "--channel",
            "c",
        ],
        "--trigger is required",
    );
    check(
        &[
            "audio-request",
            "--config",
            "x.json",
            "--wav",
            "x.wav",
            "--trigger",
            "T1",
            "--channel",
            "",
        ],
        "--channel must name a nonempty configured external channel",
    );
    check(
        &["audio-request", "--bogus"],
        "unknown audio-request argument `--bogus`",
    );
    check(&["audio-request", "--config"], "--config needs a value");
    check(
        &["audio-request", "--direct", "--direct"],
        "--direct may be given once",
    );
    check(
        &["audio-request", "--direct", "true"],
        "unknown audio-request argument `true`",
    );
    for (flag, value) in [
        ("--config", "x.json"),
        ("--wav", "x.wav"),
        ("--trigger", "T1"),
        ("--channel", "c"),
    ] {
        let mut args = vec!["audio-request"];
        args.extend_from_slice(&base);
        args.extend_from_slice(&[flag, value]);
        check(&args, &format!("{flag} may be given once"));
    }
    for (flag, value, needle) in [
        ("--feed", "abc", "`abc` is not an audio block index"),
        ("--max-chunk-bytes", "nope", "`nope` is not a byte count"),
    ] {
        let mut args = vec!["audio-request"];
        args.extend_from_slice(&base);
        args.extend_from_slice(&[flag, value]);
        check(&args, needle);
    }
    check(
        &[
            "audio-request",
            "--config",
            "x.json",
            "--wav",
            "x.wav",
            "--trigger",
            "T1",
            "--channel",
            "c",
            "--feed",
        ],
        "--feed needs a value",
    );
}

#[test]
fn audio_request_refuses_documented_offline_config_and_target_edges_before_any_request() {
    check_offline_edges(false);
    check_offline_edges(true);
}

fn check_offline_edges(direct: bool) {
    let rights = ["fire", "renew", "commit", "inference", "hid", "view"];
    let base: Value = serde_json::from_slice(&config("wav-in", &rights)).unwrap();
    let wav = temp(
        "edge.wav",
        &riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 16)),
            chunk(b"data", &pcm_bytes(&[1, -2, 3, -4])),
        ]),
    );
    let ok_cfg = temp("edge-ok.json", &config("wav-in", &rights));
    let ok_cfg_text = ok_cfg.0.to_string_lossy().into_owned();
    let wav_text = wav.0.to_string_lossy().into_owned();
    let invoke = |cfg: &str, wav: &str, trigger: &str, channel: &str, feed: &str| {
        let mut args = vec![
            "audio-request",
            "--config",
            cfg,
            "--wav",
            wav,
            "--trigger",
            trigger,
            "--channel",
            channel,
            "--feed",
            feed,
        ];
        if direct {
            args.push("--direct");
        }
        run(&args)
    };
    let assert_error = |out: &Output, kind: &str, needle: &str| {
        assert_eq!(
            out.status.code(),
            Some(4),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let records = rows(out);
        assert_eq!(records.len(), 1, "one typed error line: {records:?}");
        let error = &records[0];
        assert_eq!(error["schema"], SCHEMA);
        assert_eq!(error["event"], "error");
        assert_eq!(error["mode"], "offline_operator_one_shot");
        assert_eq!(error["offline_scripted"], true);
        assert_eq!(error["diagnostic_only"], false);
        assert_eq!(error["kind"], kind, "{error}");
        assert_eq!(error["chunks_emitted"], 0);
        assert_eq!(error["requests_emitted"], 0);
        let typed = error["typed"].as_str().unwrap();
        assert!(typed.len() <= 384 + "...(truncated)".len());
        assert!(
            needle.is_empty() || typed.contains(needle),
            "missing {needle:?}: {error}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("hr-host: audio-request:"));
        assert!(!stderr.contains("data:audio/wav"));
    };
    let mutate = |name: &str, change: &dyn Fn(&mut Value)| -> Temp {
        let mut value = base.clone();
        change(&mut value);
        temp(name, &serde_json::to_vec(&value).unwrap())
    };
    let check_config = |name: &str, change: &dyn Fn(&mut Value), kind: &str, needle: &str| {
        let cfg = mutate(name, change);
        let out = invoke(cfg.0.to_str().unwrap(), &wav_text, "T1", "wav-in", "1");
        assert_error(&out, kind, needle);
    };
    check_config(
        "edge-clock.json",
        &|value| value["clock"]["start_us"] = json!(1),
        "unsupported_config",
        "clock.start_us=0",
    );
    let (archive_error, reason) = if cfg!(feature = "sqlite") {
        ("unsupported_config", "archive mode ephemeral")
    } else {
        ("config_invalid", "no SQL archive support")
    };
    check_config(
        "edge-archive.json",
        &|value| value["archive"] = json!({"mode": "durable", "path": "offline-audio-edge.sqlite"}),
        archive_error,
        reason,
    );
    check_config(
        "edge-checkpoint.json",
        &|value| {
            value["checkpoint"] = json!({"mode": "durable", "path": "offline-audio-edge.ckpt"})
        },
        "config_invalid",
        "requires archive.path with durable archive mode",
    );
    check_config(
        "edge-managed.json",
        &|value| {
            value["programs"]["managed"] = json!({
                "submissions": [{
                    "source": "offline-audio-managed.rs",
                    "language": "rust",
                    "trust": "trusted"
                }]
            })
        },
        "unsupported_config",
        "managed Programs are refused",
    );
    check_config(
        "edge-voice.json",
        &|value| value["voice"]["enabled"] = json!(true),
        "unsupported_config",
        "voice control plane must be disabled",
    );
    let out = invoke(&ok_cfg_text, &wav_text, "T9", "wav-in", "1");
    assert_error(&out, "trigger_not_configured", "no planned Trigger");
    let out = invoke(&ok_cfg_text, &wav_text, "T1", "other", "1");
    assert_error(&out, "trigger_channel_mismatch", "not requested `other`");
    for feed in ["0", "2"] {
        let out = invoke(&ok_cfg_text, &wav_text, "T1", "wav-in", feed);
        assert_error(&out, "feed_not_configured_audio", "--feed");
    }
    let missing = std::env::temp_dir().join(format!(
        "hr-phase125-missing-wav-{}-{}.wav",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let missing_text = missing.to_string_lossy().into_owned();
    let out = invoke(&ok_cfg_text, &missing_text, "T1", "wav-in", "1");
    assert_error(&out, "audio_io", "cannot inspect local WAVE metadata");
    let bad_wav = temp("edge-bad.wav", b"RIFF-not-a-wave");
    let out = invoke(
        &ok_cfg_text,
        bad_wav.0.to_str().unwrap(),
        "T1",
        "wav-in",
        "1",
    );
    assert_error(&out, "audio_input", "");
    let long_samples: Vec<i16> = (0..200).collect();
    let long_wav = temp(
        "edge-long.wav",
        &riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 16)),
            chunk(b"data", &pcm_bytes(&long_samples)),
        ]),
    );
    let mut args = vec![
        "audio-request",
        "--config",
        &ok_cfg_text,
        "--wav",
        long_wav.0.to_str().unwrap(),
        "--trigger",
        "T1",
        "--channel",
        "wav-in",
        "--feed",
        "1",
        "--max-chunk-bytes",
        "4",
    ];
    if direct {
        args.push("--direct");
    }
    assert_error(&run(&args), "request_limit", "RequestLimit");
}

#[test]
fn actual_hr_host_audio_request_surfaces_rpm_admission_refusal_on_the_next_chunk() {
    check_rpm(false);
    check_rpm(true);
}

fn check_rpm(direct: bool) {
    let samples: Vec<i16> = vec![
        0, 1, -1, 100, -100, 32767, -32768, 1234, -2345, 30000, -30000, 7, -7, 42,
    ];
    let file = riff(&[
        chunk(b"fmt ", &pcm_fmt(1, 2, 44_100, 16)),
        chunk(b"data", &pcm_bytes(&samples)),
    ]);
    let wav = temp("rpm-admission.wav", &file);
    let rights = ["fire", "renew", "commit", "inference", "hid", "view"];
    let mut cfg_value: Value =
        serde_json::from_slice(&config_limits("wav-in", &rights, 10)).unwrap();
    cfg_value["concurrency"]["admission"] = json!({
        "base_rpm": 1,
        "hard_rpm": 1,
        "voice_rpm": 0,
        "concurrency": 4,
        "voice_slots": 0,
    });
    let cfg = temp(
        "rpm-admission.json",
        &serde_json::to_vec(&cfg_value).unwrap(),
    );
    let mut args = vec![
        "audio-request",
        "--config",
        cfg.0.to_str().unwrap(),
        "--wav",
        wav.0.to_str().unwrap(),
        "--trigger",
        "T1",
        "--channel",
        "wav-in",
        "--feed",
        "1",
        "--max-chunk-bytes",
        "8",
    ];
    if direct {
        args.push("--direct");
    }
    let out = run(&args);
    assert_eq!(
        out.status.code(),
        Some(4),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let records: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records.len(),
        2,
        "one real request then the RPM admission refusal, no summary"
    );
    assert_eq!(records[0]["event"], "formal_request");
    assert_eq!(records[0]["chunk_index"], 0);
    assert_eq!(records[0]["request_index"], 0);
    assert_eq!(records[0]["requests_so_far"], 1);
    let err = &records[1];
    assert_eq!(err["event"], "error");
    assert_eq!(err["kind"], "delivery_refused");
    assert_eq!(err["chunks_emitted"], 1);
    assert_eq!(err["requests_emitted"], 1);
    assert_eq!(err["diagnostic_only"], false);
    let typed = err["typed"].as_str().unwrap();
    let expected = if direct {
        "direct delivery to T1 refused"
    } else {
        "Host::deliver started 0 turns"
    };
    assert!(typed.contains(expected), "{err}");
    assert!(typed.contains("per-minute quota spent"), "{err}");
    assert!(!text.contains("\"event\":\"summary\""));
    assert!(!text.contains(AUDIO_WAV_DATA_URL_PREFIX));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("hr-host: audio-request:"));
    assert!(!stderr.contains(AUDIO_WAV_DATA_URL_PREFIX));
    assert_eq!(
        records
            .iter()
            .filter(|r| r["event"] == "formal_request")
            .count(),
        1
    );
}

#[test]
fn actual_hr_host_audio_request_surfaces_token_budget_refusal_without_fabricating_a_request() {
    check_token_budget(false);
    check_token_budget(true);
}

fn check_token_budget(direct: bool) {
    let samples: Vec<i16> = vec![
        0, 1, -1, 100, -100, 32767, -32768, 1234, -2345, 30000, -30000, 7, -7, 42,
    ];
    let file = riff(&[
        chunk(b"fmt ", &pcm_fmt(1, 2, 44_100, 16)),
        chunk(b"data", &pcm_bytes(&samples)),
    ]);
    let wav = temp("token-budget.wav", &file);
    let rights = ["fire", "renew", "commit", "inference", "hid", "view"];
    let mut cfg_value: Value =
        serde_json::from_slice(&config_limits("wav-in", &rights, 10)).unwrap();
    cfg_value["budget"] = json!({
        "model": {
            "name": "tiny-audio-cli-budget",
            "context": 8,
            "max_output": 4,
            "default_output": 4,
        }
    });
    let cfg = temp(
        "token-budget.json",
        &serde_json::to_vec(&cfg_value).unwrap(),
    );
    let mut args = vec![
        "audio-request",
        "--config",
        cfg.0.to_str().unwrap(),
        "--wav",
        wav.0.to_str().unwrap(),
        "--trigger",
        "T1",
        "--channel",
        "wav-in",
        "--feed",
        "1",
        "--max-chunk-bytes",
        "8",
    ];
    if direct {
        args.push("--direct");
    }
    let out = run(&args);
    assert_eq!(
        out.status.code(),
        Some(4),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let records: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records.len(),
        1,
        "a token budget refusal emits one typed error, no formal request and no summary"
    );
    let err = &records[0];
    assert_eq!(err["event"], "error");
    assert_eq!(err["kind"], "request_not_emitted");
    assert_eq!(err["chunks_emitted"], 0);
    assert_eq!(err["requests_emitted"], 0);
    assert_eq!(err["diagnostic_only"], false);
    let typed = err["typed"].as_str().unwrap();
    assert!(
        typed.contains("round ended without a transport dispatch"),
        "{err}"
    );
    assert!(typed.contains("OverBudget"), "{err}");
    assert!(!text.contains("\"event\":\"formal_request\""));
    assert!(!text.contains("\"event\":\"summary\""));
    assert!(!text.contains(AUDIO_WAV_DATA_URL_PREFIX));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("hr-host: audio-request:"));
    assert!(stderr.contains("OverBudget"));
    assert!(!stderr.contains(AUDIO_WAV_DATA_URL_PREFIX));
}

/// The offline audio bridge accepts the documented maximum of 64 real chunks
/// and refuses a 65th planned chunk before any Host request is fabricated.
#[test]
fn audio_request_allows_exactly_64_chunks_and_rejects_65_before_any_request() {
    let rights = ["fire", "renew", "commit", "inference", "hid", "view"];
    let cfg = temp("chunk-cap.json", &config("wav-in", &rights));
    let cfg_text = cfg.0.to_str().unwrap();

    let samples64: Vec<i16> = (0..64).collect();
    let wav64 = temp(
        "64-chunks.wav",
        &riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 16)),
            chunk(b"data", &pcm_bytes(&samples64)),
        ]),
    );
    let out = run(&[
        "audio-request",
        "--config",
        cfg_text,
        "--wav",
        wav64.0.to_str().unwrap(),
        "--trigger",
        "T1",
        "--channel",
        "wav-in",
        "--feed",
        "1",
        "--max-chunk-bytes",
        "2",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(
        records.len(),
        65,
        "64 formal requests plus one success summary"
    );
    for (index, record) in records[..64].iter().enumerate() {
        assert_eq!(record["event"], "formal_request", "row {index}");
        assert_eq!(record["chunk_index"], index as u64);
        assert_eq!(record["first_frame"], index as u64);
        assert_eq!(record["frames"], 1);
        assert_eq!(record["request_index"], index as u64);
        assert_eq!(record["requests_so_far"], (index + 1) as u64);
    }
    let summary = &records[64];
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["status"], "ok");
    assert_eq!(summary["chunks"], 64);
    assert_eq!(summary["requests"], 64);
    assert_eq!(summary["host_model_requests"], 64);
    assert_eq!(summary["host_model_rounds"], 64);
    assert_eq!(summary["max_chunks"], 64);
    assert_eq!(summary["frames"], 64);
    assert_eq!(summary["total_frames"], 64);
    assert_eq!(summary["chunk_bytes_bound"], 2);
    assert_eq!(summary["max_frames_per_chunk"], 1);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains(AUDIO_WAV_DATA_URL_PREFIX));
    assert!(!text.contains("base64,"));

    let samples65: Vec<i16> = (0..65).collect();
    let wav65 = temp(
        "65-chunks.wav",
        &riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 16)),
            chunk(b"data", &pcm_bytes(&samples65)),
        ]),
    );
    let out = run(&[
        "audio-request",
        "--config",
        cfg_text,
        "--wav",
        wav65.0.to_str().unwrap(),
        "--trigger",
        "T1",
        "--channel",
        "wav-in",
        "--feed",
        "1",
        "--max-chunk-bytes",
        "2",
    ]);
    assert_eq!(
        out.status.code(),
        Some(4),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let records = rows(&out);
    assert_eq!(records.len(), 1, "one typed preflight error, zero requests");
    let error = &records[0];
    assert_eq!(error["schema"], SCHEMA);
    assert_eq!(error["event"], "error");
    assert_eq!(error["kind"], "request_limit");
    assert_eq!(error["chunks_emitted"], 0);
    assert_eq!(error["requests_emitted"], 0);
    let typed = error["typed"].as_str().unwrap();
    assert!(
        typed.contains("RequestLimit { planned_chunks: 65, limit: 64, max_chunk_bytes: 2 }"),
        "{typed}"
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("\"event\":\"formal_request\""));
    assert!(!text.contains("\"event\":\"summary\""));
    assert!(!text.contains(AUDIO_WAV_DATA_URL_PREFIX));
    assert!(String::from_utf8_lossy(&out.stderr).contains("hr-host: audio-request:"));
}

/// The CLI chunk bound follows the documented default 16384, inclusive
/// 1..=65536 range and frame-alignment minimum before Host startup.
#[test]
fn audio_request_chunk_bound_defaults_and_rejects_out_of_range_or_below_frame_bounds() {
    let rights = ["fire", "renew", "commit", "inference", "hid", "view"];
    let cfg = temp("chunk-bounds.json", &config("wav-in", &rights));
    let cfg_text = cfg.0.to_str().unwrap();
    let samples: Vec<i16> = (0..4).collect();
    let wav = temp(
        "chunk-bounds.wav",
        &riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 16)),
            chunk(b"data", &pcm_bytes(&samples)),
        ]),
    );
    let wav_text = wav.0.to_str().unwrap();
    let invoke = |bound: Option<&str>| {
        let mut args = vec![
            "audio-request",
            "--config",
            cfg_text,
            "--wav",
            wav_text,
            "--trigger",
            "T1",
            "--channel",
            "wav-in",
            "--feed",
            "1",
        ];
        if let Some(bound) = bound {
            args.extend_from_slice(&["--max-chunk-bytes", bound]);
        }
        run(&args)
    };

    // Omitting the flag uses the documented 16384-byte default.
    let out = invoke(None);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    let records = rows(&out);
    assert_eq!(records.len(), 2);
    let summary = &records[1];
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["chunks"], 1);
    assert_eq!(summary["requests"], 1);
    assert_eq!(summary["frames"], 4);
    assert_eq!(summary["chunk_bytes_bound"], 16_384);
    assert_eq!(summary["max_frames_per_chunk"], 8_192);

    // The inclusive upper bound is accepted.
    let out = invoke(Some("65536"));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let records = rows(&out);
    assert_eq!(records.len(), 2);
    let summary = &records[1];
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["chunk_bytes_bound"], 65_536);
    assert_eq!(summary["max_frames_per_chunk"], 32_768);

    for (bound, expected) in [
        ("0", "InvalidChunkBytes { requested: 0, max: 65536 }"),
        (
            "65537",
            "InvalidChunkBytes { requested: 65537, max: 65536 }",
        ),
        ("1", "ChunkBoundBelowFrame { requested: 1, frame_bytes: 2 }"),
    ] {
        let out = invoke(Some(bound));
        assert_eq!(
            out.status.code(),
            Some(4),
            "bound {bound}: stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let records = rows(&out);
        assert_eq!(records.len(), 1, "bound {bound}");
        let error = &records[0];
        assert_eq!(error["event"], "error");
        assert_eq!(error["kind"], "audio_input");
        assert_eq!(error["chunks_emitted"], 0);
        assert_eq!(error["requests_emitted"], 0);
        assert!(
            error["typed"].as_str().unwrap().contains(expected),
            "bound {bound}: {error}"
        );
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(!text.contains("\"event\":\"formal_request\""));
        assert!(!text.contains("\"event\":\"summary\""));
    }
}
