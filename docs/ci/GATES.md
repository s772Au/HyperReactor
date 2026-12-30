# Gates and admission

This page describes the proposed admission shape and exactly what is live today. The only live workflow at baseline was `.github/workflows/ci.yml`: one `core` job on `windows-latest`, triggered by PR/push/manual, with `cancel-in-progress: true` and a 35-minute timeout.

## 1. Local layers

`scripts/ci/gates.json` is the machine-readable manifest; `python scripts/ci/run_gate.py --layer <name>` runs each argv directly without shell concatenation, saves each step's raw log, parses libtest and Node summaries, and writes `<layer>-summary.json`/`.md` with platform, toolchain, SHA, dirty state, features, counts and timings. Some steps deliberately invoke an npm script, and the Linux Chromium step passes an env prefix directly; those wrapped tools may use their own shell. The zero-match protection is based on parsed counts (`expect_tests: true` requires at least one passed test), not on shell absence. There is no automatic retry.

| Layer | Where / when | Contents | Why here |
| --- | --- | --- | --- |
| `fast-windows` | First phase of Windows PR job | Diff-aware rustfmt ratchet; file+lint Clippy ratchet; five-branch example; all-targets compile; 11 contract/doc/ring targets (126 tests; covers 9 of the 13 primary contracts: contract_doc, contract_tg, contract_compat, contract_manage, contract_perm, contract_slots, contract_version, goal_contract, docs_model_routes; contract_delta/contract_registry/harness_contract stay in core-infra and kernel_contract in core-host, so fast+integration cover all 13); 3 synthetic Node files (40 tests) | Fast feedback on public contracts and compile without a browser or provider. Final paired observation: 206.41 s cold (includes unavoidable dependency/test build and Clippy) and 41.91 s warm on the same measured commit, 166 passed; see BASELINE.md §3. Requires Node/npm and Rust toolchain; some steps intentionally invoke npm scripts. |
| `integration-windows` | Second phase of the same Windows job, only after fast passes | `test:host` (lib + unified suites), `test:infra` (exact duplicate `host_recovery` removed), operator, recovery, desktop; security/ACL group; audit/privacy group; host-preroll/cache/archive/bridge group; tracked-diff clean check (`git diff --exit-code`; ignored artifacts excluded, untracked files are not inspected by this step) | The expensive tests still guard the PR; putting phases in one job lets them reuse the compile artifacts and stops before them on an early failure. |
| `fast-linux` | First phase of Linux job | Format ratchet, example, compile check, same 126 public contracts, synthetic Node | The Linux job currently needs PR #248's portability fixes; Clippy ratchet is baselined on Windows toolchain until a Linux baseline is accepted. |
| `integration-linux` | Second phase of Linux job | Same core, security, audit/privacy and host-media groups plus #248 draft's Linux checks (managed hash, w7 frames, Unix file URL, w0 shutdown) | Same applicable behaviour as Windows plus the platform-specific paths; browser-free. |
| `extended-windows` | Daily schedule or manual; not required for ordinary PRs | Release resident (13 pass/15 browser ignored), release Rust real-Chrome fixtures, all five browser JS files, and heavier runtime targets (`verify_video`, `macros`, `obs`, `verify_stream`, `host_parser`) | Costly release/browser/heavy checks are tracked without making every docs typo wait. Critical safety/contract checks stay in PR layers instead. |
| `extended-linux` | Astra/self-hosted runner with `/usr/bin/chromium`; never claimed on hosted ubuntu | Release resident, system-chromium Rust fixtures, `test:adapter:linux` | Reuses the PR #248 entries and Chromium channel; a missing browser is environment-blocked, not green. |

`fast` and `integration` are complementary on one platform: the complete required result is **fast + integration passing on the same commit**. They do not rerun each other's tests. The full gate is intentionally in one job per OS to avoid a second cold compile on a second runner; an early fast failure makes the check fail before heavy work, while a successful job runs both phases and publishes both summaries. Linux is a separate job because it is a separate platform, not because the same Windows tests are duplicated.

## 2. Proposed workflows (drafts, not live)

`scripts/ci/workflows/ci.yml`, `extended.yml` and `release.yml` are proposals. They are outside `.github/workflows/` because (a) major gate-policy/spend changes need maintainer confirmation and (b) the current gh token has no `workflow` scope. A maintainer can review and copy them; do not change `.github/workflows` silently.

### PR and main (`ci.yml`)

- Two jobs: `windows (fast + integration)` and `linux (fast + integration)`. Each runs the fast layer first and only then the complementary integration layer in the same workspace/target directory. Both upload `artifacts/ci` with 14-day retention. All actions are pinned commits and permissions are `contents: read`; no secrets, real accounts or paid endpoints are used.
- PR concurrency: `ci-pull_request-<ref>`, cancel only the superseded PR run. Main/manual runs use `ci-<event>-<sha>` and do **not** cancel an earlier main commit. This directly addresses the measured 61/100 cancelled main runs and 24-minute drought without a completed green. Cost: uncancelled runs consume more runner minutes until a merge queue exists; rollback is the old concurrency block.
- The Linux job is intentionally gated on PR #248 being merged. Do not activate it (or make it required) before that.

### Extended (`extended.yml`)

Daily at 03:17 UTC and manual. Never auto-retries. A failed extended step is recorded as a failure for triage; it is not a reason to merge an unrelated PR. Linux real-browser extensions are explicitly not claimed by the hosted schedule.

### Release (`release.yml`)

