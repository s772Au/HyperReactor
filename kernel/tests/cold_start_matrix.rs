//! Independent regression for the cold-start/missed-deadline matrix.
//!
//! The example is included as a module so this test covers the real
//! Host-driven rows, the CLI parser, nearest-rank quantiles and the JSON
//! summary schema without duplicating the fixture wiring.

#[allow(dead_code)]
#[path = "../examples/cold_start_matrix.rs"]
mod matrix;

use matrix::{
    Case, Class, MAX_ITERATIONS_PER_CASE, MAX_TOTAL_ROWS, Options, ROW_SCHEMA, SUMMARY_SCHEMA,
    nearest_rank, parse_args, prepare_outputs, quantiles, run_case, run_cli, summarize,
};
use std::fs;
use std::path::{Path, PathBuf};

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn row(case: Case) -> matrix::Row {
    run_case(case, Class::Warm, 0, 0)
}

#[test]
fn late_capture_requires_the_due_round_to_abort_for_missing_observation() {
    use hyperreactor_kernel::{Kernel, Rights, obs::{EventKind, ObsEvent}};
    use serde_json::json;

    let handle = Kernel::new(1).register(0, Rights::FIRE).unwrap();
    let mut start = ObsEvent::new(100, EventKind::RoundStarted);
    start.trigger = Some(handle);
    start.round = Some(7);
    let mut abort = start.clone();
    abort.kind = EventKind::RoundAborted;
    abort.data = json!({"reason":"input assembly failed: NoObservation { feed: Some(1) }"});
    let accepts = |events: &[ObsEvent]| matrix::due_observation_abort(events, handle, 100);
    assert!(accepts(&[start.clone(), abort.clone()]));
    assert!(!accepts(std::slice::from_ref(&start)));
    assert!(!accepts(&[abort.clone(), start.clone()]));
    assert!(!accepts(&[start.clone(), abort.clone(), abort.clone()]));
    assert!(!accepts(&[start.clone(), ObsEvent { at_us: 101, ..abort.clone() }]));
    assert!(!accepts(&[start.clone(), ObsEvent { round: Some(8), ..abort.clone() }]));
    assert!(!accepts(&[start.clone(), ObsEvent { trigger: None, ..abort.clone() }]));
    for reason in ["input assembly failed: OverBudget", "input assembly failed: NoObservationExtra"] {
        abort.data = json!({"reason": reason});
        assert!(!accepts(&[start.clone(), abort.clone()]));
    }
}

