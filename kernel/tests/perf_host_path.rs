//! P09-9B dev-scale regression guards for the host latency optimisations.
//!
//! These deliberately use small sample counts and assert behaviour (requests,
//! blocks, round completion) rather than machine-dependent microsecond
//! thresholds. Full Release raw measurements live under
//! `the development benchmark artifacts`.
use hyperreactor_kernel::host::testing::perf::{self, Options};

#[test]
fn m3_prepared_image_suffix_is_complete_after_assembly_copy_reduction() {
    let mut opts = Options::smoke();
    opts.load = false;
    let section = perf::m3(&opts, 4);
    assert_eq!(section.rows.len(), 3, "text, one image and eight images are all measured");
    for row in &section.rows {
        assert_eq!(row.stats.count, 4, "each M3 arm returns every requested sample: {}", row.metric);
        assert!(row.samples.iter().all(|value| *value > 0), "every request reached the transport: {}", row.metric);
    }
    let eight = &section.rows[2];
    assert!(eight.metric.contains("8 张图"), "third arm is the eight-image request");
    assert!(eight.note.contains("图片 8 张"), "all eight prepared images survive assembly: {}", eight.note);
    assert!(eight.note.contains("工具 11 个"), "tool catalog is not dropped by suffix materialisation: {}", eight.note);
    assert_eq!(section.completions.len(), 3);
    for completion in &section.completions {
        assert_eq!(completion.started, 4, "{} starts every round", completion.scenario);
        assert_eq!(completion.requests, 4, "{} sends every request", completion.scenario);
        assert_eq!(completion.aborted, 0, "every M3 round completes normally: {}", completion.scenario);
    }
}

#[test]
fn m1_hybrid_wait_delivers_periodic_rounds_and_honours_stop() {
    let mut opts = Options::smoke();
    opts.load = false;
    let section = perf::m1(&opts, 12);
    assert!(section.rows.len() >= 2, "real-loop, no-wait and step-cost rows are reported");
    let real = &section.rows[0];
    assert!(real.metric.starts_with("M1 到期"), "first row is the real run-loop wake latency");
    assert!(real.stats.count >= 8, "hybrid wait must not lose or skip most 20ms periodic rounds: {} / 12", real.stats.count);
    assert!(section.rows.iter().any(|row| row.metric.contains("step() 自身耗时")), "step cost arm exists");
    assert!(section.completions.iter().all(|completion| completion.started > 0), "run loop and no-wait arm both start rounds");
}
