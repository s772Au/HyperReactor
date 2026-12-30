# Contributing to HyperReactor

A small, reproducible failure is a useful contribution. English and Chinese are both welcome. 欢迎使用中文提交问题、复现步骤和改进方案。

## From clone to first change

```sh
git clone https://github.com/s772Au/HyperReactor.git
cd HyperReactor
cargo run --locked --manifest-path kernel/Cargo.toml --example tg_demo
```

Expect five independent branches. Use a recent stable Rust toolchain with a C/C++ compiler for bundled SQLite. Install Node.js 24 for the npm scripts and adapter fixtures. Run `npm ci` in the repository root. No provider account is needed.

Fork the repository, create a branch and keep the first change focused. For a failure report, include the revision, operating system, toolchain, exact command, expected result and earliest divergence. Use synthetic inputs. See [security reporting](SECURITY.md) for sensitive issues.

## Starter tasks

Read the [shared scenario](ROADMAP.md#one-scenario-for-contributors) and check open pull requests before choosing an interface. A small contribution can demonstrate one boundary, such as a stale frame after a browser switch or an unsupported image on a text-only route. Include the caller and the observable result.

| Task | Where to start | Evidence that would help |
| --- | --- | --- |
| Document one request from event to receipt | [Host](kernel/src/host/mod.rs), [browser test](kernel/tests/fixtures/chrome.rs) | A sequence diagram tied to the actual event names, including a refusal |
| Exercise the pure-macro worker | [Ring tests](kernel/tests/ring_autonomy.rs) | A small case where a grant is withdrawn while work is queued and the device receives no new effect |
| Characterize cold start | [Local fixture](browser/check-reaction.html), [capture logic](kernel/src/host/preroll.rs) | A matrix of nonzero clocks, capture delay, frame age and missed deadlines |
| Compare two context policies | [Request cache](kernel/src/request_cache.rs) | A test comparing the next request and the earlier branch, with no live provider traffic |
| Improve the bilingual guide | [Documentation index](docs/README.md) | One verified example with exact commands and the expected result on a clean checkout |

## Before opening a pull request

1. Describe what changes for a user and which behavior must stay unchanged. Link the relevant [design principle](docs/PHILOSOPHY.md) if the tradeoff spans modules.
2. Run focused tests and `npm test`. Use [the testing guide](docs/TESTING.md) to choose process and browser checks; use the [layered CI gates](docs/ci/README.md) (`python scripts/ci/run_gate.py --layer fast-windows`, then `integration-windows`) to see per-step counts, durations and failures without `&&` short-circuiting. State which were run, which were skipped and why.
3. Show a counterexample or regression test. For timing work include clock source, workload, sample count, percentiles, failures and completed work per class. Separate cold and warm results.
4. Check `git diff --check` and inspect the staged file list. Avoid repository-wide formatting in a focused patch: the fmt ratchet only blocks new formatting debt on changed lines. Do not add new Clippy warnings; `scripts/ci/clippy-baseline.json` is explicit legacy debt and must not be refreshed just to pass. Regenerate the Trigger contract if you change the registry.
5. Open a pull request explaining compatibility, residual risk and rollback. CI uses local fixtures and read-only repository access.

By submitting a contribution, you agree that your contribution is licensed under the repository's [Apache-2.0 license](LICENSE). Only submit material you are authorized to contribute.

## Convergence, PR granularity and repository hygiene (Phase 2)

HyperReactor is converging from fast iteration toward smaller, clearly owned surfaces. Prefer deleting, merging or reusing an existing mechanism over adding another field, wrapper, compatibility branch or parallel test family. A change is judged by preserved behavior and reduced maintenance cost, not by the number of PRs or tests.

- **One logical unit per PR.** Group changes that touch the same shared hot file, the same semantic boundary, a stacked dependency, a mechanical matrix batch, or one security/API decision. A single small PR is appropriate only for one logical change touching at most two non-hot files that can be reverted independently. Do not open a new branch/PR for each parameter combination or one-line copy of the same fix.

- **Test families instead of per-case files.** When a mechanism is already covered by a family runner/table, extend the table and its fixtures; do not copy a helper or create a new top-level test file for each combination. Extract shared stateless fixtures only when call sites and invariants stay identical. Never drop assertions, lower coverage, widen `#[ignore]` or weaken a security/refusal contract to make a refactor pass. Record the before/after test selection and confirm the same meaningful scenarios still run.

- **Check ownership before editing.** Run `gh pr list --repo s772Au/HyperReactor --state open --limit 200 --json number,files` and inspect active branches for every shared hot file (for example `host/config.rs`, `host/testing.rs`, `history.rs`, `host/mod.rs`, `host/preroll.rs`, `kernel/tests/recovery_process*`, `ROADMAP.md`, `docs/TESTING.md`, `docs/RECOVERY.md`). Put the shared-file declaration, baseline SHA and stacked base PR in the PR body. Do not silently modify a file owned by an active PR; coordinate first.

- **PR metadata and evidence.** Apply labels from the repository's current label set where they fit (`type/governance`, `area/repo`, `area/tests`, `area/host`, `phase2`, `auto/matrix`, `needs-decision`; new labels can be proposed). Add `Refs #…`/`Closes #…`, owner, baseline SHA, commands and results (including skips/initial failures), affected callers, compatibility, unverified items and rollback. The pull-request template lists the minimum. Backfilling labels/milestone for the existing open PR backlog is tracked in #514. A security, authorization, persistence or externally visible protocol change requires independent review.

- **Branch lifecycle.** The repository has `delete_branch_on_merge` enabled, and maintainers remove already-merged PR branches after verifying the remote tip matches the merged PR head SHA. As a policy target (automation is pending; tracked in #514), a branch without a PR should become a draft PR within 24 hours or carry an owner, purpose and expiry, and failed automated branches are reclaimed within 24 hours. Automatic matrix windows are a policy target pending #513/#514: batch windows into one PR or append them to the table-driven family; until automation exists, each window must be registered with branch, PR, status, merge SHA and helper status in #513.

- **Formatting and linting are incremental.** Format Rust changes with `rustfmt` and keep formatting in a separate commit from behavior changes; do not run a repository-wide reformat in a functional PR. New Rust files must be rustfmt-clean. The existing tree still has legacy formatting and warnings, so Clippy adoption is incremental: do not add new warnings in touched code (`cargo clippy --locked --offline --manifest-path kernel/Cargo.toml --all-features --all-targets`), run focused tests and `git diff --check`, and never hide an existing failure. A blocking CI gate is introduced only after the open backlog is cleared and the baseline is recorded.

- **Guard against complexity growth.** A new module, public helper, family runner or dependency must remove or replace an existing duplicate/parallel path, or state why the extra code lowers overall maintenance cost. Report before/after file size, duplicate helper count, test selection, build/test time and coverage in the PR. Keep the repository roadmap, Issues and actual `main` state consistent as part of the same logical cleanup; when a roadmap or shared document is occupied by an active PR, wait for its release and synchronize separately (see #514).