Manual dispatch requires the full 40-character candidate SHA; each job verifies `git rev-parse HEAD` equals it. Windows runs fast + integration + extended. Linux runs fast + integration on hosted ubuntu (after #248), and a complete Linux self-hosted job queues until a runner with `/usr/bin/chromium` exists. A release is not verified while a supported-platform job is missing/queued; attach the summaries and label any untested platform explicitly. No release is triggered by this repository change.

## 3. Merge admission: current facts and proposal

Verified 2026-12-30T16:08Z (00:08 +08):

- `repos/s772Au/HyperReactor/rules/branches/main` = `[]`; repository rulesets = `[]`; classic branch protection returns 404 **Branch not protected**.
- No required status checks, no required review, no merge queue. Merge commit, squash and rebase are all allowed; auto-merge is off, delete-branch-on-merge is off.
- Current workflow is the single Windows `core` check. Green `core` is useful evidence but currently advisory; nothing prevents a direct push or merge with a red/missing check.

**Proposed configuration for maintainer confirmation (do not enable automatically from this PR):**

1. Apply the reviewed `ci.yml` (after #248) and observe two clean runs on real PRs.
2. Enable a branch ruleset for `refs/heads/main`: block deletion and non-fast-forward; require `windows (fast + integration)` and `linux (fast + integration)`; require conversation resolution. Do not turn on a blanket “strict/up-to-date branch” rule without a merge queue: with ~1 main merge per few minutes it recreates the cancellation churn measured here.
3. Enable GitHub's **merge queue** for `main`; the draft already has `on: merge_group`. The queue tests the merge candidate with both required checks, so PRs do not need to be rebased for every main move. Once the queue consistently passes, decide whether post-merge push runs stay full (audit) or become a lightweight smoke; do not silently drop main validation. Note that the fmt diff ratchet compares `merge-base(origin/main, HEAD)` to the working tree, so on a clean `push main` run its scope is empty (the PR/merge-group run already checked those lines); a push run is not a full-repository format audit. Suggested business-hours queue concurrency/limits are a repository setting to agree with maintainers, not set by this PR.
4. Reviews: require at least one approving review for production, security, authorization, persistence or CI changes; dismiss stale approvals on new commits. With a single maintainer and no second reviewer this blocks merges, so record it as pending until a backup reviewer/CODEOWNERS set exists. Pure documentation still follows the same lightweight gate but needs no mechanical new test.
5. Keep the historic `core` context only if an applied workflow deliberately preserves that job name. The draft uses explicit new names so required checks cannot point at a job that no longer exists. After enabling, update the ruleset to the names actually shown in a successful PR run, then run one failing PR (intentional format/lint/contract case on a scratch branch) and one direct-push attempt to confirm enforcement; do not use main for that experiment.

### Impact, cost and rollback

- The proposed checks block merges until Windows fast+integration and Linux fast+integration pass; direct main pushes no longer bypass the ruleset. This is the intended quality boundary. Rollback: remove the two required contexts (or set the ruleset to disabled) and delete the merge-queue rule; no repository history is rewritten.
- Cost: the uncancelled per-SHA main runs are more runner minutes; the merge queue is the mechanism that reduces that duplication. Extended runs add release build time nightly; they are not required for ordinary PRs. Linux jobs only count once #248 is merged. All of this spend/ruleset changes need explicit maintainer approval; nothing in this change consumes paid APIs or changes repository secrets/permissions.

## 4. Release and platform honesty

- **Verified on the final measured code:** Windows x64 local fast-windows and integration-windows pass on commit `6259a826` (merge base `6adc2b3c`) with a fresh target (166 + 1,986 passed, 0 failed, 1 ignored). An earlier fresh-target validation on prior-main commit `0bee3063` also passed; upstream then advanced and the final measurement was redone. The proposed hosted workflows are drafts and have not run on GitHub-hosted runners; no hosted timing or pass is claimed. Upstream main was still moving after the measured merge base (`56ae105b`); PR checks on GitHub's merge ref are reported separately.
- **Linux is staged on #248 and was measured separately:** independent WSL2 Ubuntu 22.04.5 verification on the merged #248+governance tree (commit `857c9d82`, Rust 1.99.1, Chrome for Testing 159) got 13/13 `integration-linux` steps with 1,961 passed / 0 failed / 1 ignored, including the repaired w0 whitelist, and pre-merge `extended-linux` 3/3 (88 passed / 15 ignored). After merge, the real-browser `browser-rust` rerun failed two timing-sensitive fixtures under shared-host load and both passed individually on retry; `extended-linux` after merge is therefore **not claimed PASS**. Real Debian/GitHub-hosted Linux, distro Chromium and Linux Clippy are untested. A quiet self-hosted runner with Chromium is required for reliable browser extensions.
- **`extended-windows` is a proposed nightly layer and was not executed end-to-end on Windows here.** Its pieces were individually probed earlier: the five browser JS files (101 passed / 0 failed) and runtime-heavy targets (video, macros, observability, stream and parser) passed; `w6_context` is documented as an unselected residual flake and a separate probe hit its outer timeout. Local Windows Rust real-Chrome and release-resident were not run, so no pass is asserted for that layer. `extended-linux` pre-merge pass only establishes the command shape on a WSL2/CfT setup, not on a supported CI runner.
- Unknown/untested platform combinations stay explicitly listed in the release report. Hosted Linux without a browser jobs never run the real-browser layer and never claim it passed; the complete Linux release job waits for a labelled self-hosted runner. A failed extended run is recorded for triage, never automatically retried or weakened.
- The old Windows validation is preserved: same locked npm install, five-branch example, all-targets check, contract suites and the core tests. `host_recovery` now runs once instead of twice.
