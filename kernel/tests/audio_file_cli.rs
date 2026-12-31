//! Process-level tests for `hr-host audio-file`: they invoke the built binary on
//! real temporary WAVE files and parse its bounded JSONL stdout. No Host/model/network is used.
use serde_json::Value;
use std::fs;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::Ordering;

#[path = "audio_harness/shared.rs"]
mod shared;

use shared::*;

const SCHEMA: &str = "hyperreactor.kernel.audio-file-diagnostic/1";
fn temp(name: &str, bytes: &[u8]) -> Temp {
    let path = std::env::temp_dir().join(format!(
        "hr-phase53-cli-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&path, bytes).unwrap();
    Temp(path)
}
fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hr-host"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}
fn records(out: &Output) -> Vec<Value> {
    assert_eq!(
        out.stderr.len(),
        0,
        "successful diagnostic stderr must be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::str::from_utf8(&out.stdout).unwrap();
    text.lines()
        .map(|line| {
            assert!(line.len() < 512, "each diagnostic record is bounded");
            serde_json::from_str(line).unwrap()
        })
        .collect()
}
fn assert_chunk_record(
    record: &Value,
    index: usize,
    first_frame: usize,
    rate: u32,
    channels: u16,
    samples: &[i16],
) {
    assert_eq!(record["schema"], SCHEMA);
    assert_eq!(record["event"], "chunk");
    assert_eq!(record["diagnostic_only"], true);
    let pcm = pcm_bytes(samples);
    let wav = canonical_wav(rate, channels, &pcm);
    assert_eq!(record["index"], index as u64);
    assert_eq!(record["first_frame"], first_frame as u64);
    assert_eq!(record["frames"], (samples.len() / channels as usize) as u64);
    assert_eq!(record["sample_rate"], rate);
    assert_eq!(record["channels"], channels);
    assert_eq!(
        record["nominal_duration_us"],
        ((samples.len() / channels as usize) as u64 * 1_000_000 / u64::from(rate)) as u64
    );
    assert_eq!(record["pcm_s16le_bytes"], pcm.len() as u64);
    assert_eq!(record["pcm_s16le_sha256"], digest(&pcm));
    assert_eq!(record["canonical_wav_bytes"], wav.len() as u64);
    assert_eq!(record["canonical_wav_sha256"], digest(&wav));
}
fn assert_summary(
    record: &Value,
    chunks: usize,
    frames: u64,
    rate: u32,
    channels: u16,
    bound: u64,
    max_frames: usize,
    file_bytes: u64,
    data_bytes: u64,
    bytes_read: u64,
    samples: &[i16],
) {
    assert_eq!(record["schema"], SCHEMA);
    assert_eq!(record["event"], "summary");
    assert_eq!(record["diagnostic_only"], true);
    assert_eq!(record["status"], "ok");
    assert_eq!(record["end"], "eof");
    assert_eq!(record["chunks"], chunks as u64);
    assert_eq!(record["frames"], frames);
    assert_eq!(record["total_frames"], frames);
    assert_eq!(record["sample_rate"], rate);
    assert_eq!(record["channels"], channels);
    assert_eq!(record["chunk_bytes_bound"], bound);
    assert_eq!(record["max_frames_per_chunk"], max_frames as u64);
    assert_eq!(record["file_bytes"], file_bytes);
    assert_eq!(record["data_bytes"], data_bytes);
    assert_eq!(record["bytes_read"], bytes_read);
    assert_eq!(record["pcm_s16le_bytes_total"], (samples.len() * 2) as u64);
    assert!(
        record["canonical_wav_bytes_total"].as_u64().unwrap()
            >= record["pcm_s16le_bytes_total"].as_u64().unwrap()
    );
}

#[test]
fn audio_file_cli_streams_classic_pcm16_as_bounded_jsonl_records_and_summary() {
    let samples: Vec<i16> = vec![
        0, 1, -1, 100, -100, 32767, -32768, 1234, -2345, 30000, -30000, 7, -7, 42,
    ];
    let file = riff(&[
        chunk(b"JUNK", &[0x11, 0x22, 0x33]),
        chunk(b"fmt ", &pcm_fmt(1, 2, 44_100, 16)),
        chunk(b"data", &pcm_bytes(&samples)),
        chunk(b"LIST", &[1, 2, 3, 4, 5]),
    ]);
    let t = temp("classic-pcm16.wav", &file);
    let out = run(&[
        "audio-file",
        t.0.to_str().unwrap(),
        "--max-chunk-bytes",
        "8",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let rows = records(&out);
    assert_eq!(rows.len(), 5);
    let shapes = [(0usize, 0usize, 4usize), (1, 2, 4), (2, 4, 4), (3, 6, 2)];
    for (index, first_frame, count) in shapes {
        assert_chunk_record(
            &rows[index],
            index,
            first_frame,
            44_100,
            2,
            &samples[first_frame * 2..first_frame * 2 + count],
        );
    }
    assert_summary(
        &rows[4],
        4,
        7,
        44_100,
        2,
        8,
        2,
        file.len() as u64,
        28,
        88,
        &samples,
    );
    assert!(88 < file.len() as u64); // unknown payload/padding bytes were never read by the diagnostic
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("base64"));
    assert!(!text.contains("data:audio"));
    assert!(text.len() < 3000);
}

#[test]
fn audio_file_cli_emits_normalized_chunk_digests_for_extensible_pcm12_and_float32() {
    let raw12: Vec<u32> = vec![
        0x0000, 0x1000, 0x7ff0, 0x8000, 0xfff0, 0x1230, 0x0000, 0xabc0, 0x8000, 0x7ff0,
    ];
    let ext_expected: Vec<i16> = raw12.iter().map(|v| *v as u16 as i16).collect();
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
    let te = temp("extensible-pcm12.wav", &ext_file);
    let out = run(&[
        "audio-file",
        te.0.to_str().unwrap(),
        "--max-chunk-bytes",
        "8",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let rows = records(&out);
    assert_eq!(rows.len(), 4);
    for (index, first_frame, count) in [(0usize, 0usize, 4usize), (1, 2, 4), (2, 4, 2)] {
        assert_chunk_record(
            &rows[index],
            index,
            first_frame,
            48_000,
            2,
            &ext_expected[first_frame * 2..first_frame * 2 + count],
        );
    }
    assert_summary(
        &rows[3],
        3,
        5,
        48_000,
        2,
        8,
        2,
        ext_file.len() as u64,
        ext_data.len() as u64,
        ext_file.len() as u64 - 6,
        &ext_expected,
    ); // unknown odd JUNK/LIST payload+pads (3+1 + 1+1) are never read
    // Classic IEEE float32 mono: the CLI prints digests of the real normalized PCM16, never float raw/base64.
    let f_samples = [0.0f32, 0.25, -0.25, 1.0, -1.0];
    let f_expected = [0i16, 8192, -8192, 32767, -32768];
    let f_data: Vec<u8> = f_samples.iter().flat_map(|v| v.to_le_bytes()).collect();
    let f_file = riff(&[
        chunk(b"fmt ", &pcm_fmt(3, 1, 16_000, 32)),
        chunk(b"data", &f_data),
    ]);
    let tf = temp("float32.wav", &f_file);
    let out = run(&[
        "audio-file",
        tf.0.to_str().unwrap(),
        "--max-chunk-bytes",
        "8",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let rows = records(&out);
    assert_eq!(rows.len(), 4);
    for (index, first, count) in [(0usize, 0usize, 2usize), (1, 2, 2), (2, 4, 1)] {
        assert_chunk_record(
            &rows[index],
            index,
            first,
            16_000,
            1,
            &f_expected[first..first + count],
        );
    }
    assert_summary(
        &rows[3],
        3,
        5,
        16_000,
        1,
        8,
        2,
        f_file.len() as u64,
        f_data.len() as u64,
        f_file.len() as u64,
        &f_expected,
    );
}

#[test]
fn audio_file_cli_errors_are_typed_parseable_nonzero_and_output_is_bounded() {
    // Bad signature: one JSON error line, typed stderr, exit 4.
    let bad = temp("invalid.wav", b"this is not a RIFF WAVE file");
    let out = run(&["audio-file", bad.0.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(4));
    let rows = records_error(&out);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["event"], "error");
    assert_eq!(rows[0]["kind"], "input");
    assert!(rows[0]["typed"].as_str().unwrap().contains("NotRiffWave"));
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("hr-host: audio-file:")
    );
    // Invalid config byte bound is typed nonzero (no Host startup, no network).
    let good = temp(
        "small.wav",
        &riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 8)),
            chunk(b"data", &[128, 128]),
        ]),
    );
    let out = run(&[
        "audio-file",
        good.0.to_str().unwrap(),
        "--max-chunk-bytes",
        "0",
    ]);
    assert_eq!(out.status.code(), Some(4));
    let rows = records_error(&out);
    assert_eq!(rows[0]["kind"], "invalid_chunk_bytes");
    // Raw >16MiB refused from metadata even if sparse.
    let raw_path = std::env::temp_dir().join(format!(
        "hr-phase53-cli-oversize-{}.wav",
        std::process::id()
    ));
    let _ = fs::remove_file(&raw_path);
    let f = fs::File::create(&raw_path).unwrap();
    f.set_len(16 * 1024 * 1024 + 1).unwrap();
    drop(f);
    let out = run(&["audio-file", raw_path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(4));
    let rows = records_error(&out);
    assert_eq!(rows[0]["kind"], "input");
    assert!(rows[0]["typed"].as_str().unwrap().contains("FileTooLarge"));
    let _ = fs::remove_file(&raw_path);
    // Decoded expansion >16MiB rejected before any chunk; stdout stays one error record.
    let big_data = vec![128u8; 16 * 1024 * 1024 / 2 + 1];
    let expanded = riff(&[
        chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 8)),
        chunk(b"data", &big_data),
    ]);
    assert!(expanded.len() < 16 * 1024 * 1024);
    let te = temp("decoded-oversize.wav", &expanded);
    let out = run(&["audio-file", te.0.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(4));
    let rows = records_error(&out);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["kind"], "input");
    assert!(
        rows[0]["typed"]
            .as_str()
            .unwrap()
            .contains("DecodedPcmTooLarge")
    );
    // Output bound: 5000 frames with one-byte chunks would be 5000 records > 4096 hard cap; refused before emitting chunks.
    let many = riff(&[
        chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 8)),
        chunk(b"data", &vec![128u8; 5000]),
    ]);
    let tm = temp("record-limit.wav", &many);
    let out = run(&[
        "audio-file",
        tm.0.to_str().unwrap(),
        "--max-chunk-bytes",
        "1",
    ]);
    assert_eq!(out.status.code(), Some(4));
    let rows = records_error(&out);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["kind"], "output_limit");
    assert_eq!(rows[0]["chunks_emitted"], 0);
    assert!(
        rows[0]["typed"]
            .as_str()
            .unwrap()
            .contains("planned_chunks: 5000")
    );
}
fn records_error(out: &Output) -> Vec<Value> {
    assert_eq!(out.status.code(), Some(4));
    assert!(!out.stderr.is_empty());
    let text = std::str::from_utf8(&out.stdout).unwrap();
    text.lines()
        .map(|line| {
            assert!(line.len() < 512);
            serde_json::from_str(line).unwrap()
        })
        .collect()
}

