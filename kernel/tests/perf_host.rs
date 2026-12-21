//! T-PERF2 smoke test: every measurement function of the host hot-path
//! scaffold runs with a few samples and returns all of its metrics.
//!
//! The scaffold itself lives in `kernel/src/host/testing.rs` (`host::testing::perf`),
//! so the example, this test and the optimisation tasks that follow share it.
use hyperreactor_kernel::host::testing::perf::{self, Options, Section};

fn m5_rows<'a>(section: &'a Section, needle: &str) -> Vec<&'a hyperreactor_kernel::host::testing::perf::Row> {
    section
        .rows
        .iter()
        .filter(|row| row.metric.contains(needle))
        .collect()
}

fn rows_of<'a>(section: &'a Section, needle: &str) -> Vec<&'a str> {
    section
        .rows
        .iter()
        .filter(|row| row.metric.contains(needle))
        .map(|row| row.metric.as_str())
        .collect()
}

#[test]
fn every_measurement_returns_its_metrics_with_a_few_samples() {
    let opts = Options::smoke();
    let sections = perf::run_all(&opts);
    let names: Vec<&str> = sections.iter().map(|(name, _)| name.as_str()).collect();
    for expected in [
        "M1", "M2", "M3", "M4", "M5", "M6", "M7", "stress", "stages", "overhead", "cross-process",
    ] {
        assert!(
            names.iter().any(|name| name.starts_with(expected)),
            "the run has a {expected} section: {names:?}"
        );
    }
    for (name, section) in &sections {
        if name.starts_with("cross-process") {
            // Either the real adapter answered and produced rows, or the
            // section says why it could not be measured. It never reports a
            // number it did not take.
            assert!(
                !section.rows.is_empty() || !section.untested.is_empty(),
                "the boundary either measures or explains itself"
            );
            continue;
        }
        if name.starts_with("stages") {
            // The stage table lives in `stages`, not in `rows`.
            assert!(section.stages.len() >= 10, "the stage table is complete");
            for stage in &section.stages {
                assert!(stage.stats.count > 0, "{name}: {} has no sample", stage.stage);
                assert!(!stage.workload.is_empty(), "{name}: {} has a workload", stage.stage);
            }
            continue;
        }
        assert!(!section.rows.is_empty(), "{name} printed no metric");
        for row in &section.rows {
            assert!(row.stats.count > 0, "{name}: {} has no sample", row.metric);
            assert!(
                row.stats.min_us <= row.stats.p50_us
                    && row.stats.p50_us <= row.stats.p95_us
                    && row.stats.p95_us <= row.stats.p99_us
                    && row.stats.p99_us <= row.stats.max_us,
                "{name}: {} has ordered quantiles",
                row.metric
            );
            assert!(!row.definition.is_empty(), "{name}: {} has a definition", row.metric);
            assert!(!row.boundary.is_empty(), "{name}: {} has a boundary", row.metric);
        }
        if name.starts_with("M1") {
            assert_eq!(rows_of(section, "M1 到期 → 开始调度").len(), 2, "both M1 arms");
        }
        if name.starts_with("M2") {
            assert_eq!(rows_of(section, "M2 Program 事件 → 开始执行").len(), 3, "three M2 arms");
        }
        if name.starts_with("M3") {
            assert_eq!(rows_of(section, "M3 已准备好的输入 → 提交模型请求").len(), 3, "three M3 variants");
        }
        if name.starts_with("M4") {
            assert_eq!(
                rows_of(section, "M4 完整流式指令 → 动作派发").len(),
                2,
                "two host arms"
            );
            assert_eq!(
                rows_of(section, "M4 完整指令 → 动作派发").len(),
                2,
                "two kernel arms"
            );
        }
        if name.starts_with("M5") {
            assert_eq!(rows_of(section, "M5 轻 Trigger M1").len(), 4, "four heavy counts");
            assert_eq!(rows_of(section, "M5 轻 Trigger M2").len(), 4, "four heavy counts");
            assert_eq!(rows_of(section, "M5 轻 Trigger M4").len(), 4, "four heavy counts");
        }
        if name.starts_with("M6") {
            assert_eq!(rows_of(section, "M6 轻 Trigger M4").len(), 3, "all, inside, outside");
        }
        if name.starts_with("overhead") {
            assert_eq!(section.rows.len(), 2, "instrumentation on and off");
        }
        if name.starts_with("stress") {
            assert_eq!(section.rows.len(), 4, "four stress intervals");
            assert!(!section.completions.is_empty(), "the stress scenario reports its completion");
        }
    }
}

#[test]
fn m5_smoke_keeps_every_tier_across_repeated_runs() {
    // The heavy=64 tier can occupy the host in one assembly pass longer than
    // the smoke window. Each repetition must still return all four N tiers
    // with real light-Trigger samples; no row may silently disappear.
    for repetition in 0..3 {
        let mut opts = Options::smoke();
        opts.only = Some("M5".to_owned());
        let sections = perf::run_all(&opts);
        assert_eq!(sections.len(), 1, "M5-only repetition {repetition} has one section");
        let (name, section) = &sections[0];
        assert!(name.starts_with("M5"), "repetition {repetition}: unexpected section {name}");
        for needle in ["M5 轻 Trigger M1", "M5 轻 Trigger M2", "M5 轻 Trigger M4"] {
            let rows = m5_rows(section, needle);
            assert_eq!(
                rows.len(),
                4,
                "repetition {repetition}: {needle} must have all four N tiers, got {:?}",
                rows.iter().map(|row| row.metric.as_str()).collect::<Vec<_>>()
            );
            for n in [0usize, 1, 8, 64] {
                let expected = format!("{needle}（N={n}）");
                let row = rows
                    .iter()
                    .find(|row| row.metric == expected)
                    .unwrap_or_else(|| panic!("repetition {repetition}: missing {expected}"));
                assert!(
                    row.stats.count > 0,
                    "repetition {repetition}: {expected} has no real sample"
                );
            }
        }
        for n in [1usize, 8, 64] {
            let expected = format!("M5 重 Trigger 组装（N={n}）");
            let row = section
                .rows
                .iter()
                .find(|row| row.metric == expected)
                .unwrap_or_else(|| panic!("repetition {repetition}: missing {expected}"));
            assert!(
                row.stats.count > 0,
                "repetition {repetition}: {expected} has no real heavy sample"
            );
        }
    }
}

#[test]
fn the_cross_process_boundary_is_reported_when_it_cannot_start() {
    let mut opts = Options::smoke();
    opts.cross_process = true;
    opts.only = Some("cross-process".to_owned());
    let sections = perf::run_all(&opts);
    assert_eq!(sections.len(), 1);
    let (_, section) = &sections[0];
    // Either the real adapter answered and produced rows, or the section says
    // why it could not be measured. It never reports a number it did not take.
    assert!(
        !section.rows.is_empty() || !section.untested.is_empty(),
        "the boundary either measures or explains itself"
    );
}
