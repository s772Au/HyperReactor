//! T-PERF2: the host hot-path baseline.
//!
//! `cargo run --offline --release --all-features --example bench_host`
//!
//! Every number comes from one run of `host::testing::perf`, which lives in
//! `kernel/src/host/testing.rs` so the smoke test and the optimisation tasks
//! that follow can reuse the same scaffold. Nothing here opens a network
//! socket; the cross-process section starts a real `node browser/adapter.mjs`
//! against a headless browser. Set `HRT_TEST_CHANNEL=msedge` to select Edge
//! instead of the default Chrome. Each cross-process row distinguishes the
//! requested channel from the adapter's engine report (`?` if unavailable).
//!
//! Switches: `--samples N` (light metrics), `--long N` (M1, M2, M3, M4 and the
//! host-asleep arm), `--heavy N`, `--repeats N`, `--stress N`,
//! `--stage-repeats N`, `--saturate`, `--no-cross`, `--no-load`, `--only PREFIX`,
//! `--smoke`, `--out PATH` (the complete output, also on disk), `--raw PATH`
//! (one JSON object per measured row, with every sample in order).
use hyperreactor_kernel::host::testing::perf::{self, Options, Section};
use std::fmt::Write as _;
use std::time::Instant;

fn render_section(name: &str, section: &Section, out: &mut String) {
    let _ = writeln!(out, "\n== {name} ==");
    if !section.rows.is_empty() {
        let _ = writeln!(
            out,
            "| 指标 | 边界 | 样本 | P50 µs | P95 µs | P99 µs | 最大 µs | 定义 | 备注 |"
        );
        for row in &section.rows {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                row.metric,
                row.boundary,
                row.stats.count,
                row.stats.p50_us,
                row.stats.p95_us,
                row.stats.p99_us,
                row.stats.max_us,
                row.definition,
                row.note
            );
        }
    }
    if !section.stages.is_empty() {
        let _ = writeln!(
            out,
            "| 阶段 | 负载 | 组数 | 样本合计 | P50 中位（各组范围）µs | P99 中位 µs | 备注 |"
        );
        for stage in &section.stages {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {}（{}–{}） | {} | {} |",
                stage.stage,
                stage.workload,
                stage.repeats,
                stage.stats.count,
                stage.p50_median_us,
                stage.p50_min_us,
                stage.p50_max_us,
                stage.p99_median_us,
                stage.note
            );
        }
    }
    if !section.completions.is_empty() {
        let _ = writeln!(
            out,
            "| 场景 | 计划 | 开始 | 请求 | 封口 | 派发 | 应用 | 正常结束 | 中止 | 停止时在途 | 跳期 | 合并 | 未完成原因 |"
        );
        for completion in &section.completions {
            let reasons = completion
                .reasons
                .iter()
                .map(|(reason, count)| format!("{reason}×{count}"))
                .collect::<Vec<_>>()
                .join("、");
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                completion.scenario,
                completion.planned,
                completion.started,
                completion.requests,
                completion.sealed,
                completion.dispatched,
                completion.applied,
                completion.finished,
                completion.aborted,
                completion.in_flight_at_stop,
                completion.skipped_periods,
                completion.coalesced,
                if reasons.is_empty() { "-".to_owned() } else { reasons }
            );
        }
    }
    for line in &section.slowest {
        let _ = writeln!(out, "最慢: {line}");
    }
    for note in &section.notes {
        let _ = writeln!(out, "注: {note}");
    }
    for (item, reason) in &section.untested {
        let _ = writeln!(out, "未测: {item} —— {reason}");
    }
    for load in &section.load {
        match load.cpu_percent {
            Some(value) => {
                let _ = writeln!(
                    out,
                    "负载: {} {} 整机 CPU {:.1}%（{}，自旋线程 {}）",
                    load.scenario, load.when, value, load.tier, load.spinners
                );
            }
            None => {
                let _ = writeln!(out, "负载: {} {} 未取到读数（{}）", load.scenario, load.when, load.tier);
            }
        }
    }
}

fn value_arg(args: &mut impl Iterator<Item = String>, name: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{name} needs a value"))
}

fn number_arg(args: &mut impl Iterator<Item = String>, name: &str) -> Result<usize, String> {
    let raw = value_arg(args, name)?;
    raw.parse::<usize>()
        .map_err(|_| format!("{name} needs a non-negative integer, got {raw:?}"))
}