#[test]
fn legacy_host_cli_help_and_refusals_are_preserved_by_the_additive_subcommand() {
    let help = run(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("hr-host --config <path>"));
    assert!(text.contains("hr-host audio-file <path> [--max-chunk-bytes N]"));
    let none = run(&[]);
    assert_eq!(none.status.code(), Some(2));
    assert!(
        String::from_utf8(none.stderr)
            .unwrap()
            .contains("--config is required")
    );
    assert!(none.stdout.is_empty());
    let bogus = run(&["--bogus"]);
    assert_eq!(bogus.status.code(), Some(2));
    assert!(
        String::from_utf8(bogus.stderr)
            .unwrap()
            .contains("unknown argument")
    );
    let missing = run(&["--config", "hr-phase53-no-such-config.json"]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("cannot read the configuration")
    );
    assert!(missing.stdout.is_empty());
}

#[test]
fn audio_file_cli_reports_midstream_padding_error_after_bounded_prior_records_nonzero() {
    // Extensible stereo valid12: frame0 valid; frame1 first channel raw0x3001 has nonzero low padding.
    let raw: Vec<u16> = vec![0x1000, 0x2000, 0x3001, 0x4000];
    let data: Vec<u8> = raw.iter().flat_map(|v| v.to_le_bytes()).collect();
    let file = riff(&[
        chunk(b"fmt ", &ext_pcm12_fmt(2, 48_000)),
        chunk(b"data", &data),
    ]);
    let t = temp("midstream-padding.wav", &file);
    let out = run(&[
        "audio-file",
        t.0.to_str().unwrap(),
        "--max-chunk-bytes",
        "4",
    ]);
    assert_eq!(out.status.code(), Some(4));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("NonZeroPcmPadding"));
    assert!(
        stderr.contains("raw_bits: 12289") || stderr.contains("0x3001") || stderr.contains("12289")
    );
    let text = std::str::from_utf8(&out.stdout).unwrap();
    let rows: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        rows.len(),
        2,
        "one successful chunk record followed by one bounded typed error record, no summary"
    );
    assert_chunk_record(&rows[0], 0, 0, 48_000, 2, &[4096, 8192]);
    assert_eq!(rows[1]["event"], "error");
    assert_eq!(rows[1]["kind"], "chunk_decode");
    assert_eq!(rows[1]["chunks_emitted"], 1);
    assert_eq!(rows[1]["frames_emitted"], 1);
    let typed = rows[1]["typed"].as_str().unwrap();
    assert!(typed.contains("ChunkDecode"));
    assert!(typed.contains("NonZeroPcmPadding"));
    assert!(typed.contains("sample_index: 2"));
    assert!(typed.contains("raw_bits: 12289"));
    assert!(!text.contains("summary"));
    assert!(text.len() < 1500);
}

