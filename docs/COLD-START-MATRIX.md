# Cold-start and missed-deadline matrix

This page documents a reproducible runner for the [ROADMAP characterization item](../ROADMAP.md#portability-and-performance) and the [starter task](../CONTRIBUTING.md#starter-tasks). The older [testing matrix](TESTING.md#cold-start-matrix) pins individual existing unit tests; this runner is an additional executable matrix that produces raw per-sample JSONL rows and a per-case summary from the real Host. It does not replace or weaken those tests.

- Runner: [`kernel/examples/cold_start_matrix.rs`](../kernel/examples/cold_start_matrix.rs)
- Independent regression: [`kernel/tests/cold_start_matrix.rs`](../kernel/tests/cold_start_matrix.rs)
- Checkpoint with counterexamples and evidence: [2026-12-30 cold-start matrix](checkpoints/2026-12-30-cold-start-matrix.md)

## Commands

From the repository root, after dependencies have been fetched once:

```sh
cargo test --locked --offline --all-features --manifest-path kernel/Cargo.toml --test cold_start_matrix
cargo run --locked --offline --all-features --manifest-path kernel/Cargo.toml --example cold_start_matrix -- --samples 200 --warmup 5 --jsonl cold-start-200.jsonl --summary cold-start-200.summary.json
cargo check --locked --offline --all-features --all-targets --manifest-path kernel/Cargo.toml
cargo check --locked --offline -p hyperreactor-kernel --no-default-features --manifest-path kernel/Cargo.toml
git diff --check
```

`--jsonl PATH` writes one JSON object per sample, streamed as each sample finishes; `--summary PATH` writes the summary JSON. With no `--summary` the summary is printed to stdout. `--samples` is the measured warm count per case (default 200, must be 1..=2000); `--warmup` is the pre-warmup cold count per case (default 5, 0..=2000); `warmup + samples` must be at most 2000 per case. `--samples 0`, negative/non-integer values, overflow, duplicate flags, unknown flags, missing values and over-limit requests are rejected with exit code 2 before any sample runs. Use `--help` for usage. Raw rows and summaries are local run artifacts and are not committed; the tables below are copied from the recorded 200-sample run.

## Output handling, resource bounds and exit codes

On Unix, `--jsonl` and `--summary` preserve native filename bytes, including
non-UTF-8 names. Two distinct names can look identical in a diagnostic.
Invalid text in an option name or numeric count gives exit code 2 before
any output is opened.

Before any sample runs, both output paths are made absolute and lexically normalized (`.`, `..` collapsed), and compared case-insensitively on Windows; `--jsonl` and `--summary` resolving to the same target is rejected with exit code 2 and no output is touched. Each output's parent directory must already exist and be a directory, the target must not be a directory, and a unique sibling temp file (`.hrt-cold-start-<pid>-<n>.tmp`) is created in that parent as a writability preflight. Rows are written one at a time through a `BufWriter` to the JSONL temp file and dropped; the summary is aggregated incrementally (only small per-class count maps and metric-value vectors are kept) and then written to its temp file. Both temp files are flushed and `sync_all`ed before `rename` atomically replaces the targets. If preflight, write, sync or rename fails, the temp file is removed, an existing target is left untouched by that failed write, and no half-written target is left behind.

Exit codes are explicit: `0` success; `2` invalid arguments, output path/conflict/preflight failure, or a request above the hard iteration cap (all before the matrix runs); `1` a row expectation failure or a runtime output write/sync/rename failure. The hard cap is 2000 iterations per case: 11 cases × 2000 = 22,000 rows maximum, about 20.3 MB of raw JSONL at the measured ~922 bytes/row, plus roughly 45 KB of summary; the streaming aggregator retains only the four per-class `u64` metric vectors (under ~1 MB at the cap). At the measured ~73–79 ms/row across the two 200-sample runs, a cap-sized run would still take roughly 27–29 minutes, so 10,000 samples per case (110,000 rows, far above the cap) is rejected rather than attempted.

## What runs

Every row constructs a fresh real `Host` with a `ManualClock` and a `RecordingDevice` (wrapped only to script capture timestamps or hold released replies). Model rounds use the real `ScriptedTransport`; the three view-publication cases configure no model transport (`deps.model` is left unset), so they exercise only the device/vision path. No browser, network, provider account, real model or real input is used. The runner itself calls no sleep; it drives `Host::step`, `Host::poll_device` at the same instant to drain synchronous device replies, and `thread::yield_now()` where real transport/encoder threads must finish. For the final-dispatch cases a thin `GatedTransport` wraps the real `ScriptedTransport`: it holds the scripted events until the chosen action instant so the freshness gate is tested at that virtual instant rather than racing the transport thread. The Host's own bounded readiness waits are unchanged.

The matrix covers six axes and eleven explicit cases:

| Case | Axis | Real-host condition and expected boundary | Host-clock metric |
| --- | --- | --- | --- |
| `cold_overdue_hold_snapshot` | nonzero clock + overdue periodic Trigger hold | `clock.start_us=6000000`, periodic LLM Trigger `first_ms=100`, `due_at=100000`; candidate listing held, then released at `+25 ms`; `candidate.published` precedes `trigger.fired`; one click applied; no abort/refusal | `hold_us=25000` |
| `cold_overdue_timeout_no_snapshot` | nonzero clock + overdue periodic Trigger timeout | same overdue Trigger with `tools.candidates.timeout_ms=200` and no snapshot; hold releases at `clock_start+200000`, nothing published, the model round is refused/closes; no round abort | `hold_us=200000` |
| `capture_started_after_deadline` | capture delay | periodic pre-roll trigger due at `11000000`; late capture reports `started_us=due+5000`; due instant is `LateCapture`, captured once more, late frames kept; block has 2 frames + 1 missing; due round aborts `NoObservation` | `capture_start_late_us=5000` |
| `capture_reply_late_same_tick` | late reply same tick | held last pre-roll reply captured at `due+1` is released and ingested at `due+235042`; `RoundAborted` with `NoObservation`, no `RoundAssembled`, no `FrameSelected`, no prepared image | `abort_after_due_us=235042` |
| `late_capture_no_recapture_stopped` | trigger stopped before late reply | trigger stops firing before the late reply arrives; no remedial capture (`3` captures), `FrameMissing` says `the late instant was not captured again` and keeps the instant for the next round; block has 2 frames + 1 missing | `capture_start_late_us=5000` |
| `dispatch_age_below` | frame age at final dispatch | staged 1 image captured at `t0=1200000`; block `max_age_ms=400`, validity `max_age_ms=500`; action at `t0+399999` is dispatched and applied | `frame_age_us=399999` |
| `dispatch_age_equal` | final dispatch exact limit | action at `t0+400000` (age equals 400 ms) is rejected `stale before dispatch`, never reaches the device | `frame_age_us=400000` |
| `dispatch_age_above` | final dispatch over limit | action at `t0+400001` is rejected `stale before dispatch`, never reaches the device | `frame_age_us=400001` |
| `publish_age_below` | view publication below limit | vision view captured at `1000000`, `max_age_ms=500`, decode starts at entry `1100000` and clock reads `1499999` at publication; accepted and published with age `499999` | `frame_age_us=499999` |
| `publish_age_equal` | view publication exact limit | publication clock reads `1500000` (age exactly 500 ms); accepted and published with age `500000` | `frame_age_us=500000` |
| `publish_age_above` | view publication over limit | `max_age_ms=300`; publication clock reads `1300001` (age `300001`); rejected `frame_expired`, nothing published | `frame_age_us=300001` |

Boundaries deliberately differ: view publication accepts the exact `max_age_ms` limit, while final dispatch treats the evidence deadline as exclusive and rejects at equality. The pre-roll late cases use the configured window (`11_000_000..`) and a 64×48 synthetic frame; the vision publication cases use a 200×150 view on an 800×600 scene.

## Row fields

Each JSONL row has schema `cold-start-matrix-row-v1` and these fields:

| Field | Meaning |
| --- | --- |
| `schema` | `cold-start-matrix-row-v1` |
| `case`, `axis` | Case id and the axis it exercises |
| `class` | `cold` for the first `--warmup` iterations of a case in this process; `warm` for the measured `--samples` iterations |
| `measured` | `true` only for `warm` rows |
| `iteration`, `run` | 0-based iteration across cold+warm for that case; 0-based index within its class |
| `clock_start_us` | Injected `ManualClock` start (virtual microseconds) |
| `due_at` | Primary timer due instant, or the stated delivery/validity boundary for that case (`null` if none) |
| `next_wake_us_initial` | `Host::next_wake_us()` after registration/first observation (`null` if no wake offer was captured) |
| `observations` | Case-specific accepted observations: candidate snapshots published, pre-roll frames stored (includes kept late frames), accepted vision views, or staged image evidence (1/0) |
| `rounds_started`, `rounds_completed`, `rounds_aborted` | Counts of `round.started`, `round.finished`, and `round.aborted` events for the sample |
| `opportunity_us` | Scheduled opportunity (`trigger.tick.opportunity_us` or round timeline) |
| `trigger_fired_us`, `trigger_fired_seq` | First matching `trigger.fired` event time/sequence |
| `candidate_published_us`, `candidate_published_seq` | First `candidate.published` event time/sequence, if any |
| `capture_start_us`, `capture_end_us` | Device capture report start/finish (or the late reply's reported `started_us`/`captured_us`); the staged dispatch cases have no device capture and leave these `null` |
| `observation_us` | Time of the publication/violation event for vision publication cases |
| `dispatch_us` | First `effect.dispatched` event time (only when an effect reached the device) |
| `commit_us` | First `round.committed` event time |
| `abort_us` | First `round.aborted` event time |
| `reject_us` | First `effect.rejected` event time |
| `frame_age_us` | Observation age at the boundary; `null` for cases that accept no frame at their boundary or measure another host-clock quantity |
| `outcome`, `reason` | Case-specific terminal label and the observed rejection/abort/missing reason (`null` when none) |
| `completed`, `aborted`, `failed` | `completed` is the case's expected target work completed; `aborted` is whether any `RoundAborted` occurred (both can be true when a due round aborts and a later partial block is prepared); `failed` is true when the example's real-host expectation check did not hold |
| `effect_rejected`, `frame_missing`, `vision_rejected`, `candidate_rejected`, `rejected` | Event counts; `rejected` is their sum |
| `steps` | `Host::step` calls in this sample (an operation count) |
| `wall_us` | Runner wall elapsed on `std::time::Instant`, including fresh Host construction, driving, `shutdown()` and drop |
| `virtual_metric`, `virtual_us` | Case-specific deterministic host-clock quantity named in the table above |

## Summary schema and quantiles

The summary JSON schema is `cold-start-matrix-summary-v1`. It contains top-level `samples`, `warmup`, `max_iterations_per_case`, `max_total_rows`, `total_rows`, `wall_elapsed_us`, `quantile_rule`, `clock_source`, `notes`, per-case `cold`/`warm` blocks, `totals`, `failed` and `failure_reasons`. Each class block has `rows`, `measured_rows`, `completed`, `aborted`, `failed`, `rejected_runs`, `rounds_started/completed/aborted`, rejection breakdowns, `outcomes` and `metrics` keyed by `wall_us`, `steps`, `frame_age_us` and `virtual_us`. Every metric carries its `n`, `unit`, `denominator`, `min`, `p50`, `p95`, `p99`, `p99_9` and `max`.

Quantiles are nearest rank without filtering or winsorizing: `sorted[ceil(numerator * n / denominator) - 1]`, with `p50 = 50/100`, `p95 = 95/100`, `p99 = 99/100`, `p99.9 = 999/1000`. Each metric's `n` is its actual contributing-row denominator: all rows in the class for `wall_us` and `steps`; rows with a present value for `frame_age_us` and `virtual_us`. Failed rows stay in denominators. With `n=5` cold rows, `ceil(0.95*5)=5`, so P95, P99, P99.9 and max coincide by the nearest-rank rule; this is not missing data.

## Recorded 200-sample run

Environment: Windows, Rust `rustc 1.99.0` / `cargo 1.99.0`, `--locked --offline --all-features`, branch `bench/cold-start-matrix-20261230`. Command: `cargo run --locked --offline --all-features --manifest-path kernel/Cargo.toml --example cold_start_matrix -- --samples 200 --warmup 5 --jsonl ... --summary ...`.

Run totals (post-fix rerun): `samples=200`, `warmup=5`, `total_rows=2255` (`cold_rows=55`, `warm_rows=2200`), `failed=0`, summary `wall_elapsed_us=163664551` (163.7 s; external stopwatch 163887 ms). Row-level totals: `completed=1435`, `aborted=615`, `rejected_runs=1435`, `rejected_events=3280`. The pre-fix 200-sample run recorded 178.5 s with identical row counts, outcomes, rejected counts and host-clock values; only wall/steps quantiles varied with machine and thread scheduling, confirming the fixes did not change the measured semantics. A row can count as both completed and aborted for `capture_started_after_deadline`/`late_capture_no_recapture_stopped` because the due round aborts while the late-capture block is still prepared with its `LateCapture` missing entry; the counts are not a partition of rows.

### Counts and outcomes (actual)

| Case | Cold rows | Warm rows | Completed C/W | Aborted C/W | Failed C/W | Rejected runs C/W | Rejected events C/W | Warm outcomes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `cold_overdue_hold_snapshot` | 5 | 200 | 5 / 200 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | snapshot_published_then_fired_click_applied=200 |
| `cold_overdue_timeout_no_snapshot` | 5 | 200 | 5 / 200 | 0 / 0 | 0 / 0 | 5 / 200 | 10 / 400 | bounded_hold_released_without_snapshot=200 |
| `capture_started_after_deadline` | 5 | 200 | 5 / 200 | 5 / 200 | 0 / 0 | 5 / 200 | 20 / 800 | late_capture_recaptured_next_round_kept=200 |
| `capture_reply_late_same_tick` | 5 | 200 | 0 / 0 | 5 / 200 | 0 / 0 | 5 / 200 | 15 / 600 | round_aborted_no_observation=200 |
| `late_capture_no_recapture_stopped` | 5 | 200 | 5 / 200 | 5 / 200 | 0 / 0 | 5 / 200 | 20 / 800 | late_capture_not_recaptured_trigger_stopped=200 |
| `dispatch_age_below` | 5 | 200 | 5 / 200 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | dispatched_applied=200 |
| `dispatch_age_equal` | 5 | 200 | 0 / 0 | 0 / 0 | 0 / 0 | 5 / 200 | 5 / 200 | rejected_stale_before_dispatch=200 |
| `dispatch_age_above` | 5 | 200 | 0 / 0 | 0 / 0 | 0 / 0 | 5 / 200 | 5 / 200 | rejected_stale_before_dispatch=200 |
| `publish_age_below` | 5 | 200 | 5 / 200 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | published=200 |
| `publish_age_equal` | 5 | 200 | 5 / 200 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | published=200 |
| `publish_age_above` | 5 | 200 | 0 / 0 | 0 / 0 | 0 / 0 | 5 / 200 | 5 / 200 | rejected_frame_expired=200 |

### Cold quantiles (n=5 per case)

| Case | n | wall_us P50 / P95 / P99 / P99.9 / max | steps P50 / P95 / P99 / P99.9 / max | host-clock metric (µs, constant) |
| --- | ---: | --- | --- | --- |
| `cold_overdue_hold_snapshot` | 5 | 50270 / 55276 / 55276 / 55276 / 55276 | 5 / 5 / 5 / 5 / 5 | hold_us=25000 |
| `cold_overdue_timeout_no_snapshot` | 5 | 76220 / 114660 / 114660 / 114660 / 114660 | 4 / 13 / 13 / 13 / 13 | hold_us=200000 |
| `capture_started_after_deadline` | 5 | 75380 / 192554 / 192554 / 192554 / 192554 | 109 / 111 / 111 / 111 / 111 | capture_start_late_us=5000 |
| `capture_reply_late_same_tick` | 5 | 69038 / 114509 / 114509 / 114509 / 114509 | 98 / 98 / 98 / 98 / 98 | abort_after_due_us=235042 |
| `late_capture_no_recapture_stopped` | 5 | 63632 / 64097 / 64097 / 64097 / 64097 | 109 / 109 / 109 / 109 / 109 | capture_start_late_us=5000 |
| `dispatch_age_below` | 5 | 50642 / 94628 / 94628 / 94628 / 94628 | 6 / 6 / 6 / 6 / 6 | frame_age_us=399999 |
| `dispatch_age_equal` | 5 | 55861 / 74478 / 74478 / 74478 / 74478 | 6 / 6 / 6 / 6 / 6 | frame_age_us=400000 |
| `dispatch_age_above` | 5 | 51518 / 58401 / 58401 / 58401 / 58401 | 6 / 6 / 6 / 6 / 6 | frame_age_us=400001 |
| `publish_age_below` | 5 | 52764 / 87063 / 87063 / 87063 / 87063 | 2 / 2 / 2 / 2 / 2 | frame_age_us=499999 |
| `publish_age_equal` | 5 | 50265 / 61942 / 61942 / 61942 / 61942 | 2 / 2 / 2 / 2 / 2 | frame_age_us=500000 |
| `publish_age_above` | 5 | 54482 / 65654 / 65654 / 65654 / 65654 | 2 / 2 / 2 / 2 / 2 | frame_age_us=300001 |

### Warm quantiles (n=200 per case)

| Case | n | wall_us P50 / P95 / P99 / P99.9 / max | steps P50 / P95 / P99 / P99.9 / max | host-clock metric (µs, constant) |
| --- | ---: | --- | --- | --- |
| `cold_overdue_hold_snapshot` | 200 | 56281 / 88910 / 144456 / 2075606 / 2075606 | 6 / 13 / 17 / 20 / 20 | hold_us=25000 |
| `cold_overdue_timeout_no_snapshot` | 200 | 76801 / 134438 / 165929 / 221490 / 221490 | 5 / 14 / 21 / 21 / 21 | hold_us=200000 |
| `capture_started_after_deadline` | 200 | 80444 / 140025 / 174775 / 299423 / 299423 | 109 / 110 / 111 / 113 / 113 | capture_start_late_us=5000 |
| `capture_reply_late_same_tick` | 200 | 65254 / 118961 / 205692 / 331960 / 331960 | 98 / 98 / 98 / 98 / 98 | abort_after_due_us=235042 |
| `late_capture_no_recapture_stopped` | 200 | 63603 / 86051 / 138774 / 176835 / 176835 | 109 / 109 / 109 / 115 / 115 | capture_start_late_us=5000 |
| `dispatch_age_below` | 200 | 54414 / 89791 / 144194 / 176710 / 176710 | 6 / 14 / 14 / 18 / 18 | frame_age_us=399999 |
| `dispatch_age_equal` | 200 | 56772 / 343687 / 660990 / 2181648 / 2181648 | 6 / 22 / 22 / 28 / 28 | frame_age_us=400000 |
| `dispatch_age_above` | 200 | 54631 / 83500 / 177879 / 190422 / 190422 | 6 / 11 / 12 / 18 / 18 | frame_age_us=400001 |
| `publish_age_below` | 200 | 49782 / 60286 / 80950 / 94561 / 94561 | 2 / 2 / 2 / 2 / 2 | frame_age_us=499999 |
| `publish_age_equal` | 200 | 49069 / 59700 / 71555 / 91148 / 91148 | 2 / 2 / 2 / 2 / 2 | frame_age_us=500000 |
| `publish_age_above` | 200 | 51211 / 66062 / 93270 / 2055732 / 2055732 | 2 / 2 / 2 / 2 / 2 | frame_age_us=300001 |

For `capture_started_after_deadline` and `late_capture_no_recapture_stopped` the `frame_age_us` summary metric has `n=200` and is constant at 250000 (the newest valid block frame is 250 ms before the due instant). For the two overdue-trigger cases and `capture_reply_late_same_tick` that metric has `n=0` and every quantile is `null` because the row leaves it absent; the dispatch and publication cases carry their boundary age in both `frame_age_us` and `virtual_us`. The host-clock `virtual_us` metric is present with `n=200` in every warm case.

## Reading and limits

This matrix is a deterministic, controllable-clock diagnostic. Host-clock values are virtual microseconds; the host-clock metrics are fixed boundary values, identical across every sample, and are not latency distributions. `steps` counts host `step` calls (the bounded same-instant retry loop needed to drain real threads without sleeps), so its variation is harness operation count. `wall_us` is offline runner wall time, including opening and closing a fresh ephemeral SQLite archive and real pump/encoder threads per sample; it varies with machine load and process caches and shows occasional multi-millisecond outliers. None of these numbers is an online latency, throughput or P99 performance claim, and no 1 ms research target is asserted here.

`cold` and `warm` here mean the first `--warmup` runs of each case in this process versus the measured `--samples` runs after warmup. Both classes still construct a fresh Host and replay the full cold-start scenario; this is a process-warm-up split, not a comparison against a warm Host.

Not covered by this matrix: real browser launch or Chrome/adapter startup offsets, real network or provider time-to-first-token, real model accounts, real desktop or OS input, real process startup and OS scheduler behavior, durable archive recovery, sustained mixed light/heavy load, long stability runs, memory/CPU usage, or request-assembly throughput. The 10,000-observation-per-configuration performance protocol in the ROADMAP is not met by design here: 10,000 samples per case is rejected by the 2000-iteration cap because 11×10,000 rows would be about 10 GB of JSONL and, at the measured ~73–79 ms/row, roughly 2.2–2.4 hours; it would still not establish an online claim. The cap-sized 22,000-row configuration is ~20.3 MB of JSONL and roughly 27–29 minutes at the same measured rate; it is a bounded ceiling, not a required run. The regression test and the 200-sample run are the evidence for the documented boundaries.
