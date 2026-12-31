# Measured CI baseline and improvements

All numbers are observations on a named commit/environment, not estimates. Raw logs and structured summaries live outside the repository in `.orchestrator/ci-governance/evidence/`; they are not committed because they contain host paths and large compiler output. This page records the reusable facts and limits.

## 1. Fixed baseline

- Commit: `0a0057311aa61c9f1e85b07cab210d910038b96a` (PR #499 merge). Baseline snapshot started 2026-12-30 23:41 +08; main later advanced during the investigation. The baseline is kept fixed rather than moving under the PR.
- Open PRs audited: #248, #445, #489, #492, #498 and neighbours. #489/#492/#498/#445 merged after review; #248 (Linux portability + CI draft), #422 and #412 remained open. Recovery helper dedup was already merged in #445 and was not rebuilt. #489's independent 34/168 Cargo-target coverage count matches our inventory.
- Windows host: Windows 11 Pro 10.0.26200 x64, AMD Ryzen 9 7940HX 16 cores/32 logical processors, 16 GB RAM, Rust/Cargo 1.96.0 (`x86_64-pc-windows-gnu`), Node 24.15.0, npm 11.12.1, Git 2.54.0. GNU toolchain/sqlite/native-tls per repository prerequisites. Free disk D: about 38 GB at start.
- GitHub hosted snapshot: baseline commit's `core` check run 52781254091 completed successfully on `windows-latest` in **561 s (9m21s)**; the runner's exact OS image and Rust version were not exposed. Step times: checkout 8 s, setup-node 5 s, npm ci 4 s, tool report 5 s, five-branch example 81 s, all-targets check 53 s, contract/ring 6 s, core suites 391 s, post 5 s.

### Cold build and quality debt (local)

| Measurement | Result | Conditions / evidence |
| --- | ---: | --- |
| Fresh-target five-branch example | 91.28 s | Empty `CARGO_TARGET_DIR`, registry pre-fetched, shared host was running other worklines' Cargo jobs; includes first dependency compile. |
| Following all-features/all-targets check | 54.34 s | Same target dir; `cargo check --locked --all-features --all-targets`. |
| Warm no-op check | 0.76 s | Immediate rerun, no source change. |
| Warm check after `kernel/src/lib.rs` mtime change | 13.10 s | Same target dir; not a full rebuild. |
| Target directory after full local baseline | 7.75 GB | Sum of target-dir files after the suite. |
| `cargo fmt --check` full repository | **fail**, 372 files / 12,217 diff hunks, 21.1 s | This is why a global fmt gate cannot be switched on immediately without a mass reformat; the new ratchet blocks only new debt. |
| `cargo clippy --locked --all-features --all-targets` | **755 warnings**, 290 file+lint keys, 75.7 s warm | Initial fixed 0a baseline with Rust 1.96.0. Clean main snapshots were re-measured on fresh targets as upstream moved: `ee198249` was **757 / 294**, `6adc2b3c` was **685 / 267**, `ad535da1` was **681 / 265**, and latest main `aeeed7fa` is **641 / 238** after upstream test-warning cleanup. The committed `scripts/ci/clippy-baseline.json` was refreshed on `4215710` to **705 warnings / 243 keys** with Rust 1.99.0 (§5); clean `48639bea` measured 704/242. After merging later upstream main `ef7c5b48`, clean-main and merged-branch measurements both gave **716 warnings / 249 keys** with Rust/Cargo 1.99.0; the baseline was explicitly refreshed to that reviewed upstream state (see §6). No branch-introduced warning was accepted. Early validation caught a transient audit `type_complexity` 4-vs-3 from the extracted helper (named `GenerationEvent`, returning it to baseline); the baseline was never loosened to hide new debt. Most common 0a codes: needless_borrow 126, collapsible_if 80, len_zero 37, too_many_arguments 33, type_complexity 33. |

### Local full baseline sequence (under recorded shared-host load)

Run from the clean baseline worktree with an isolated target directory. Other worklines' Cargo/rustc processes ran concurrently; wall times are therefore an upper-bound observation under contention, not a clean-runner benchmark. The harness printed a misleading `FAILED_STEPS=13` aggregate because of a PowerShell function return-capture bug; the per-step exit codes and raw logs show the only failing step was `npm-test-infra` (exit 101). The corrected structured summary is `evidence/baseline/summary-recomputed.json`.

| Step | Exit | Wall s | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: | ---: | ---: |
| npm ci (already populated node_modules from failed prior attempt) | 0 | 1.22 | — | — | — |
| cargo fetch (registry already warm) | 0 | 0.18 | — | — | — |
| five-branch example | 0 | 91.28 | — | — | — |
| all-targets compile check | 0 | 54.34 | — | — | — |
| contract_doc + contract_tg + ring_autonomy + regress_emission_time | 0 | 45.98 | 42 | 0 | 0 |
| `test:host` | 0 | 267.51 | 1,133 | 0 | 1 |
| `test:infra` | **101** | 205.29 | 475 | **2** | 0 |
| `test:operator` | 0 | 34.82 | 12 | 0 | 0 |
| `test:recovery` | 0 | 23.89 | 4 | 0 | 0 |
| `test:desktop` | 0 | 9.66 | 13 | 0 | 0 |
| `git diff --exit-code` | 0 | 0.36 | — | — | — |
| **Sum of recorded steps** (includes both warm checks in the table above) | — | **748.37** | — | — | — |

The two failures in `test:infra` were `trigger_wiring::context_edit_applies_to_the_next_request_and_leaves_the_committed_branch_unchanged` and `trigger_wiring::context_edit_preserves_tool_pairs_or_keeps_the_unedited_prefix`. They are real fail-closed behaviour under load: the old test host ran without a checkpoint, so the commit finished while its archive point was still being written and `context.edit` could refuse after the production 50 ms visibility wait. The first repair only waited after each round; independent review reproduced the same-round race under 24 CPU workers (2/8 and 1/6 failures). The final test-only fix uses durable archive+checkpoint staged publication for the four tests that expect an accepted edit: `publish_when_stored` finishes the round only after the point is visible. A 5 ms per-iteration pacing lets the 1 s logical publication window cover ~5 s of wall time under contention. Assertions and production code were not changed. After the fix, 24-worker runs passed preserves 6/6, applies 6/6 and full `trigger_wiring --test-threads=2` 55/55 twice (lead run: 8/8, 6/6, 55/55 twice). The two tests expecting refusal deliberately keep the asynchronous path. One unselected probe, `w6_context::a_failed_archive_write_is_explicit_and_never_substitutes_an_old_value`, also missed its 500 ms wall-polling window under load and passed in isolation; it is not wired into a gate and remains a documented residual flake risk.

### CI history and feedback delay (200-run window, T0 2026-12-30 15:47Z)

Raw anonymized run/job/step table: `evidence/history-runs.json`; full methods and caveats: `evidence/history-scout.md`.

| Measure | Observation |
| --- | --- |
| Last 100 main pushes | 39 success, 61 cancelled (latest runs still in progress excluded/resolved at snapshot) |
| Last 100 PR runs | 89 success, 7 cancelled, 4 failure (all 4 had **zero jobs**, fork runs superseded by same-repo rebases; not code/test failures) |
| Successful run duration | PR median 506 s, p90 ~590 s; push median 499 s, p90 ~574 s; overall median 502.5 s, p90 586 s, p95 595 s, max 615 s |
| Queue time | median 2–3 s, p90 4–7 s; almost all time is job execution |
| Cancellations | 68/68 cancelled runs in the window had a newer run in the same concurrency group before they ended, matching `cancel-in-progress: true`; 44 successors were themselves cancelled. Longest main chain 29 consecutive cancelled. |
| Green wait after a cancelled commit | push median 898 s (n=60), PR median 821 s (n=7) |
| Main green drought | 24 runs / about 24 minutes without a completed main green from 15:39:52Z to 16:04Z snapshot |
| Automatic reruns | none in this 200-run window. Full history: 6 `run_attempt=2` runs (1012 runs at snapshot), all first attempts failed in `Run the core test suites`; 5 later succeeded. No timed_out runs. |
| Protection | none: rules = [], classic 404, merge/squash/rebase all on, auto-merge off |

The history distinguishes environment/fork-run failures (zero jobs) from real test failures and cancellations. It cannot prove that a cancelled run would have passed or failed; no blind retry is added.

## 2. Provisional warm observation (pre-merge, not final evidence)

> **Status: provisional, superseded by the controlled run in §3.** These warm runs happened during implementation: the fast summary was captured before the checkpoint commit (`repo_commit_sha` 0a005731, dirty tree), the integration summary at `032ec64c`, and the final branch later merged upstream `ee198249`. They therefore must not be cited as one-commit final evidence. They are retained only to show the reason for the final re-measurement below.

The Fast and full integration layers are complementary. Warm means the shared target directory already held compiled dependencies from the preceding baseline/check runs; timing is wall time reported by `run_gate.py`, including per-step compile/link and test execution, not a synthetic benchmark. Raw summaries: `evidence/improved/fast-windows-warm/` and `.../integration-windows-warm/`.

| Step | Wall s | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: | ---: |
| fast: quality-fmt ratchet | 0.71 | — | — | — |
| fast: quality-clippy ratchet | 3.70 | — | — | — |
| fast: five-branch example | 6.35 | — | — | — |
| fast: all-targets compile check | 4.16 | — | — | — |
| fast: 11 contract/ring targets | 25.23 | 126 | 0 | 0 |
| fast: 3 synthetic Node files | 1.67 | 40 | 0 | 0 |
| **fast total** | **42.89** | **166** | **0** | **0** |
| integration: core-host | 156.51 | 1,133 | 0 | 1 |
| integration: core-infra (host_recovery duplicate removed) | 102.12 | 449 | 0 | 0 |
| integration: core-operator | 20.42 | 12 | 0 | 0 |
| integration: core-recovery | 3.14 | 4 | 0 | 0 |
| integration: core-desktop | 3.59 | 13 | 0 | 0 |
| integration: security-contracts | 40.51 | 126 | 0 | 0 |
| integration: audit-privacy | 21.19 | 69 | 0 | 0 |
| integration: host-media | 21.48 | 178 | 0 | 0 |
| integration: tracked-diff clean check | 0.08 | — | — | — |
| **integration total** | **370.48** | **1,984** | **0** | **1** |
| **fast + integration** | **413.37 (6m53s)** | **2,150** | **0** | **1** |

Notes: `core-infra` dropped from 477 executed markers (475 pass + 2 failed under load) to 449 because the exact duplicate `host_recovery` (28 markers) was removed; after the synchronization fix all remaining tests pass. The 497 additional executed markers/cases compared with the old suite are 84 new contract tests, 126 security/ACL, 69 audit/privacy, 178 host/media and 40 synthetic Node tests (126 fast contracts include the old 42 contract/ring tests, so the new contract contribution is 84). `test:host` baseline mean under load was 267 s vs 156 s warm, reflecting both host contention and warm artifacts; a cold controlled rerun is recorded below after completion.

## 3. Controlled final comparison (pre-supplemental tree)

**Scope note:** this paired cold benchmark was measured on `6259a826852b6f3408e6b856fcc1485acf5047d9`, before the x86-64 supplemental work. It is historical evidence for the layered gate and its cold-start timing; the supplemental tree adds shared IPC/platform suites, Windows managed lifecycle and Linux-specific checks and is validated separately in [X64-MATRIX.md](X64-MATRIX.md). This section is not a claim that the old counts or timings still describe the final branch.

Paired fresh-target runs on the same Windows 11 host/toolchain (Rust/Cargo 1.96.0, Node 24.15.0, npm 11.12.1), each from a clean worktree with an empty `CARGO_TARGET_DIR`. Baseline is fixed `0a0057311aa61c9f1e85b07cab210d910038b96a`; improved is `6259a826852b6f3408e6b856fcc1485acf5047d9` (upstream-main merge at `6adc2b3c` + refreshed Clippy baseline). Both summaries record `working_tree_dirty=false`. A 10 s sampler recorded the shared host's load during each window (`evidence/final/load-samples-baseline2.csv`, `load-samples-latest.csv`):

- baseline rerun: 43 samples, median **62%**, mean 56.1%, 34.9% at >=80%, free RAM min 1,249 MB, maxima 5 top-level Cargo / 50 rustc;
- improved: 55 samples, median **76%**, mean 68.8%, 41.8% at >=80%, free RAM min 1,896 MB, maxima 4 Cargo / 31 rustc.

The improved run actually saw somewhat heavier CPU load (higher mean and a larger share of >=80% samples), though both windows varied because other worklines shared the host. These are contended-host wall-clock observations, not isolated-runner or GitHub-hosted benchmarks. Raw summaries/logs: `evidence/final/baseline-cold-v2/`, `evidence/final/improved-latest-cold/`, `evidence/final/improved-latest-warm/`.

### Baseline: old procedure, fixed 0a, fresh target (paired rerun)

| Step | Wall s | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: | ---: |
| npm ci | 1.65 | — | — | — |
| five-branch example | 77.86 | — | — | — |
| all-targets compile check | 47.63 | — | — | — |
| warm no-op check | 0.56 | — | — | — |
| touch `lib.rs` mtime (content unchanged) | 0.12 | — | — | — |
| warm incremental check after touch | 12.67 | — | — | — |
| contract/ring 4 targets | 20.48 | 42 | 0 | 0 |
| `test:host` | 220.71 | 1,133 | 0 | 1 |
| `test:infra` (including duplicate `host_recovery`) | 102.75 | 477 | 0 | 0 |
| `test:operator` | 26.73 | 12 | 0 | 0 |
| `test:recovery` | 12.87 | 4 | 0 | 0 |
| `test:desktop` | 7.13 | 13 | 0 | 0 |
| `git diff --exit-code` | 0.22 | — | — | — |
| **Baseline total** | **533.35 (8m53s)** | **1,681** | **0** | **1** |

Runner active time excluding the caller-run `npm ci` was 531.70 s. An earlier reading (`evidence/final/baseline-cold/`, 796.40 s) was taken under much heavier load and is not used for the paired conclusion. The controlled rerun confirms all 13 steps pass on the repaired old-procedure suite, while it still counts the exact duplicate `host_recovery` markers.

### Improved: final measured tree, fresh target for fast + integration

`npm ci` ran outside the runner (same lockfile, existing cache/node_modules): **5.17 s**. The runner executed `fast-windows` and, only after it passed, `integration-windows` in the same fresh target.

| Fast step | Wall s | Count | | Integration step | Wall s | Count |
| --- | ---: | --- | --- | --- | ---: | --- |
| quality-fmt ratchet | 1.50 | pass | | core-host | 202.38 | 1,127 pass / 1 ignored |
| quality-clippy ratchet | 78.01 | pass (682/265) | | core-infra (deduplicated) | 124.06 | 456 pass |
| five-branch example | 63.24 | — | | core-operator | 26.14 | 12 pass |
| all-targets compile check | 40.79 | — | | core-recovery | 8.05 | 4 pass |
| 11 contract/doc/ring targets | 19.80 | 126 pass | | core-desktop | 7.37 | 13 pass |
| 3 synthetic Node files | 0.30 | 40 pass | | security-contracts | 26.13 | 126 pass |
| | | | | audit-privacy | 25.81 | 70 pass |
| | | | | host-media | 27.11 | 178 pass |
| | | | | clean-tree (`git diff --exit-code`) | 0.26 | pass |
| **fast total** | **206.41 (3m26s)** | **166 pass / 0 failed / 0 ignored** | | **integration total** | **447.89 (7m28s)** | **1,986 pass / 0 failed / 1 ignored** |

- **Full PR result:** 206.41 + 447.89 = **654.29 s runner active**, or **659.47 s (10m59s)** including `npm ci` 5.17 s. Baseline was 531.70 s runner active / 533.35 s including `npm ci` 1.65 s. The new full gate therefore takes **126.12 s longer (+23.7%)** than the old procedure in this paired observation — the price of **2,152 passing markers vs 1,681 (+471)**, still 0 failed and the same 1 ignored (`w6_context`). The added cases are +84 contract tests in fast, +126 security, +70 audit/privacy, +178 host/media, +40 synthetic Node tests; relative to the fixed 0a counts, core-host is -6 and core-infra is net -21 after removing the 28-marker `host_recovery` duplicate; upstream consolidation/warning cleanup contributes core-host -6 and core-infra +7. This run is not claimed to be faster end-to-end.
- **Fast feedback:** the cold fast layer is **206.41 s (3m26s)**, 38.7% of the old procedure's paired full time. On the warmed target immediately after the cold run, fast-windows on the same commit took **41.91 s** with the same 166 passed (fmt 2.32, clippy 7.88, demo 4.46, check 4.27, contracts 21.33, synthetic Node 0.83). Warm state comes from the preceding cold run; full warm integration was not re-measured on this commit. The benefit is earlier failure feedback and wider coverage, not lower total cold runtime.
- **Evidence commit boundary:** the measured commit is `6259a826` (clean). A documentation-only commit follows to record these results; executable files remain identical to the measured tree. Upstream `origin/main` was still moving (it reached `56ae105b` while this run executed); this measurement is tied to the recorded merge base `6adc2b3c`. PR checks on GitHub run against GitHub's merge ref and are reported separately; no hosted timing for the proposed new workflow is claimed.

### Linux verification (separate environment, reported honestly)

An independent WSL2 Ubuntu 22.04.5 run used verification tree `857c9d82` = PR #248 head `521315e2` merged with behavioral fix `c52e1a54` (based on earlier main `ee198249`; the later upstream merges and Clippy refresh were not rerun on Linux). Environment: 4 vCPU/7.8 GiB, Rust/Cargo 1.99.1 (not 1.96.0), Node 24.24.0, Python 3.10.12, `/usr/bin/chromium` pointing to Chrome for Testing 159.0.8154.112. Full report: outside-repo `reviews/astra-linux-report.md`.

- Cold offline `cargo check --locked --all-features --all-targets`: 71.97 s; warm no-op 3.27 s; touch-lib incremental 20.96 s; target 744 MB -> 1.4 GB. `fast-linux` build/check/126 contracts/40 synthetic tests pass (demo 69.41 s, check 6.48 s, contracts 18.80 s, Node 0.69 s; 166 passed). Its fmt step saw 63 lines in #248's files because the verification tree's `origin/main` does not yet contain #248; on a simulated candidate main including #248 the same 3 files / 77 changed lines pass with zero debt. This is a pre-merge-base effect, not relaxed formatting.
- Merged `integration-linux` on `857c9d82`: **13/13 steps pass, 1,961 passed / 0 failed / 1 ignored**, runner 454.23 s. Enabling `w0_process` exposed a real stale main test whitelist (37 fields vs 46 in `obs/panel.rs` after #437); synchronizing the test copy fixed it, Windows 7/7 and Linux 8/8 pass. Clean-tree passes.
- `extended-linux` before merge on `521315e2`: 3/3 passed (88 passed / 15 ignored, 716 s runner): release-resident 13/15 ignored, browser-rust 15/15 with CfT, browser-js 60/60. After merge on `857c9d82` with the final manifest, `browser-rust` **failed two timing-sensitive fixtures** (13 passed / 2 failed: unidentified click missed the first frame; P03 stopped-key scene was not captured) under highly variable shared-host load; both failed tests passed again when rerun individually, browser-js alone passed 60/60, and captured evidence shows the title/frame races rather than an assertion change. c52 did not touch source, acceptance fixtures or Chrome code. **We do not claim post-merge extended-linux PASS**: the real-browser extension is timing-sensitive on shared WSL2 and belongs on a quiet self-hosted runner. No test was weakened or hidden.
- **Pre-supplemental scope (historical):** at the time of this §2 measurement, not verified here were real Debian or GitHub-hosted Linux, distro Chromium, Rust 1.96 Clippy on Linux, and `verify-linux-portability.sh` entries not in the runner manifest. The later supplemental work recorded in [X64-MATRIX.md](X64-MATRIX.md) independently observed a Debian 12 guest VM with distro Chromium 156 and a WSL2 run on updated commits; GitHub-hosted Linux, bare-metal Debian and Linux Clippy remain unverified. Those new observations are not retroactively attributed to `857c9d82`.

## 4. Interpretation and residual limits

- The gain is **fast feedback plus broader coverage**, not a claim of lower full cold runtime. The pre-supplemental paired cold full gate on `6259a826` takes 659.47 s vs the old procedure's 533.35 s (+126.12 s, +23.7%) while running 2,152 passing markers instead of 1,681 (+471), with 0 failures on both. Current final merged counts (2306 Windows passed across 20 steps; 2218 WSL fast+integration passed markers) for Windows `8a59122c` and WSL verification `af873783`; pre-merge-base `52579153`/`4226e89a` counts were 2267 and 2179 and exact SHAs are in [X64-MATRIX.md](X64-MATRIX.md). The fast layer alone returns in 206.41 s cold (41.91 s warm) instead of waiting for the old whole job; the Windows job runs it first and stops before heavy work on an early failure. Both phases share one target directory, so a successful job avoids a second cold build.
- Coverage gains are concrete: 24 previously unexecuted Cargo integration targets (457 tests) join the Windows PR layers — 7 targets / 84 tests in `fast-windows` and 17 targets / 373 tests in `integration-windows` — and 40 browser-free Node tests join the fast layer. Linux integration adds the #248-specific checks only after its portability fixes; extended Windows adds release/browser/heavy tests. Remaining executable targets and 30 ignored cases without an npm entry are still listed in [TEST-INVENTORY.md](TEST-INVENTORY.md); this is not a claim of 100% test execution.
- Enabling the new Linux `w0_process` step exposed a real stale test whitelist on main (37 expected fields vs 46 in `obs/panel.rs` after #437); the test copy was synchronized and now passes Windows 7/7 and Linux 8/8. This is exactly the kind of latent, never-executed coverage gap the inventory predicted. The Linux PR layer remains staged on #248; it is not claimed live before that dependency merges.
- The Clippy baseline is a snapshot with a specific Rust version and upstream state; it was re-measured on each clean main (ee198 757/294, 6adc 685/267, ad535 681/265, aeeed7 641/238 on Rust 1.96.0, and 4215710 705/243 on Rust 1.99.0 in §5). The supplemental branch on `48639bea` measured 704/242 with Rust 1.99.0; after merging upstream `ef7c5b48`, both clean main and the merged branch measured 716/249 and the baseline was explicitly refreshed to that upstream state (§6), with no branch-introduced warning accepted. Fresh-target validation caught real branch-introduced / moved warnings; they were fixed in source (type alias + consumer imports) and the baseline was never loosened to hide new debt. Format ownership is line-based and conservative, not a substitute for periodic cleanup. Hosted GitHub runner timing may differ from this local x64 host and is not inferred from it.
- Remaining test hazard: `w6_context::a_failed_archive_write_is_explicit_and_never_substitutes_an_old_value` is not in any gate and still has a wall-clock polling window that failed once under extreme load and passed isolated. The `trigger_wiring` race is fixed and stress-tested as described in §2/§3. Extended browser fixtures are also timing-sensitive on a loaded shared Linux host; a failed extended run stays a failure for triage, never an automatic retry.
- No paid provider, real account, real capture or private credential is used by any layer or by this investigation.

## 5. Clippy baseline refresh — 4215710 / Rust 1.99.0 (2026-12-31)

Measured on 2026-12-31 (+08:00) in a clean temporary worktree on branch `convergence/clippy-baseline-refresh-r2` (tracking `origin/main`) at commit `421571060c91616b935e0c82bb0b42ff0ea915fb`. This main includes #567 (`aeeed7f`, removed `never_loop` and 3 example warnings) and #571 (`4215710`, restored macro-call-site attribution). No production or test code and no `.github/workflows` file was changed; the only functional tree change is `scripts/ci/clippy-baseline.json`.

Environment: Windows 11 Pro 10.0.26300 x64; rustc 1.99.0 (b940084d7 2026-09-28) (Rev2, Built by MSYS2 project); cargo 1.99.0 (5f94df478 2026-08-27) (Rev2, Built by MSYS2 project); Python 3.13.15; a shared CARGO_TARGET_DIR outside the worktree. Wall times below are local observations under shared-target contention, not clean-runner or hosted benchmarks.

The previous committed baseline (blob `78ed2afc54bb08dcb5940b133a51131dd91d4dbe`, measured on `6adc2b3c` with Rust 1.96.0: 685 warnings / 267 keys) is retained as history. The newly committed baseline is `4215710` / Rust 1.99.0: **705 warnings / 243 file+lint keys** (blob `d0974f820a1988cd06b4477f2048fa4237e8e857`).

| Run | Command | Exit | Wall | Result |
| --- | --- | ---: | ---: | --- |
| pre-refresh comparison | `python scripts/ci/quality_gate.py clippy --capture artifacts/ci/clippy.jsonl --json artifacts/ci/clippy-report.json` | cargo 0 / gate 1 (expected new debt) | 67.99 s | 705 warnings / 243 keys; counted 705, unattributed 0, ignored_non_repo 0, invalid_json_lines 0; vs old baseline +82 warnings across 17 keys and -62 warnings across 40 keys |
| explicit refresh | `python scripts/ci/quality_gate.py clippy --update-baseline --capture artifacts/ci/clippy-update.jsonl --json artifacts/ci/clippy-update-report.json` | 0 | 36.22 s | wrote baseline: 705 warnings / 243 keys, rustc/cargo 1.99.0 |
| post-refresh verification | `python scripts/ci/quality_gate.py clippy --capture artifacts/ci/clippy.jsonl --json artifacts/ci/clippy-report.json` | 0 (PASS) | 1.37 s (warm) | 705 warnings / 243 keys; `increases`/`decreases` empty, rustc/cargo match, report counts equal baseline |
| CI unit tests | `PYTHONDONTWRITEBYTECODE=1 python -m unittest discover -s scripts/ci/tests -p 'test_*.py'` | 0 | 51.24 s | 49 tests OK |
| whitespace check | `git diff --check` | 0 | — | clean |

### Why the increase was accepted

- The +82 warnings are only three Rust 1.99 lints, all on pre-existing lines: `clippy::chunks_exact_to_as_chunks` +78 across 15 keys, `clippy::needless_late_init` +2 in `kernel/src/media/encode.rs`, and `clippy::question_mark` +2 in `kernel/src/triggers.rs` (2→4; `host/mod.rs` and `security/redact.rs` stay at 2 each). No increase key exists outside these three lints.
- The capture contains 88 raw warning records for these three lints (78 chunks + 2 late_init + 8 question_mark; question_mark includes duplicate target occurrences, with equal baseline counts for `host/mod.rs` and `security/redact.rs`). They resolve to 59 unique file+line+column spans. `git blame` places every one of the 59 spans in commits before `6adc2b3`, and each warned line's exact current text already existed in the `6adc2b3` file. Fourteen of the 16 involved files are unchanged since `6adc2b3`; `kernel/src/host/preroll.rs` (#512/#549) and `kernel/tests/verify_video.rs` (#512/#544/#557) changed only around lines that already existed. Relative to the earlier `1c3b4c9` Rust 1.99 diagnostic capture, the warnings for these three lints are identical except five `verify_video.rs` line numbers shifted by +2 lines after #557 cleanup.
- The -62 warnings across 40 keys are explained too: `clippy::nonminimal_bool` -17 across 10 keys (all 10 files unchanged since `6adc2b3`; Rust 1.99 no longer emits these) and reviewed test-cleanup removals -45 across 30 keys in `kernel/tests` (`dead_code` -14, `unused_imports` -12, `unused_variables` -11, `unused_mut` -7, `unused_assignments` -1) from already merged cleanup/migration PRs (#534, #557, and earlier #544/#545 fixture work). Net change is +20 warnings and -24 keys.
- Required regression checks hold: `evaluate_rsi_rounds.rs` contributes 0 warnings and 0 keys; no `kernel/library/...` pseudo key exists and `ignored_non_repo` is 0; `kernel/tests/host_program.rs|clippy::cloned_ref_to_slice_refs` is back at 2 (the two std-macro primary spans now follow expansion call sites `tests/host_program.rs:1001` and `1270`).
- Decision: the baseline was refreshed explicitly because every increase is pre-existing code newly flagged by the Rust 1.99 toolchain and every decrease is toolchain behavior or reviewed test cleanup. It was not refreshed merely to make the gate green. The 78 `chunks_exact_to_as_chunks`, 2 `needless_late_init` and 2 `question_mark` warnings remain recorded baseline debt for deliberate follow-up cleanup; an explicit future refresh can lower them. A different rustc still prints a warning and requires explicit review/refresh.

Residual limits: Rust 1.96.0 was not available locally (no rustup), so the old 685/267 snapshot was not re-measured on 1.96; the toolchain attribution rests on the pre-existing blamed lines and on these lint keys being absent from the 1.96 baseline. Only local Windows x64 was measured; GitHub-hosted workflows, Linux Clippy and the full `run_gate.py fast-windows` were not run. Counts follow the existing gate semantics (one count per compiler warning message, so repeated target compilation is counted as before). Raw captures and reports live in ignored `artifacts/ci/` and are not committed.

## 6. Merge-drift baseline refresh — upstream ef7c5b48 (2026-12-31)

After the supplemental branch rebased on `48639bea` was found to conflict with the advancing main's `package.json`, upstream main `ef7c5b4813b435d8f3fd84c0d9530ef415274b43` was merged into the branch (`0fac369c`); package scripts were unioned (upstream additions kept, our `test:adapter`, `test:platform` and extended test chain retained). Gates were then re-run with Rust/Cargo 1.99.0.

The merge brought upstream warnings that post-dated the `4215710` baselines. Attribution was checked on a clean checkout of `ef7c5b48` with the same toolchain:

- **Clippy:** 716 warnings / 249 keys on both clean main and the merged branch, versus the old 705/243 baseline. Eight pre-existing upstream keys accounted for the delta: `kernel/examples/cold_start_matrix.rs` (`chunks_exact_to_as_chunks` +2, `new_without_default` +1, `useless_conversion` +2), `kernel/src/host/mod.rs` (`too_many_arguments` +2), `kernel/src/tools.rs` (`too_many_arguments` +2), `kernel/src/voice.rs` (`too_many_arguments` +2), `kernel/tests/direct_macro.rs` (`useless_vec` +1), and `kernel/tests/dynamic_capture_edit.rs` (`chunks_exact_to_as_chunks` +1). One prior `useless_vec` and one `unused_variables` disappeared. The merged branch had no additional keys. The baseline was explicitly refreshed from the clean-main capture (`evidence/xplatform/cleanup/clippy-clean-main-ef7c.json`); no lint was allowed or suppressed.
- **Complexity:** production scope changed from 147/73 (on `4215710`/`48639bea`, Rust 1.99.0) to **149 warnings / 73 keys** on clean `ef7c5b48`, because two existing keys each rose 10 -> 11 `too_many_lines`: `kernel/src/host/macro_host.rs` and `kernel/src/host/mod.rs`. No new key appeared and the branch added none. The baseline was refreshed only from that clean-main measurement; thresholds unchanged; the gate warns to simplify functions instead of using allow attributes, and this refresh is an explicit upstream-debt acceptance recorded here for maintainer review.

Regression evidence for the refreshed baselines is the clean merged commit `8a59122c`: Windows fast-windows passed all 8 tool/test steps with Clippy 716/249 and complexity 149/73; integration-windows passed 2139/0 failed/1 ignored; WSL verification `af873783` passed fast subset 167/0/0 and integration 2051/0/1. The Debian independent result on `4226e89a` predates this merge-drift commit and is not relabelled.