#[test]
fn audio_file_cli_rejects_documented_argument_and_chunk_bound_edges() {
    let good = temp(
        "arg-edge.wav",
        &riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 2, 8_000, 16)),
            chunk(b"data", &pcm_bytes(&[1, -2, 3, -4])),
        ]),
    );
    let good_path = good.0.to_str().unwrap();
    let check_usage = |args: &[&str], needle: &str| {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(
            out.stdout.is_empty(),
            "{args:?}: usage error must not emit JSON stdout"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(needle),
            "{args:?}: missing {needle}: {stderr}"
        );
        assert!(
            stderr.contains("usage: hr-host --config <path>")
                && stderr.contains("hr-host audio-file <path> [--max-chunk-bytes N]"),
            "{args:?}: missing usage: {stderr}"
        );
        assert!(
            !stderr.contains("cannot read the configuration"),
            "{args:?} reached config I/O: {stderr}"
        );
    };
    check_usage(&["audio-file"], "audio-file needs a local WAV path");
    check_usage(
        &["audio-file", good_path, "--bogus"],
        "unknown argument `--bogus` for audio-file",
    );
    check_usage(
        &["audio-file", good_path, "--max-chunk-bytes"],
        "--max-chunk-bytes needs a byte count",
    );
    for value in ["abc", "-1"] {
        check_usage(
            &["audio-file", good_path, "--max-chunk-bytes", value],
            &format!("`{value}` is not a byte count"),
        );
    }
    check_usage(
        &[
            "audio-file",
            good_path,
            "--max-chunk-bytes",
            "8192",
            "--max-chunk-bytes",
            "8192",
        ],
        "--max-chunk-bytes may be given only once",
    );
    let check_error = |args: &[&str], kind: &str, needle: &str| {
        let out = run(args);
        let rows = records_error(&out);
        assert_eq!(rows.len(), 1, "{args:?}: {rows:?}");
        assert_eq!(rows[0]["schema"], SCHEMA);
        assert_eq!(rows[0]["event"], "error");
        assert_eq!(rows[0]["diagnostic_only"], true);
        assert_eq!(rows[0]["kind"], kind, "{args:?}: {}", rows[0]);
        assert_eq!(rows[0]["chunks_emitted"], 0);
        assert_eq!(rows[0]["frames_emitted"], 0);
        assert!(
            rows[0]["typed"].as_str().unwrap().contains(needle),
            "{args:?}: {}",
            rows[0]
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("hr-host: audio-file:"));
        assert!(!stderr.contains("data:audio"));
    };
    check_error(
        &["audio-file", good_path, "--max-chunk-bytes", "65537"],
        "invalid_chunk_bytes",
        "InvalidChunkBytes",
    );
    check_error(
        &["audio-file", good_path, "--max-chunk-bytes", "2"],
        "chunk_bound_below_frame",
        "ChunkBoundBelowFrame",
    );
    let large_fmt = temp(
        "large-fmt.wav",
        &riff(&[
            chunk(b"fmt ", &vec![0u8; 4097]),
            chunk(b"data", &pcm_bytes(&[1, -2, 3, -4])),
        ]),
    );
    check_error(
        &["audio-file", large_fmt.0.to_str().unwrap()],
        "format_chunk_too_large",
        "FormatChunkTooLarge",
    );
}

