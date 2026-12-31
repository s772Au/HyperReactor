# CI tooling

Run commands from the repository root with Python 3 (standard library only; the full CI tool suite, including `tomllib`-based complexity tests, needs Python 3.11+, while Python 3.10 skips that module), Rust 1.96 or later (edition 2024 / rustfmt; the Clippy/complexity baselines were measured with Rust 1.99.0) and Node 24. Outputs go under `artifacts/ci/`, which is already gitignored; never commit raw captures or logs.

## Layered gate runner

```sh
python scripts/ci/run_gate.py --list
python scripts/ci/run_gate.py --layer fast-windows --output-dir artifacts/ci
python scripts/ci/run_gate.py --layer integration-windows --output-dir artifacts/ci
# Linux host after the PR #248 portability fixes:
python scripts/ci/run_gate.py --layer fast-linux --output-dir artifacts/ci
python scripts/ci/run_gate.py --layer integration-linux --output-dir artifacts/ci
# Expensive scheduled/release checks (Linux requires #248 + /usr/bin/chromium):
python scripts/ci/run_gate.py --layer extended-windows --output-dir artifacts/ci
python scripts/ci/run_gate.py --layer extended-linux --output-dir artifacts/ci
```

Shared x64 contract entry points (same suite on Windows and Linux):

```sh
npm run test:adapter     # 21 fake Node adapter IPC/order/cancel/stream/cleanup tests
npm run test:platform    # durable storage reopen + wait/notify + cancellation suites
```

`extended-linux` also adopts PR #248's `adapter-launch` and `test:host-process:linux` commands. On a verification tree whose `origin/main` does not yet contain #248, `fast-linux`'s quality-fmt reports those unmerged files as pre-merge-base debt; run the other fast steps explicitly and do not treat that attribution as a pass of the whole layer. `integration-linux` is independent of that fmt limitation.

`scripts/ci/gates.json` (`hyperreactor-ci-manifest-v1`) is the layer source of truth. A step has an argv array (never a shell string), `kind` (`cargo-test`, `node-test`, `build` or `tool`), `expect_tests`, optional `features`, `timeout_seconds` and `cwd`. `python` as argv[0] is replaced by the running interpreter so the same manifest works on Windows and POSIX. `--dry-run`, `--steps id,id`, `--keep-going` and `--step-timeout` are available for diagnosis. No automatic retry exists anywhere.

Exit codes: `0` all required steps passed; `1` a test/tool step failed or timed out; `2` environment/precondition/manifest error (for example missing command or invalid manifest). A test step with zero parsed passes fails even if the process exits 0. A missing executable is an environment error, not a passing test. Every execution writes `<layer>-summary.json` and `<layer>-summary.md` with platform, toolchain, SHA, dirty state, feature labels, durations and passed/failed/ignored/cancelled counts; failed steps also print the log path and a bounded error clue.

Fast and integration layers are complementary on one platform: run fast first, then integration in the same checkout/target directory. Running `integration-*` alone does not re-run fast checks; it is not a substitute for them. To change what a layer executes, edit `gates.json` and the tests that assert its shape, not the workflow script inline.

## Quality ratchets

```sh
python scripts/ci/quality_gate.py fmt --base origin/main
python scripts/ci/quality_gate.py fmt --all          # full-repository state, for planning cleanup
python scripts/ci/quality_gate.py clippy --capture artifacts/ci/clippy.jsonl --json artifacts/ci/clippy-report.json
# Only after reviewing the new warnings and stating why they are accepted:
python scripts/ci/quality_gate.py clippy --update-baseline
python scripts/ci/complexity_gate.py --json artifacts/ci/complexity-report.json
# Always review added/changed keys before updating the complexity baseline:
python scripts/ci/complexity_gate.py --update-baseline
```

