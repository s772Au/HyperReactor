//! Residual audit: `hr-host audio-request` option flags documented as single-use
//! must be rejected at parse time (exit 2, no Host, no JSON stdout record).
use serde_json::Value;
use std::process::{Command, Output, Stdio};

const USAGE: &str = "usage: hr-host audio-request --config <host.json> --wav <local.wav> --trigger <T#> --channel <channel> [--feed N] [--max-chunk-bytes N]";

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hr-host"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("spawn hr-host")
}

fn base(args: &[&str]) -> Vec<String> {
    let mut all = vec![
        "audio-request".to_owned(),
        "--config".to_owned(),
        "maint-residual-missing-config.json".to_owned(),
        "--wav".to_owned(),
        "maint-residual-missing.wav".to_owned(),
        "--trigger".to_owned(),
        "T1".to_owned(),
        "--channel".to_owned(),
        "wav-in".to_owned(),
    ];
    all.extend(args.iter().map(|arg| (*arg).to_owned()));
    all
}

fn run_base(args: &[&str]) -> Output {
    let args = base(args);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run(&refs)
}

fn assert_usage_duplicate(out: &Output, flag: &str) {
    assert_eq!(out.status.code(), Some(2), "duplicate {flag} must be a usage error");
    assert!(
        out.stdout.is_empty(),
        "parse errors must not emit formal_request/error JSON: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("{flag} may be given once")),
        "missing duplicate diagnostic for {flag}: {stderr}"
    );
    assert!(stderr.contains(USAGE), "usage line must follow the parse error: {stderr}");
    assert!(
        !stderr.contains("cannot read host config"),
        "duplicate {flag} must fail before config I/O: {stderr}"
    );
}

#[test]
fn duplicate_feed_is_rejected_before_config_or_host() {
    assert_usage_duplicate(&run_base(&["--feed", "1", "--feed", "2"]), "--feed");
}

#[test]
fn duplicate_max_chunk_bytes_is_rejected_before_config_or_host() {
    assert_usage_duplicate(
        &run_base(&["--max-chunk-bytes", "1024", "--max-chunk-bytes", "2048"]),
        "--max-chunk-bytes",
    );
}

#[test]
fn single_feed_and_max_chunk_bytes_still_reach_config_loading() {
    let out = run_base(&["--feed", "1", "--max-chunk-bytes", "1024"]);
    assert_eq!(out.status.code(), Some(4), "missing config is a formal failure");
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON line"))
        .collect();
    assert_eq!(lines.len(), 1, "one typed error line: {text}");
    assert_eq!(lines[0]["event"], "error");
    assert_eq!(lines[0]["kind"], "config_io");
    assert_eq!(lines[0]["chunks_emitted"], 0);
    assert_eq!(lines[0]["requests_emitted"], 0);
}
