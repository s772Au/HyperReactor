# Test inventory at the fixed baseline

Baseline: `0a0057311aa61c9f1e85b07cab210d910038b96a` (2026-12-30T15:41Z; local snapshot 23:59 +08). Scope: `kernel/tests`, `kernel/examples`, `kernel/src` unit tests, `browser/*.test.mjs`, `desktop/adapter.test.mjs`, `package.json`, `.github/workflows/ci.yml`, `kernel/Cargo.toml`. Static counts only; they do not imply runtime prerequisites are present. This complements the architecture baseline merged in #489; it does not repeat its dependency graph.

## Executable targets

| Item | Count | Evidence / note |
| --- | ---: | --- |
| Cargo targets | 203 | 1 lib, 1 bin, 33 examples, 168 integration-test targets (`cargo metadata --no-deps`). |
| Rust files under `kernel/tests` | 268 | 168 top-level targets + 100 helper/fixture files (96 contain tests). |
| Static `#[test]` markers | 3,083 | 2,850 direct + 233 in helper modules (recovery_process 197, fixtures/chrome* 17, trigger_wiring/rewind 4, notice_tests/handoff 15). Plus 80 lib unit tests and 57 embedded example tests. |
| `#[ignore]` cases | 45 | host_process 14, isolation_untrusted 14, programs 1, w6_context 1, chrome fixtures 5+10. 30 have no npm entry at all. |
| Windows + `--all-features` runnable static markers | 3,034 | 3,083 − 4 reverse-feature tests − 45 ignored; runtime prerequisites still apply. |
| CI selected targets | 34 / 168 | 30 via `npm test` plus 4 CI-only contract/ring targets. 20.2% of integration targets. |
| Named npm entries outside CI | 1 | `acceptance_strict` via optional `test:resident` / `test:browser` (complementary filters), plus `test:ring2` subset. |
| No CI or npm entry | 133 / 168 | 79.2%; includes all 72 w6_context, 70 security, 66 change_watch, 65 macros, 63 verify_video, 58 host_preroll and 43 managed_lifecycle tests. |
| Static markers actually selected by CI | 1,222 / 3,034 + 80 lib | 40.3% of non-lib runnable markers (1,302 including lib). |
| Required-features examples | 6 | history_probe, compare_context_policies, live_probe (sqlite), resident (ureq), browser, av_decision (browser-host). |

## Layers (primary execution surface)

| Layer | Cargo targets | Static markers | Ignored | Selected by the old CI | No entry at baseline |
| --- | ---: | ---: | ---: | ---: | ---: |
| unit (`--lib`) | 1 | 80 | 0 | 80 | — |
| contract (13 primaries) | 13 | 239 | 0 | 6 targets | 7 targets / 84 markers |
| module integration | 134 | 2,399 | 2 | 26 | 108 |
| process/e2e | 21 | 445 | 43 | 2 | 18 |
| browser JS (Node) | 5 files | 101 expanded tests | 0 default skip | 0 files | 5 |
| examples with embedded tests | 10 files | 57 | 0 | 6 files / 31 markers | 4 files / 26 markers |

Primary contract targets executed by old CI: contract_doc, contract_tg, contract_delta, contract_registry, harness_contract, kernel_contract. Not executed: contract_compat, contract_manage, contract_perm, contract_slots, contract_version, docs_model_routes, goal_contract. `recovery_operator_contract` is classified process/e2e and also had no entry. The #422 cold-start matrix, #412 hot-capture-edit tests and #498 phase-2 benchmark were reviewed and are not selected by `npm test`; #498 adds one target after this baseline is frozen.

## Feature, platform and external gates

