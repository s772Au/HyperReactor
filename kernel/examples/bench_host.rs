//! T-PERF2: the host hot-path baseline.
//!
//! `cargo run --offline --release --all-features --example bench_host`
//!
//! Every number comes from one run of `host::testing::perf`, which lives in
//! `kernel/src/host/testing.rs` so the smoke test and the optimisation tasks
//! that follow can reuse the same scaffold. Nothing here opens a network
//! socket; the cross-process section starts a real `node browser/adapter.mjs`
//! against headless Chrome and says so when it cannot.
//!
//! Switches: `--samples N` (light metrics), `--long N` (M1, M2, M3, M4 and the
//! host-asleep arm), `--heavy N`, `--repeats N`, `--stress N`,
//! `--stage-repeats N`, `--saturate`, `--no-cross`, `--no-load`, `--only PREFIX`,
//! `--smoke`, `--out PATH` (the complete output, also on disk).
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

fn main() {
    let mut opts = Options::default();
    let mut out_path: Option<String> = None;
    let mut raw_path: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut number = |name: &str| {
            args.next()
                .unwrap_or_else(|| panic!("{name} needs a number"))
                .parse::<usize>()
                .unwrap_or_else(|_| panic!("{name} needs a number"))
        };
        match arg.as_str() {
            "--samples" => opts.samples = number("--samples"),
            "--long" => opts.long_samples = number("--long"),
            "--heavy" => opts.heavy_samples = number("--heavy"),
            "--repeats" => opts.repeats = number("--repeats"),
            "--stress" => opts.stress_count = number("--stress"),
            "--stage-repeats" => opts.stage_repeats = number("--stage-repeats"),
            "--saturate" => opts.saturate = true,
            "--no-cross" => opts.cross_process = false,
            "--no-load" => opts.load = false,
            "--only" => opts.only = Some(args.next().expect("--only needs a prefix")),
            "--out" => out_path = Some(args.next().expect("--out needs a path")),
            "--raw" => raw_path = Some(args.next().expect("--raw needs a path")),
            "--smoke" => opts = Options::smoke(),
            other => panic!("unknown switch {other}"),
        }
    }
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
        std::fs::write(&path, &out).unwrap_or_else(|error| panic!("cannot write {path}: {error}"));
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
        std::fs::write(&path, &raw).unwrap_or_else(|error| panic!("cannot write {path}: {error}"));
        println!("原始样本已写入 {path}");
    }
}