- **fmt** compares `merge-base(base, HEAD)` to the working tree. For each modified/new `.rs` file it runs rustfmt in `--emit stdout` mode and intersects the lines rustfmt would change with the lines added/modified by the diff. Existing unformatted lines in a legacy file are reported as pre-existing debt but not reformatted wholesale; a new file is checked in full. A pure insertion is conservatively attributed to adjacent original lines. The ratchet is a heuristic for line ownership, not a claim that legacy files are formatted. Initial full-repository debt is large (see `docs/ci/BASELINE.md`), so fixing it is a deliberate series of patches, not this gate's side effect.
- **clippy** runs `cargo clippy --locked --all-features --all-targets --message-format=json`, counts warnings by repository-relative primary span (following macro expansion sites) and diagnostic code, and fails if any file+lint count exceeds `scripts/ci/clippy-baseline.json`. The baseline was explicitly refreshed on clean main `4215710` with Rust 1.99.0 (705 warnings / 243 keys; reviewed in BASELINE §5). After upstream main advanced to `ef7c5b48`, a second explicit refresh on clean `ef7c5b48` with Rust/Cargo 1.99.0 recorded **716 warnings / 249 keys** (eight newly warned pre-existing upstream keys: cold_start_matrix example, host/mod.rs, tools.rs, voice.rs `too_many_arguments`, direct_macro `useless_vec`, dynamic_capture_edit `chunks_exact_to_as_chunks`); the merged branch measures the same 716/249 and adds no warning. Earlier pre-merge measurement on `48639bea` was 704/242. History: clean `aeeed7fa` was 641/238 on Rust 1.96.0, `ad535da1` was 681/265, `6adc2b3c` was 685/267, `ee198249` was 757/294, and the initial fixed-commit `0a005731` snapshot was 755/290 — see `docs/ci/BASELINE.md`. A different current rustc prints a warning but still compares counts, and an explicit `--update-baseline` is required to accept any increase. Do not refresh the baseline merely to get a green run; review the new diagnostics and fix or explain them.
- **complexity** (`scripts/ci/complexity_gate.py`, [COMPLEXITY.md](../../docs/ci/COMPLEXITY.md)) measures production-only `clippy::too_many_lines` and `clippy::cognitive_complexity` in `kernel/src/**` against `scripts/ci/complexity-baseline.json`. It is now a `quality-complexity` tool step of **fast-windows** only; Linux needs its own clean baseline before it can be wired there. The thresholds and scope are unchanged. Upstream drift after `ef7c5b48` added two `too_many_lines` warnings in existing keys (`kernel/src/host/macro_host.rs` and `kernel/src/host/mod.rs`, each 10 -> 11; still 73 keys), so the baseline was explicitly refreshed from clean main to **149 warnings / 73 keys**; the merged branch passes the same 149/73. Earlier pre-merge measurement was 147/73.
- Missing tools return exit 2; malformed rustfmt output or cargo failure does not update the baseline. Unit tests use temp git repos/fake compilers and never need network/model credentials.

## Tests

```sh
PYTHONDONTWRITEBYTECODE=1 python -m unittest discover -s scripts/ci/tests -p 'test_*.py' -v
```
These stdlib tests cover count parsing (TAP/spec/libtest), zero-test failure, timeout process-tree termination, environment errors, summary metadata, fmt ownership cases, Clippy count/ratchet behavior, complexity accounting, and the platform matrix. `test_platform_matrix.py` additionally locks the Windows/Linux layer manifest, the shared IPC/storage steps, the new fast-layer tool steps and pinned x64 workflow-draft prerequisites. The whole suite is a `ci-unit-tests` tool step in **both** `fast-windows` and `fast-linux`, so gate assertions are self-enforcing rather than only documented. On the final Windows merged tree the gate log reports **86 tests OK**; on WSL Python 3.10 it reports 58 tests with two skip records (the `tomllib`-only complexity module); Debian Python 3.11 reports 86 with one Windows-only skip (85 executed).

## Applying workflow drafts

Files in `scripts/ci/workflows/` are reviewable proposals; they are not active GitHub Actions. Before copying:

1. Confirm the gate/spend/ruleset changes with maintainers (see `docs/ci/GATES.md`).
2. Merge PR #248 (Linux portability and its draft entries) before enabling the Linux job. Merge the latest `main` and rerun the affected layers.
3. Copy `ci.yml`, `extended.yml` and `release.yml` to `.github/workflows/`. This requires a token/app with `workflow` permission; the OAuth token used for this branch has only `gist`, `read:org`, `repo` and must not be widened by this work. Validate the copied YAML with a YAML parser and observe one green and one intentionally failing PR before changing required checks.
4. Roll back by restoring the previous `.github/workflows/ci.yml` from git and removing new workflow files; required checks/rulesets are rolled back separately in repository settings.

## Current evidence boundaries

Local Windows measurements use Rust 1.96 or 1.99 (the Clippy baseline refresh and latest supplemental validation use Rust/Cargo 1.99.0) and Node 24 on Windows 11 x64; hosted GitHub runners may use a different stable Rust and are recorded separately by their summaries. WSL2 Ubuntu is not Debian or a hosted GitHub runner. Linux real-browser checks require an installed `/usr/bin/chromium` and are never inferred from browser-free jobs. The workflow drafts in `scripts/ci/workflows/` are inactive and have never run on GitHub-hosted runners; local layer results are not hosted matrix passes.