#[test]
fn every_case_reports_the_real_host_boundary() {
    for case in Case::ALL {
        let row = row(case);
        assert_eq!(row.schema, ROW_SCHEMA, "{}", case.id());
        assert!(!row.failed, "{} failed its real-host expectation: {row:?}", case.id());
        assert_eq!(row.case, case.id());
        assert_eq!(row.class, Class::Warm);
        assert!(row.measured);
        assert!(row.steps > 0, "{} must drive Host::step at least once", case.id());
    }

    // Nonzero clock + already-overdue periodic model Trigger, with snapshot.
    let hold = row(Case::ColdOverdueHoldSnapshot);
    assert_eq!(hold.clock_start_us, 6_000_000);
    assert_eq!(hold.due_at, Some(100_000));
    assert!(hold.due_at.unwrap() < hold.clock_start_us, "the periodic trigger is already overdue at the first step");
    assert_eq!(hold.next_wake_us_initial, Some(7_000_000), "the bounded cold-start wake is timeout_ms after the first step");
    assert_eq!(hold.trigger_fired_us, Some(6_025_000));
    assert_eq!(hold.candidate_published_us, Some(6_025_000));
    assert!(
        hold.candidate_published_seq.unwrap() < hold.trigger_fired_seq.unwrap(),
        "candidate.published must precede trigger.fired"
    );
    assert_eq!(hold.opportunity_us, Some(100_000));
    assert_eq!(hold.dispatch_us, Some(6_025_000));
    assert_eq!(hold.commit_us, Some(6_025_000));
    assert_eq!(hold.observations, 1);
    assert_eq!(hold.rejected, 0);
    assert!(hold.completed && !hold.aborted);
    assert_eq!(hold.virtual_metric, "hold_us");
    assert_eq!(hold.virtual_us, Some(25_000));
    assert_eq!(hold.outcome, "snapshot_published_then_fired_click_applied");

    // Same overdue Trigger with no snapshot: the hold is bounded by timeout_ms.
    let timeout = row(Case::ColdOverdueTimeoutNoSnapshot);
    assert_eq!(timeout.due_at, Some(100_000));
    assert_eq!(timeout.next_wake_us_initial, Some(6_200_000));
    assert_eq!(timeout.trigger_fired_us, Some(6_200_000));
    assert!(timeout.trigger_fired_us.unwrap() >= timeout.clock_start_us + 200_000);
    assert_eq!(timeout.candidate_published_us, None);
    assert_eq!(timeout.observations, 0);
    assert_eq!(timeout.effect_rejected, 1);
    assert_eq!(timeout.candidate_rejected, 1);
    assert_eq!(timeout.rejected, 2);
    assert_eq!(timeout.rounds_aborted, 0);
    assert!(timeout.completed && !timeout.aborted);
    assert_eq!(timeout.virtual_metric, "hold_us");
    assert_eq!(timeout.virtual_us, Some(200_000));
    assert_eq!(timeout.outcome, "bounded_hold_released_without_snapshot");
    assert!(timeout.reason.as_deref().is_some_and(|reason| reason.contains("refused before dispatch")));

    // Capture starts after the deadline: LateCapture, one remedial capture, block kept.
    let late = row(Case::CaptureStartedAfterDeadline);
    assert_eq!(late.clock_start_us, 10_000_000);
    assert_eq!(late.due_at, Some(11_000_000));
    assert_eq!(late.trigger_fired_us, Some(11_000_000));
    assert_eq!(late.opportunity_us, Some(11_000_000));
    assert_eq!(late.capture_start_us, Some(11_005_000), "the late reply started 5 ms past the deadline");
    assert_eq!(late.capture_end_us, Some(11_005_000));
    assert_eq!(late.observations, 4, "three planned frames plus one remedial capture were stored");
    assert_eq!(late.frame_age_us, Some(250_000), "newest valid frame age at the deadline");
    assert_eq!(late.abort_us, Some(11_000_000), "the due round had no complete observation");
    assert_eq!(late.rounds_aborted, 1);
    assert!(late.aborted && late.completed);
    assert_eq!(late.reason.as_deref(), Some("capture started after the deadline"));
    assert_eq!(late.outcome, "late_capture_recaptured_next_round_kept");
    assert_eq!(late.virtual_metric, "capture_start_late_us");
    assert_eq!(late.virtual_us, Some(5_000));

    // Same-tick late reply: no complete observation can be assembled.
    let same_tick = row(Case::CaptureReplyLateSameTick);
    assert_eq!(same_tick.due_at, Some(11_000_000));
    assert_eq!(same_tick.capture_start_us, Some(11_000_001));
    assert_eq!(same_tick.capture_end_us, Some(11_000_001));
    assert_eq!(same_tick.trigger_fired_us, Some(11_235_042));
    assert_eq!(same_tick.abort_us, Some(11_235_042));
    assert_eq!(same_tick.opportunity_us, Some(11_000_000));
    assert_eq!(same_tick.commit_us, None);
    assert_eq!(same_tick.dispatch_us, None);
    assert_eq!(same_tick.frame_age_us, None);
    assert_eq!(same_tick.rounds_aborted, 1);
    assert!(!same_tick.completed && same_tick.aborted);
    assert_eq!(same_tick.outcome, "round_aborted_no_observation");
    assert!(
        same_tick.reason.as_deref().is_some_and(|reason| reason.contains("input assembly failed: NoObservation")),
        "unexpected abort: {:?}", same_tick.reason
    );
    assert!(same_tick.frame_missing >= 1);
    assert_eq!(same_tick.virtual_metric, "abort_after_due_us");
    assert_eq!(same_tick.virtual_us, Some(235_042));

    // Trigger stopped before the late reply arrives: no remedial capture.
    let stopped = row(Case::LateCaptureNoRecaptureStopped);
    assert_eq!(stopped.due_at, Some(11_000_000));
    assert_eq!(stopped.capture_start_us, Some(11_005_000));
    assert_eq!(stopped.trigger_fired_us, Some(11_000_000));
    assert_eq!(stopped.observations, 3, "no remedial capture was issued");
    assert_eq!(stopped.abort_us, stopped.due_at);
    assert_eq!(stopped.rounds_aborted, 1);
    assert!(stopped.completed && stopped.aborted);
    assert_eq!(stopped.outcome, "late_capture_not_recaptured_trigger_stopped");
    assert_eq!(stopped.reason.as_deref(), Some("the late instant was not captured again"));
    assert_eq!(stopped.frame_age_us, Some(250_000));
    assert_eq!(stopped.virtual_metric, "capture_start_late_us");
    assert_eq!(stopped.virtual_us, Some(5_000));

    // Final dispatch boundary: below / equal / above a 400 ms image age limit.
    let below = row(Case::DispatchAgeBelow);
    assert_eq!(below.due_at, Some(1_200_000));
    assert_eq!(below.opportunity_us, Some(1_200_000));
    assert_eq!(below.frame_age_us, Some(399_999));
    assert_eq!(below.dispatch_us, Some(1_599_999));
    assert_eq!(below.commit_us, Some(1_599_999));
    assert_eq!(below.reject_us, None);
    assert_eq!(below.rejected, 0);
    assert_eq!(below.rounds_started, 1);
    assert_eq!(below.rounds_completed, 1);
    assert_eq!(below.rounds_aborted, 0);
    assert!(below.completed && !below.aborted);
    assert_eq!(below.outcome, "dispatched_applied");
    assert_eq!(below.reason, None);

    let equal = row(Case::DispatchAgeEqual);
    assert_eq!(equal.frame_age_us, Some(400_000));
    assert_eq!(equal.dispatch_us, None, "the exclusive boundary rejects before dispatch");
    assert_eq!(equal.reject_us, Some(1_600_000));
    assert_eq!(equal.commit_us, Some(1_600_000));
    assert_eq!(equal.effect_rejected, 1);
    assert_eq!(equal.rejected, 1);
    assert!(!equal.completed && !equal.aborted);
    assert_eq!(equal.outcome, "rejected_stale_before_dispatch");
    assert_eq!(equal.reason.as_deref(), Some("stale before dispatch: the effect missed its freshness window"));

    let above = row(Case::DispatchAgeAbove);
    assert_eq!(above.frame_age_us, Some(400_001));
    assert_eq!(above.dispatch_us, None);
    assert_eq!(above.reject_us, Some(1_600_001));
    assert_eq!(above.commit_us, Some(1_600_001));
    assert_eq!(above.effect_rejected, 1);
    assert_eq!(above.rejected, 1);
    assert!(!above.completed && !above.aborted);
    assert_eq!(above.outcome, "rejected_stale_before_dispatch");

    // Publication boundary: below / equal accepted, above rejected frame_expired.
    let published_below = row(Case::PublishAgeBelow);
    assert_eq!(published_below.clock_start_us, 1_000_000);
    assert_eq!(published_below.capture_start_us, Some(1_000_000));
    assert_eq!(published_below.capture_end_us, Some(1_000_000));
    assert_eq!(published_below.due_at, Some(1_500_000));
    assert_eq!(published_below.frame_age_us, Some(499_999));
    assert_eq!(published_below.observation_us, Some(1_100_000));
    assert_eq!(published_below.observations, 1);
    assert_eq!(published_below.rejected, 0);
    assert!(published_below.completed);
    assert_eq!(published_below.outcome, "published");

    let published_equal = row(Case::PublishAgeEqual);
    assert_eq!(published_equal.frame_age_us, Some(500_000));
    assert_eq!(published_equal.observation_us, Some(1_100_000));
    assert_eq!(published_equal.observations, 1);
    assert_eq!(published_equal.rejected, 0);
    assert!(published_equal.completed);
    assert_eq!(published_equal.outcome, "published");

    let expired = row(Case::PublishAgeAbove);
    assert_eq!(expired.due_at, Some(1_300_000));
    assert_eq!(expired.frame_age_us, Some(300_001));
    assert_eq!(expired.observation_us, Some(1_100_000));
    assert_eq!(expired.reject_us, Some(1_100_000));
    assert_eq!(expired.observations, 0);
    assert_eq!(expired.vision_rejected, 1);
    assert_eq!(expired.rejected, 1);
    assert!(!expired.completed);
    assert_eq!(expired.outcome, "rejected_frame_expired");
    assert_eq!(expired.reason.as_deref(), Some("frame_expired"));
}