#[test]
fn audio_file_cli_pins_default_and_inclusive_chunk_and_record_boundaries() {
    let samples = [1i16, -2, 3, -4];
    let stereo = temp(
        "boundaries-stereo.wav",
        &riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 2, 8_000, 16)),
            chunk(b"data", &pcm_bytes(&samples)),
        ]),
    );
    let path = stereo.0.to_str().unwrap();
    let file_len = fs::metadata(&stereo.0).unwrap().len();

    // Omitting --max-chunk-bytes uses the documented 16 KiB default.
    let out = run(&["audio-file", path]);
    let rows = records(&out);
    assert_eq!(rows.len(), 2);
    assert_chunk_record(&rows[0], 0, 0, 8_000, 2, &samples);
    assert_summary(
        &rows[1], 1, 2, 8_000, 2, 16_384, 4_096, file_len, 8, file_len, &samples,
    );

    // 65536 is the inclusive chunk bound maximum.
    let out = run(&["audio-file", path, "--max-chunk-bytes", "65536"]);
    let rows = records(&out);
    assert_eq!(rows.len(), 2);
    assert_summary(
        &rows[1], 1, 2, 8_000, 2, 65_536, 16_384, file_len, 8, file_len, &samples,
    );

    // A bound equal to block_align keeps one whole stereo frame per chunk.
    let out = run(&["audio-file", path, "--max-chunk-bytes", "4"]);
    let rows = records(&out);
    assert_eq!(rows.len(), 3);
    assert_chunk_record(&rows[0], 0, 0, 8_000, 2, &samples[..2]);
    assert_chunk_record(&rows[1], 1, 1, 8_000, 2, &samples[2..]);
    assert_summary(
        &rows[2], 2, 2, 8_000, 2, 4, 1, file_len, 8, file_len, &samples,
    );

    // The hard output cap allows exactly 4096 chunk records plus one summary.
    let mono = |frames: usize| {
        riff(&[
            chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 8)),
            chunk(b"data", &vec![128u8; frames]),
        ])
    };
    let max = temp("boundaries-4096-chunks.wav", &mono(4096));
    let out = run(&[
        "audio-file",
        max.0.to_str().unwrap(),
        "--max-chunk-bytes",
        "1",
    ]);
    let rows = records(&out);
    assert_eq!(rows.len(), 4097);
    assert_eq!(rows[0]["event"], "chunk");
    assert_eq!(rows[0]["index"], 0);
    assert_eq!(rows[0]["frames"], 1);
    assert_eq!(rows[2047]["event"], "chunk");
    assert_eq!(rows[2047]["index"], 2047);
    assert_eq!(rows[4095]["event"], "chunk");
    assert_eq!(rows[4095]["index"], 4095);
    assert_eq!(rows[4095]["first_frame"], 4095);
    let summary = &rows[4096];
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["chunks"], 4096);
    assert_eq!(summary["frames"], 4096);
    assert_eq!(summary["chunk_bytes_bound"], 1);
    assert_eq!(summary["max_frames_per_chunk"], 1);
    assert_eq!(summary["end"], "eof");
    assert!(out.stderr.is_empty());

    // One more planned chunk is refused before any chunk record is emitted.
    let over = temp("boundaries-4097-chunks.wav", &mono(4097));
    let out = run(&[
        "audio-file",
        over.0.to_str().unwrap(),
        "--max-chunk-bytes",
        "1",
    ]);
    let rows = records_error(&out);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["kind"], "output_limit");
    assert_eq!(rows[0]["chunks_emitted"], 0);
    assert_eq!(rows[0]["frames_emitted"], 0);
    assert!(
        rows[0]["typed"]
            .as_str()
            .unwrap()
            .contains("planned_chunks: 4097")
    );
}
