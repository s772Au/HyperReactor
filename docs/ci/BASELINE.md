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
| `cargo clippy --locked --all-features --all-targets` | **755 warnings**, 290 file+lint keys, 75.7 s warm | Initial fixed 0a baseline with Rust 1.96.0. After merging upstream `ee198249` the clean main baseline is **757 warnings / 294 keys** (upstream PRs added two warnings/four keys before this branch merged). The committed `scripts/ci/clippy-baseline.json` is that 757/294 clean-main snapshot; the branch's own delta versus it is zero. Most common 0a codes: needless_borrow 126, collapsible_if 80, len_zero 37, too_many_arguments 33, type_complexity 33. |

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

The two failures in `test:infra` were `trigger_wiring::context_edit_applies_to_the_next_request_and_leaves_the_committed_branch_unchanged` and `trigger_wiring::context_edit_preserves_tool_pairs_or_keeps_the_unedited_prefix`. They are real fail-closed behaviour under load: the test helper returned when live rounds were empty while the asynchronous archive writer still owned the newly committed point; `context.edit` then refused because the point was not visible yet (production's bounded 50 ms visibility wait). The assertion that the first history unit is the edit did not get weakened. The helper now waits for archive writes to settle (matching other archive tests); before-fix logs and after-fix repeats are preserved. One unselected probe, `w6_context::a_failed_archive_write_is_explicit_and_never_substitutes_an_old_value`, also missed its 500 ms wall-polling window under load and passed in isolation; it is not wired into a gate and remains a documented residual flake risk.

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

## 3. Controlled final comparison

**PENDING.** This section will be replaced with the actual fresh-target baseline-vs-improved table on the final committed tree after independent review. It is intentionally not claimed as complete in this snapshot.

## 4. Interpretation and residual limits

- Faster feedback comes from failing fast, not from fewer required checks: the Windows job runs the fast layer first, then the heavy integration layer in the same target directory, so it avoids a second cold compile/test duplication. A successful warm full PR gate is about 6m53s here, and the fast layer alone is about 43 s once dependencies are built; cold time includes the unavoidable dependency/test compile and is measured separately.
- Coverage gains are concrete: 24 previously unexecuted Cargo integration targets (457 tests) join the Windows PR layers — 7 targets / 84 tests in `fast-windows` and 17 targets / 373 tests in `integration-windows` — and 40 browser-free Node tests join the fast layer. Linux integration adds the #248-specific checks only after its portability fixes; extended Windows adds release/browser/heavy tests. Remaining executable targets and 30 ignored cases without an npm entry are still listed in [TEST-INVENTORY.md](TEST-INVENTORY.md); this is not a claim of 100% test execution.
- Enabling the new Linux `w0_process` step exposed a real stale test whitelist on main (37 expected fields vs 46 in `obs/panel.rs` after #437); the test copy was synchronized and passes locally on Windows, with Linux confirmation in the Astra report. This is exactly the kind of latent, never-executed coverage gap the inventory predicted.
- The Clippy baseline is a snapshot with a specific Rust version; a newer toolchain can surface new lints and require a reviewed baseline refresh. Format ownership is line-based and conservative, not a substitute for periodic cleanup. Hosted GitHub runner timing may differ from this local x64 host and is not inferred from it.
- No paid provider, real account, real capture or private credential is used by any layer or by this investigation.