#[test]
fn rows_and_summary_keep_the_documented_schema() {
    let cold = run_case(Case::ColdOverdueHoldSnapshot, Class::Cold, 0, 0);
    let warm = run_case(Case::ColdOverdueHoldSnapshot, Class::Warm, 1, 1);
    let timeout = run_case(Case::ColdOverdueTimeoutNoSnapshot, Class::Warm, 2, 0);
    let rows = vec![cold, warm.clone(), timeout];
    assert_eq!(warm.iteration, 1);
    assert_eq!(warm.run, 1);
    let summary = summarize(&rows, 1, 1);
    assert_eq!(summary.schema, SUMMARY_SCHEMA);
    assert_eq!((summary.samples, summary.warmup, summary.total_rows), (1, 1, 3));
    assert_eq!(summary.max_iterations_per_case, MAX_ITERATIONS_PER_CASE);
    assert_eq!(summary.max_total_rows, MAX_TOTAL_ROWS);
    assert!(summary.notes.iter().any(|note| note.contains("publication cases configure no model transport")));
    assert_eq!(summary.totals.rows, 3);
    assert_eq!(summary.totals.cold_rows, 1);
    assert_eq!(summary.totals.warm_rows, 2);
    assert_eq!(summary.totals.failed, 0);
    assert!(!summary.failed);
    assert_eq!(summary.cases.len(), Case::ALL.len());
    assert!(summary.quantile_rule.contains("nearest-rank"));
    assert!(summary.quantile_rule.contains("999/1000"));

    let hold = summary.cases.iter().find(|case| case.case == "cold_overdue_hold_snapshot").unwrap();
    assert_eq!(hold.axis, "nonzero_clock_overdue_periodic_trigger_hold");
    assert_eq!((hold.cold.rows, hold.cold.measured_rows), (1, 0));
    assert_eq!((hold.warm.rows, hold.warm.measured_rows), (1, 1));
    assert_eq!(hold.warm.completed, 1);
    assert_eq!(hold.warm.aborted, 0);
    assert_eq!(hold.warm.failed, 0);
    assert_eq!(hold.warm.rejected_runs, 0);
    assert_eq!(hold.warm.outcomes.get("snapshot_published_then_fired_click_applied"), Some(&1));
    assert_eq!(hold.warm.virtual_metric.as_deref(), Some("hold_us"));
    let wall = &hold.warm.metrics["wall_us"];
    assert_eq!(wall.n, 1);
    assert_eq!(wall.denominator, "rows in class");
    assert_eq!(wall.p50, Some(warm.wall_us));
    assert_eq!(wall.unit, "microseconds on std::time::Instant");
    let steps = &hold.warm.metrics["steps"];
    assert_eq!(steps.n, 1);
    assert_eq!(steps.unit, "host step calls (operation count)");
    let virtual_metric = &hold.warm.metrics["virtual_us"];
    assert_eq!(virtual_metric.n, 1);
    assert_eq!(virtual_metric.p50, Some(25_000));
    assert_eq!(virtual_metric.p99_9, Some(25_000));
    assert_eq!(virtual_metric.denominator, "rows in class with virtual_us present");
    assert_eq!(hold.warm.metrics["frame_age_us"].n, 0);
    assert_eq!(hold.warm.metrics["frame_age_us"].p50, None);
    assert_eq!(hold.cold.metrics["virtual_us"].p50, Some(25_000));

    let timeout_case = summary.cases.iter().find(|case| case.case == "cold_overdue_timeout_no_snapshot").unwrap();
    assert_eq!(timeout_case.cold.rows, 0);
    assert_eq!(timeout_case.warm.rows, 1);
    assert_eq!(timeout_case.warm.rejected_events, 2);
    assert_eq!(timeout_case.warm.effect_rejected, 1);
    assert_eq!(timeout_case.warm.candidate_rejected, 1);
    assert_eq!(timeout_case.warm.metrics["virtual_us"].p50, Some(200_000));

    let value = serde_json::to_value(&rows[1]).unwrap();
    for key in [
        "schema", "case", "run", "iteration", "class", "clock_start_us", "due_at",
        "next_wake_us_initial", "observations", "rounds_started", "opportunity_us",
        "trigger_fired_us", "candidate_published_us", "capture_start_us", "capture_end_us",
        "dispatch_us", "commit_us", "abort_us", "frame_age_us", "outcome", "reason",
        "completed", "aborted", "failed", "rejected", "steps", "wall_us",
    ] {
        assert!(value.get(key).is_some(), "row schema is missing {key}");
    }
    assert_eq!(value["schema"], ROW_SCHEMA);
    assert_eq!(value["class"], "warm");
    let parsed: matrix::Row = serde_json::from_value(value).unwrap();
    assert_eq!(parsed.case, warm.case);
    assert_eq!(parsed.frame_age_us, None);
    let summary_json = serde_json::to_string(&summary).unwrap();
    let parsed_summary: matrix::Summary = serde_json::from_str(&summary_json).unwrap();
    assert_eq!(parsed_summary.schema, SUMMARY_SCHEMA);
    assert_eq!(parsed_summary.cases.len(), Case::ALL.len());
    assert_eq!(parsed_summary.totals.rows, 3);
    assert_eq!(parsed_summary.max_iterations_per_case, MAX_ITERATIONS_PER_CASE);
    assert_eq!(parsed_summary.max_total_rows, MAX_TOTAL_ROWS);

    let cold_row = run_case(Case::PublishAgeAbove, Class::Cold, 7, 3);
    assert_eq!(cold_row.class, Class::Cold);
    assert!(!cold_row.measured);
    assert_eq!(cold_row.iteration, 7);
    assert_eq!(cold_row.run, 3);
}

