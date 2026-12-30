//! Real-process tests for `hr-host audio-request`: explicit offline one-shot local
//! WAVE -> ordinary Host stage/deliver -> actual in-process recording transport request.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hyperreactor_kernel::{
    checkpoint::hex_bytes,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, Effort, ExternalSpec, Protocol, RenewMode, SourceKind,
            TargetKind, ToolSearch,
        },
    },
    host::config::{HostConfig, ModelConfig, ScriptModelConfig},
    media::audio::{AUDIO_WAV_DATA_URL_PREFIX, KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE},
    native::sha256,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};
const SCHEMA: &str = "hyperreactor.kernel.audio-file-formal-request/1";
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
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
fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(id);
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    if payload.len() & 1 == 1 {
        v.push(0);
    }
    v
}
fn riff(parts: &[Vec<u8>]) -> Vec<u8> {
    let body: usize = parts.iter().map(Vec::len).sum();
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&((4 + body) as u32).to_le_bytes());
    v.extend_from_slice(b"WAVE");
    for p in parts {
        v.extend_from_slice(p);
    }
    v
}
fn pcm_fmt(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
    let align = channels * bits / 8;
    let mut f = Vec::new();
    f.extend_from_slice(&tag.to_le_bytes());
    f.extend_from_slice(&channels.to_le_bytes());
    f.extend_from_slice(&rate.to_le_bytes());
    f.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
    f.extend_from_slice(&align.to_le_bytes());
    f.extend_from_slice(&bits.to_le_bytes());
    f
}
fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}
fn canonical_wav(rate: u32, channels: u16, pcm: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&channels.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    v.extend_from_slice(&(channels * 2).to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    v.extend_from_slice(pcm);
    v
}
fn digest(bytes: &[u8]) -> String {
    hex_bytes(&sha256(bytes))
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

fn ext_pcm12_fmt(channels: u16, rate: u32) -> Vec<u8> {
    let mut f = pcm_fmt(WAVE_FORMAT_EXTENSIBLE, channels, rate, 16);
    f.extend_from_slice(&22u16.to_le_bytes());
    f.extend_from_slice(&12u16.to_le_bytes());
    f.extend_from_slice(&0u32.to_le_bytes());
    f.extend_from_slice(&KSDATAFORMAT_SUBTYPE_PCM);
    f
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