fn parse_args_from(
    mut args: impl Iterator<Item = String>,
) -> Result<(Options, Option<String>, Option<String>), String> {
    let mut opts = Options::default();
    let mut out_path: Option<String> = None;
    let mut raw_path: Option<String> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--samples" => opts.samples = number_arg(&mut args, "--samples")?,
            "--long" => opts.long_samples = number_arg(&mut args, "--long")?,
            "--heavy" => opts.heavy_samples = number_arg(&mut args, "--heavy")?,
            "--repeats" => opts.repeats = number_arg(&mut args, "--repeats")?,
            "--stress" => opts.stress_count = number_arg(&mut args, "--stress")?,
            "--stage-repeats" => {
                opts.stage_repeats = number_arg(&mut args, "--stage-repeats")?
            }
            "--saturate" => opts.saturate = true,
            "--no-cross" => opts.cross_process = false,
            "--no-load" => opts.load = false,
            "--only" => opts.only = Some(value_arg(&mut args, "--only")?),
            "--out" => out_path = Some(value_arg(&mut args, "--out")?),
            "--raw" => raw_path = Some(value_arg(&mut args, "--raw")?),
            "--smoke" => opts = Options::smoke(),
            other => return Err(format!("unknown switch {other}")),
        }
    }
    Ok((opts, out_path, raw_path))
}

fn main() {
    let (opts, out_path, raw_path) = match parse_args_from(std::env::args().skip(1)) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("{error}");
            eprintln!("usage: bench_host [--samples N] [--long N] [--heavy N] [--repeats N] [--stress N] [--stage-repeats N] [--saturate] [--no-cross] [--no-load] [--only PREFIX] [--out PATH] [--raw PATH] [--smoke]");
            std::process::exit(2);
        }
    };
    let started = Instant::now();
    let sections = perf::run_all(&opts);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "参数: samples={} long={} heavy={} repeats={} stress={} stage_repeats={} saturate={} cross_process={} load={} only={:?}",
        opts.samples,
        opts.long_samples,
        opts.heavy_samples,
        opts.repeats,
        opts.stress_count,
        opts.stage_repeats,
        opts.saturate,
        opts.cross_process,
        opts.load,
        opts.only
    );
    for (name, section) in &sections {
        render_section(name, section, &mut out);
    }
    let _ = writeln!(out, "\n总用时 {:.1} s；{} 个 section", started.elapsed().as_secs_f64(), sections.len());
    print!("{out}");
    if let Some(path) = out_path {
        if let Err(error) = std::fs::write(&path, &out) {
            eprintln!("cannot write {path}: {error}");
            std::process::exit(1);
        }
        println!("输出已写入 {path}");
    }
    if let Some(path) = raw_path {
        // One JSON object per measured row, with every sample in order. This
        // is evidence only: the timed bodies never touch these buffers.
        let mut raw = String::new();
        for (name, section) in &sections {
            for row in &section.rows {
                let line = serde_json::json!({
                    "section": name,
                    "metric": row.metric,
                    "boundary": row.boundary,
                    "definition": row.definition,
                    "note": row.note,
                    "samples_us": row.samples,
                });
                raw.push_str(&serde_json::to_string(&line).expect("a raw sample row serializes"));
                raw.push('\n');
            }
        }
        if let Err(error) = std::fs::write(&path, &raw) {
            eprintln!("cannot write {path}: {error}");
            std::process::exit(1);
        }
        println!("原始样本已写入 {path}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<(Options, Option<String>, Option<String>), String> {
        parse_args_from(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn parses_switches_and_rejects_bad_values() {
        let (opts, out, raw) = parse(&[
            "--samples", "5", "--long", "0", "--heavy", "6", "--repeats", "2",
            "--stress", "9", "--stage-repeats", "3", "--saturate", "--no-cross",
            "--no-load", "--only", "M1", "--out", "out.md", "--raw", "raw.jsonl",
        ])
        .expect("valid switches parse");
        assert_eq!(
            (opts.samples, opts.long_samples, opts.heavy_samples, opts.repeats, opts.stress_count, opts.stage_repeats),
            (5, 0, 6, 2, 9, 3)
        );
        assert!(opts.saturate && !opts.cross_process && !opts.load);
        assert_eq!(opts.only.as_deref(), Some("M1"));
        assert_eq!(out.as_deref(), Some("out.md"));
        assert_eq!(raw.as_deref(), Some("raw.jsonl"));
        let (smoke, _, _) = parse(&["--smoke"]).expect("smoke parses");
        assert_eq!((smoke.samples, smoke.long_samples, smoke.heavy_samples), (40, 0, 6));
        assert!(parse(&["--samples"]).is_err());
        assert!(parse(&["--samples", "x"]).is_err());
        assert!(parse(&["--samples", "--heavy", "6"]).is_err());
        assert!(parse(&["--out"]).is_err());
        assert!(parse(&["--raw"]).is_err());
        assert!(parse(&["--only"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
    }
}