#[test]
fn parse_args_accepts_simple_flags_and_defaults() {
    let defaults = parse_args(&args(&[])).expect("defaults parse");
    assert_eq!(defaults.samples, 200);
    assert_eq!(defaults.warmup, 5);
    assert_eq!(defaults.jsonl, None);
    assert_eq!(defaults.summary, None);

    let options = parse_args(&args(&[
        "--samples", "7", "--warmup", "0", "--jsonl", "rows.jsonl", "--summary", "summary.json",
    ])).expect("explicit flags parse");
    assert_eq!(options.samples, 7);
    assert_eq!(options.warmup, 0);
    assert_eq!(options.jsonl, Some(std::path::PathBuf::from("rows.jsonl")));
    assert_eq!(options.summary, Some(std::path::PathBuf::from("summary.json")));

    let warmup_only = parse_args(&args(&["--warmup", "12"])).expect("warmup only parses");
    assert_eq!((warmup_only.samples, warmup_only.warmup), (200, 12));
}

#[test]
fn parse_args_rejects_zero_overflow_bad_values_and_unknown_flags() {
    let cases: &[(&[&str], &str)] = &[
        (&["--samples", "0"], "at least 1"),
        (&["--samples", "-1"], "integer"),
        (&["--samples", "abc"], "integer"),
        (&["--samples", ""], "integer"),
        (&["--samples"], "missing value"),
        (&["--samples", "2001"], "hard limit"),
        (&["--warmup", "2001"], "hard limit"),
        (&["--samples", "184467440737095516160"], "integer"),
        (&["--samples", "2000", "--warmup", "1"], "per-case iteration limit"),
        (&["--samples", "1000000", "--warmup", "0"], "hard limit"),
        (&["--unknown"], "unknown argument"),
        (&["--samples", "1", "--samples", "2"], "duplicate --samples"),
        (&["--warmup", "1", "--warmup", "2"], "duplicate --warmup"),
        (&["--jsonl"], "missing value"),
        (&["--jsonl", ""], "must not be empty"),
        (&["--summary"], "missing value"),
        (&["--summary", ""], "must not be empty"),
        (&["--summary", "a", "--summary", "b"], "duplicate --summary"),
    ];
    for (argv, needle) in cases {
        let error = parse_args(&args(argv)).expect_err("invalid args must be rejected");
        assert!(error.contains(needle), "{argv:?}: {error}");
    }
}

