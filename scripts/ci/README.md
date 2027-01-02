# CI tooling

Run commands from the repository root with Python 3 (standard library only), Rust 1.96 or later (edition 2024 / rustfmt) and Node 24. Outputs go under `artifacts/ci/`, which is already gitignored; never commit raw captures or logs.

## Layered gate runner

```sh
python scripts/ci/run_gate.py --list
python scripts/ci/run_gate.py --layer fast-windows --output-dir artifacts/ci
python scripts/ci/run_gate.py --layer integration-windows --output-dir artifacts/ci
# Linux host after the PR #248 portability fixes:
python scripts/ci/run_gate.py --layer fast-linux --output-dir artifacts/ci
python scripts/ci/run_gate.py --layer integration-linux --output-dir artifacts/ci
# Expensive scheduled/release checks:
python scripts/ci/run_gate.py --layer extended-windows --output-dir artifacts/ci
```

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
```

- **fmt** compares `merge-base(base, HEAD)` to the working tree. For each modified/new `.rs` file it runs rustfmt in `--emit stdout` mode and intersects the lines rustfmt would change with the lines added/modified by the diff. Existing unformatted lines in a legacy file are reported as pre-existing debt but not reformatted wholesale; a new file is checked in full. A pure insertion is conservatively attributed to adjacent original lines. The ratchet is a heuristic for line ownership, not a claim that legacy files are formatted. Initial full-repository debt is large (see `docs/ci/BASELINE.md`), so fixing it is a deliberate series of patches, not this gate's side effect.
- **clippy** runs `cargo clippy --locked --all-features --all-targets --message-format=json`, counts warnings by repository-relative primary span (following macro expansion sites) and diagnostic code, and fails if any file+lint count exceeds `scripts/ci/clippy-baseline.json`. The committed baseline was explicitly refreshed on clean main `4215710` with Rust 1.99.0 (705 warnings / 243 keys; all increases were Rust 1.99 lints on pre-existing code, reviewed in `docs/ci/BASELINE.md` §5). History: the previous snapshot was clean main `6adc2b3c` with Rust 1.96.0 (685 warnings / 267 keys, after upstream warning cleanup and recovery-fixture consolidation); clean `ee198249` was 757/294, and the initial fixed-commit `0a005731` snapshot was 755/290 before upstream merges — see `docs/ci/BASELINE.md`. A different current rustc prints a warning but still compares counts, and an explicit `--update-baseline` is required to accept any increase. Do not refresh the baseline merely to get a green run; review the new diagnostics and fix or explain them.
- The Linux CI job uses `scripts/ci/clippy-baseline-linux.json`. It has the same schema and toolchain contract, but its warning counts are recorded from the Unix target set. Windows-only managed code is conditionally absent on Linux, while Unix-only test and helper paths can produce a different set of diagnostics. Keeping the baselines separate makes that platform difference explicit and still ratchets each platform against its own reviewed snapshot. A Linux baseline refresh must include a same-SHA Windows comparison and a documented review of every new file+lint key.
- Missing tools return exit 2; malformed rustfmt output or cargo failure does not update the baseline. Unit tests use temp git repos/fake compilers and never need network/model credentials.

## Tests

```sh
PYTHONDONTWRITEBYTECODE=1 python -m unittest discover -s scripts/ci/tests -p 'test_*.py' -v
```
These stdlib tests cover count parsing (TAP/spec/libtest), zero-test failure, timeout process-tree termination, environment errors, summary metadata, fmt ownership cases and Clippy count/ratchet behavior.

## Applying workflow drafts

Files in `scripts/ci/workflows/` are reviewable proposals; they are not active GitHub Actions. Before copying:

1. Confirm the gate/spend/ruleset changes with maintainers (see `docs/ci/GATES.md`).
2. Merge PR #248 (Linux portability and its draft entries) before enabling the Linux job. Merge the latest `main` and rerun the affected layers.
3. Copy `ci.yml`, `extended.yml` and `release.yml` to `.github/workflows/`. This requires a token/app with `workflow` permission; the OAuth token used for this branch has only `gist`, `read:org`, `repo` and must not be widened by this work. Validate the copied YAML with a YAML parser and observe one green and one intentionally failing PR before changing required checks.
4. Roll back by restoring the previous `.github/workflows/ci.yml` from git and removing new workflow files; required checks/rulesets are rolled back separately in repository settings.

## Current evidence boundaries

Local Windows measurements use Rust 1.96 or 1.99 (the Clippy baseline refresh was measured with Rust/Cargo 1.99.0) and Node 24 on Windows 11 x64; hosted GitHub runners may use a different stable Rust and are recorded separately by their summaries. WSL2 Ubuntu is not Debian or a hosted GitHub runner. Linux real-browser checks require an installed `/usr/bin/chromium` and are never inferred from browser-free jobs.