- 22 targets are file-gated on `feature="sqlite"`; `isolation_untrusted` is file-gated on `cfg(windows)`. 120 direct markers have cfg gates; 69 directly and 96 in total are Windows-conditioned (29 ignored among them). Linux all-features therefore runs a strictly smaller set.
- Four `#[cfg(not(feature=…))]` tests (`active_vision:570`, `candidate_source:563`, `boost_ttl:1323`, `host_process:736`) are inactive under all-features and never exercised by current scripts. The supported default is equivalent to all-features; no minimal/feature-specific smoke existed in CI.
- The default `npm test` chain runs sequentially with `&&`; if `test:host` fails, later suites are never attempted. Only `test:host` and `test:infra` use `--no-fail-fast`.
- Browser Rust fixtures are in `acceptance_strict`: 13 non-ignored resident tests (11 process scenarios + 2 offline checks) and 15 ignored real-Chrome cases; `test:resident` and `test:browser` run complementary filters. `test:ring2` is one of the 15. Five `browser/*.test.mjs` files contain 101 tests (40 browser-free, 61 including real-browser/precheck after expansion); none were in CI or npm. `desktop/adapter.test.mjs` (13 tests) is in npm.
- External dependencies of unselected tests include real Chrome/Playwright, a host Node runtime, rustc/C++ compilation for managed/isolated workers, Windows isolation, procfs/pgrep and wall-clock scheduling. `cargo check` compiling them is not execution evidence.

## Duplicate execution and test debt

- **Exact duplicate removed:** `host_recovery` appeared in both `test:host` and `test:infra` with identical features, profile and thread count: 28 runnable markers ran twice in one `npm test`. It remains once in `test:host`; `test:infra` no longer lists it.
- No other exact target overlap existed. `acceptance_strict` resident/browser are disjoint filters; `ring2` is a focused subset and is not run alongside `browser` in these gates. Running a target in a different layer/platform for a stated reason is recorded in `scripts/ci/gates.json`, not counted as accidental duplication.
- **Fixture copies converged:** `correction_w2_device_menu.rs` duplicated the existing `support/w2_menu.rs` fixture (209 identical lines plus the intentionally different `drag` authorization entry). It now includes the shared fixture and keeps a device-only `DEVICE_TAIL`; all 9 test bodies/names are unchanged. `audit_journal_read_cli.rs` had two copies of the two-generation ten-record writer pattern; it now has shared in-file helpers with both callers' limits, time bases, tags, stats and append lifecycle preserved.
- **Flaky synchronization fixed:** under concurrent host load the baseline `trigger_wiring` target failed two context-edit tests because `run_round` returned while the asynchronous archive writer still owned the committed point; the bounded visibility wait in production is fail-closed (it refuses the edit rather than substituting data). The test helper now awaits archive writes before the next round. No production assertion or timeout was weakened; post-fix exact test 3/3 and the full target 2/2 passed. A separate `w6_context` archive-failure test also missed its 500 ms polling window in one unselected probe and passed alone; it is not wired into a gate and remains a documented residual risk rather than being hidden or retried to green.
- **Stale whitelist fixed (exposed by the new Linux gate):** main's panel projection whitelist grew to 46 fields in #437 (`kernel/src/obs/panel.rs`), while `kernel/tests/w0_process.rs` still expected its private 37-field copy. The old Windows suite never selected `w0_process`, so it stayed latent; the first Linux integration probe failed two deterministic whitelist assertions. The test copy is now the current 46-field set (with a sync comment); no production whitelist was changed. Windows `w0_process` passes 7/7 locally; Linux confirmation is in the Astra report.
- **Not consolidated on purpose:** the two archive_host item converters are independent oracle/implementation mirrors; security/privacy rules and contract matrices cover distinct boundaries; `recovery_process` helpers were already consolidated by merged #445 and were not duplicated in this work.

## How to recompute

```sh
cargo metadata --no-deps --format-version 1 --manifest-path kernel/Cargo.toml
rg -n '#\[(tokio::)?test\]|#\[ignore' kernel/tests | wc -l
rg --files browser -g '*.test.mjs'
python scripts/ci/run_gate.py --list
```

Counts here are static markers, not run results. Actual pass/fail/ignored counts and durations for each executed layer are in its `*-summary.json` and in [BASELINE.md](BASELINE.md).