#[test]
fn iteration_cap_accepts_the_exact_limit_and_rejects_one_more() {
    assert_eq!(MAX_ITERATIONS_PER_CASE, 2_000);
    assert_eq!(MAX_TOTAL_ROWS, 22_000);
    let exact = parse_args(&args(&["--samples", "2000", "--warmup", "0"])).expect("exact cap parses");
    assert_eq!((exact.samples, exact.warmup), (2_000, 0));
    let split = parse_args(&args(&["--samples", "1999", "--warmup", "1"])).expect("split cap parses");
    assert_eq!((split.samples, split.warmup), (1_999, 1));
    for (argv, needle) in [
        (&["--samples", "2001", "--warmup", "0"][..], "hard limit"),
        (&["--samples", "2000", "--warmup", "1"][..], "per-case iteration limit"),
        (&["--samples", "1", "--warmup", "2001"][..], "hard limit"),
        (&["--samples", "1000000", "--warmup", "0"][..], "hard limit"),
    ] {
        let error = parse_args(&args(argv)).expect_err("over-limit args must be rejected");
        assert!(error.contains(needle), "{argv:?}: {error}");
    }
    // The exact cap is accepted by the parser only; this test never runs 22000 rows.
}

#[test]
fn nearest_rank_quantiles_use_ceil_and_explicit_denominators() {
    assert_eq!(nearest_rank(&[], 50, 100), None);
    assert_eq!(nearest_rank(&[1, 2, 3], 50, 0), None);
    assert_eq!(nearest_rank(&[1, 2, 3], 50, 100), Some(2));
    assert_eq!(nearest_rank(&[1, 2, 3], 99, 100), Some(3));
    assert_eq!(nearest_rank(&[1, 2, 3], 999, 1000), Some(3));

    let hundred: Vec<u64> = (1..=100).collect();
    let q = quantiles(&hundred, "microseconds", "rows in class");
    assert_eq!(q.n, 100);
    assert_eq!(q.denominator, "rows in class");
    assert_eq!(q.min, Some(1));
    assert_eq!(q.p50, Some(50));
    assert_eq!(q.p95, Some(95));
    assert_eq!(q.p99, Some(99));
    assert_eq!(q.p99_9, Some(100));
    assert_eq!(q.max, Some(100));

    let thousand: Vec<u64> = (1..=1000).collect();
    let q = quantiles(&thousand, "count", "rows in class");
    assert_eq!(q.p99_9, Some(999));
    let empty = quantiles(&[], "microseconds", "rows in class");
    assert_eq!(empty.n, 0);
    assert_eq!(empty.denominator, "rows in class");
    assert_eq!((empty.min, empty.p50, empty.p95, empty.p99, empty.p99_9, empty.max), (None, None, None, None, None, None));
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hrt-cold-start-test-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp test directory");
    dir
}

fn cleanup(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
}

fn temp_outputs(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .expect("read temp dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".hrt-cold-start-"))
        .collect()
}

fn cli_args(jsonl: Option<&Path>, summary: Option<&Path>) -> Vec<String> {
    let mut out = args(&["--samples", "1", "--warmup", "0"]);
    if let Some(path) = jsonl {
        out.push("--jsonl".into());
        out.push(path.to_string_lossy().into_owned());
    }
    if let Some(path) = summary {
        out.push("--summary".into());
        out.push(path.to_string_lossy().into_owned());
    }
    out
}

#[test]
fn normalized_conflicting_output_paths_exit_two_before_running() {
    let dir = temp_dir("conflict");
    let target = dir.join("same.jsonl");
    let alias = dir.join(".").join("same.jsonl");
    assert_eq!(
        matrix::normalize_output_path(&target).unwrap(),
        matrix::normalize_output_path(&alias).unwrap(),
    );
    let error = run_cli(&cli_args(Some(&target), Some(&alias))).expect_err("same path must fail");
    assert_eq!(error.code, 2);
    assert!(error.message.contains("same output path"), "{}", error.message);
    assert!(!target.exists(), "conflicting paths must fail before any output is created");
    assert!(temp_outputs(&dir).is_empty());
    cleanup(&dir);
}

#[test]
fn missing_parent_and_directory_targets_fail_preflight_before_running() {
    let dir = temp_dir("preflight");
    let existing = dir.join("keep.jsonl");
    fs::write(&existing, "KEEP").unwrap();
    let missing = dir.join("missing").join("summary.json");
    let error = run_cli(&cli_args(Some(&existing), Some(&missing))).expect_err("missing parent must fail");
    assert_eq!(error.code, 2);
    assert!(error.message.contains("parent directory"), "{}", error.message);
    assert_eq!(fs::read_to_string(&existing).unwrap(), "KEEP", "preflight failure must preserve an existing target");
    assert!(!dir.join("missing").exists());
    assert!(temp_outputs(&dir).is_empty());

    let target_dir = dir.join("target-dir");
    fs::create_dir_all(&target_dir).unwrap();
    let error = run_cli(&cli_args(None, Some(&target_dir))).expect_err("directory target must fail");
    assert_eq!(error.code, 2);
    assert!(error.message.contains("is a directory"), "{}", error.message);
    assert!(target_dir.is_dir());
    assert!(temp_outputs(&dir).is_empty());
    cleanup(&dir);
}

#[test]
fn over_limit_cli_rejects_exit_two_without_running_the_matrix() {
    let error = run_cli(&args(&["--samples", "1000000", "--warmup", "0"])).expect_err("huge run must be rejected");
    assert_eq!(error.code, 2);
    assert!(error.message.contains("hard limit"), "{}", error.message);
    let error = run_cli(&args(&["--samples", "2000", "--warmup", "1"])).expect_err("over-cap run must be rejected");
    assert_eq!(error.code, 2);
    assert!(error.message.contains("per-case iteration limit"), "{}", error.message);
}

#[test]
fn atomic_output_replaces_existing_target_and_cleans_failed_temp() {
    let dir = temp_dir("atomic");
    let target = dir.join("out.jsonl");
    fs::write(&target, "OLD").unwrap();
    let options = Options { samples: 1, warmup: 0, jsonl: Some(target.clone()), summary: None };
    let (jsonl, summary) = prepare_outputs(&options).expect("preflight");
    assert!(summary.is_none());
    let output = jsonl.unwrap();
    let temp = output.temp().to_path_buf();
    assert!(temp.exists(), "preflight reserves a sibling temp file");
    output.write_temp(b"NEW\n").unwrap();
    output.commit().unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "NEW\n");
    assert!(!temp.exists());
    assert!(temp_outputs(&dir).is_empty());

    let blocked_target = dir.join("blocked.jsonl");
    let options = Options { samples: 1, warmup: 0, jsonl: Some(blocked_target.clone()), summary: None };
    let (jsonl, _) = prepare_outputs(&options).expect("preflight 2");
    let output = jsonl.unwrap();
    let temp = output.temp().to_path_buf();
    output.write_temp(b"DATA\n").unwrap();
    fs::create_dir(&blocked_target).unwrap();
    let error = output.commit().expect_err("renaming a file over a directory must fail");
    assert!(error.contains("atomically replace"), "{error}");
    assert!(blocked_target.is_dir(), "the failed rename leaves the existing target untouched");
    assert!(!temp.exists(), "the failed rename removes its temp file");
    assert!(temp_outputs(&dir).is_empty());
    cleanup(&dir);
}

#[test]
fn run_cli_streams_rows_and_summary_without_temp_leftovers() {
    let dir = temp_dir("runcli");
    let jsonl = dir.join("rows.jsonl");
    let summary = dir.join("summary.json");
    run_cli(&cli_args(Some(&jsonl), Some(&summary))).expect("small matrix run succeeds");
    let raw = fs::read_to_string(&jsonl).unwrap();
    assert_eq!(raw.lines().count(), 11, "one warm row per case");
    let first: serde_json::Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
    assert_eq!(first["schema"], ROW_SCHEMA);
    let summary_value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&summary).unwrap()).unwrap();
    assert_eq!(summary_value["schema"], SUMMARY_SCHEMA);
    assert_eq!(summary_value["total_rows"], 11);
    assert_eq!(summary_value["max_iterations_per_case"], 2_000);
    assert_eq!(summary_value["max_total_rows"], 22_000);
    assert_eq!(summary_value["failed"], false);
    assert!(temp_outputs(&dir).is_empty(), "committed outputs leave no temp files");
    cleanup(&dir);
}
