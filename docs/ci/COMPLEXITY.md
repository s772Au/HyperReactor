# Complexity anti-growth ratchet

> Status: measured, tested and **wired into the local `fast-windows` layer** as tool
> step `quality-complexity`. It is **not yet in `fast-linux`** (the Linux baseline
> is not established) and is **not active in any GitHub workflow** (the workflow
> drafts themselves remain inactive). See section 6. This document does not modify
> the existing fmt/Clippy gates or their baselines.

## 1. Motivation

Complexity grows one small addition at a time: a few more lines in an already
long function, another nested branch, one more special case. The existing
[quality gate](../../scripts/ci/quality_gate.py) blocks new formatting debt
(diff-aware lines) and new Clippy warnings (per file and lint code), but its
default Clippy pass does not enable the allow-by-default complexity lints. In
addition, default `clippy::too_many_arguments` and `clippy::type_complexity`
are already ratcheted through the existing Clippy baseline.

This ratchet makes function-length and control-flow growth visible without
asking an unrelated change to pay down legacy debt, and without adding noise
from tests and examples: it measures only non-test production code compiled
into the kernel library and binaries. Tests still get ordinary all-targets
Clippy and formatting coverage, just not a complexity baseline. It supports the current engineering-convergence and
GitHub-governance goal (keep reviewable changes small, make debt monotonic,
and keep CI policy reviewable) with standard-library Python only. It deliberately
does not reformat or refactor production Rust code, does not edit
`scripts/ci/quality_gate.py`, the existing Clippy baseline, or any workflow.

## 2. Measured lints and thresholds

| Lint | Threshold (Clippy default) | How it is enabled | Notes |
| --- | --- | --- | --- |
| `clippy::too_many_lines` | more than **100 lines** per function/closure | `-W clippy::too_many_lines` | allow-by-default, not in `clippy::all` |
| `clippy::cognitive_complexity` | cognitive score above **25** | `-W clippy::cognitive_complexity` | allow-by-default, not in `clippy::all` |

Both lints were verified on Rust/Cargo 1.99.0 (clippy 0.1.99) before the gate
was written: the original all-targets probe exited 0 and emitted 563
`too_many_lines` and 442 `cognitive_complexity` diagnostics (1005 total). Real
diagnostic messages confirmed the defaults: `(101/100)` and `(40/25)`. The gate
passes exactly these flags after `--` and pins the thresholds with a generated
temporary `clippy.toml`:

```toml
too-many-lines-threshold = 100
cognitive-complexity-threshold = 25
```

Clippy searches `CLIPPY_CONF_DIR` before `CARGO_MANIFEST_DIR` and the current
directory. Every cargo invocation from the gate therefore runs with
`CLIPPY_CONF_DIR` pointing at a private temporary directory containing that
file (removed after cargo exits, including on failure). A repository-root or
`kernel/clippy.toml`, an inherited `CLIPPY_CONF_DIR`, or a parent-directory
`clippy.toml` cannot change the measured thresholds. Real clippy 0.1.99 probes
confirmed both keys (for example a `(26/10)` diagnostic with threshold 10),
that `CLIPPY_CONF_DIR` takes priority over a `clippy.toml` in the current
directory, and that switching the directory re-lints warm caches. JSON reports
and `--list` record the config source, env var, filename, keys, thresholds and
the SHA-256 of the generated file. The gate never edits a repository
`clippy.toml`, never overrides thresholds for other Clippy runs, and never adds
`#[allow(...)]` to source.

`clippy::too_many_arguments` and `clippy::type_complexity` are default
`clippy::all` lints (33 and 33 diagnostics in the same probe). They are already
covered by the existing Clippy ratchet and are not duplicated in this baseline.

## 3. Scope and blind spots

* **Scope is non-test production code in `kernel/src/**`**, matched after
  repository-relative path normalisation. The invocation builds only the normal
  library and binary targets (`--lib --bins`, with `cfg(test)` unset), so
  `#[cfg(test)]` inline tests, test module files, test harnesses, integration
  tests, benches and examples emit no diagnostics for this measurement.
  `kernel/tests/**`, `kernel/examples/**`, other packages and dependency/
  toolchain code are also excluded by the path filter. Code compiled into the
  normal lib/bin build is production for this ratchet even when tests are its
  main callers. The exclusion is guaranteed by Cargo target selection, not by
  span-to-item analysis. Test code remains protected by the ordinary
  all-targets Clippy ratchet (baseline 705 warnings / 243 keys) and the fmt
  gate, but is not part of the complexity baseline.
* **Measured baseline at clean `origin/main` `3af6cef`**: in-scope production
  has 147 warnings across 73 keys (127 `too_many_lines` in 58 keys, 20
  `cognitive_complexity` in 15 keys). The same counts were measured at the
  earlier clean bases `298ed43` and `478ed3b`. `#602` (merged at `478ed3b`)
  and `#601` (merged at `3af6cef`, which only adds the test target
  `kernel/tests/privacy_operator_cli.rs`) added no measured production key and
  left the legacy command's in-scope counts at 307/76.
* **Migration from the legacy 307/76 baseline (historical):** the original
  baseline was measured with `--all-targets` on `de5b527`: 307 warnings / 76
  keys (264 `too_many_lines` / 59 keys, 43 `cognitive_complexity` / 17 keys).
  `--all-targets` compiled the lib and bin both normally and as test harnesses,
  so every production lib/bin diagnostic appeared twice (147 duplicate copies
  under the new scope), and 13 test-only inline diagnostics were counted
  (`managed/sandbox.rs` 6, `targets.rs` 4, `signals.rs` 2, `host/program.rs`
  1). Switching to `--lib --bins` removes exactly 160 warnings: 147 duplicate
  production copies plus 13 test-only diagnostics. Three keys disappear
  entirely (`signals.rs` both lints, `targets.rs|clippy::cognitive_complexity`;
  all test-only), 73 keys remain with strictly lower counts, and no production
  key increases or is newly added. The gate still records each production
  diagnostic once; no production debt was hidden.
* **Unit is `(repo-relative file, lint)`**, never line number. Moving code
  inside the same file does not change a key. Adding a new long function in a
  different file adds a key and fails even if another file improved; a lower
  total can never hide a new key. Moving pure test modules/functions no longer
  creates complexity keys because test targets are not compiled. Moving a
  legacy production function to a new file or submodule still creates a new
  key (for example the production function behind `checkpoint.rs`'s legacy
  `too_many_lines` entry): that needs an explicit, reviewed baseline update.
  Tracking warnings by function identity across file moves would be a possible
  future improvement; it is not implemented.
* **Legacy debt is recorded, not fixed.** The baseline is the current state of
  clean main; the gate only refuses growth. Paying debt down is welcome and
  passes automatically, but does not rewrite the baseline.
* **Not a line-count substitute.** The two lints are heuristics for two
  different growth modes (function length and control-flow nesting). Neither
  measures semantic difficulty, coupling or test complexity. Thresholds are
  Clippy defaults, not tuned per module.
* **Allow attributes can hide growth.** A new `#[allow(clippy::too_many_lines)]`
  or `#[allow(clippy::cognitive_complexity)]` suppresses diagnostics and appears
  as a decrease. Reviewers must reject new allows/expects for the measured
  lints unless justified; the gate does not parse attributes.
* **Span attribution is shared with `quality_gate.py`**: primary in-repo spans
  win, macro expansion call sites are followed for warnings raised inside std
  macros, and spans wholly in dependencies/toolchain are ignored. `--lib --bins`
  emits each production lib/bin diagnostic once; the legacy `--all-targets`
  command emitted lib/bin diagnostics again from the test-harness builds.
  Baseline and gate use the same exact command, so the ratchet is consistent.
* **Toolchain changes are reported, not silently accepted.** A different
  rustc/cargo prints a warning and still compares counts against the recorded
  baseline (same policy as the Clippy ratchet). Default thresholds or lint
  behaviour may change across Clippy versions; only an explicit
  `--update-baseline` records the new toolchain.
* **Fail-closed measurement.** Cargo failure, invalid or duplicate-key JSON,
  non-object JSON lines, unknown-lint diagnostics (rustc `E0602`, which cargo
  still exits 0 on), and zero in-scope complexity diagnostics all exit 2 and
  never update the baseline. The zero guard exists because a silent lint
  invocation must not look like clean code; at least one positive in-scope
  count is required to pass or update.
* **Per-lint zero guard.** The baseline's per-lint totals are derived from its
  counts. If a lint has positive baseline debt but the current run emits zero
  in-scope diagnostics for that lint, the gate exits 2 even when the other
  measured lint produced positive diagnostics. This prevents a disabled,
  renamed, suppressed or silently ineffective lint from being masked by the
  other lint's non-zero total. A lint whose baseline total is already zero may
  legitimately stay at zero; accepting a new zero for a previously positive
  lint requires an explicit, reviewed `--update-baseline` (which records zero
  for that lint while still requiring total > 0).
* **Baseline manifest checks.** The loader rejects wrong schema, total/count
  mismatch, duplicate keys, non-integer or negative counts, non-positive total,
  keys outside `kernel/src/**`, unmeasured lints, unnormalised paths, and any
  present `scope`/`lints`/`thresholds` that disagree with this gate. Generated
  baselines record toolchain, `measured_sha`, scope, lints and thresholds.
* **Update safety.** `--update-baseline` only rewrites the canonical
  `scripts/ci/complexity-baseline.json`; the CLI rejects combining it with
  `--baseline`, and the library API refuses any other path. If the default
  baseline already exists it is validated with the full loader before cargo
  runs or anything is written: corrupt JSON, wrong schema, bad counts or a
  total/sum mismatch exit 2 and leave the old bytes untouched. The new baseline
  is still written atomically (failure before replacement leaves the old file
  in place and cleans temporary siblings) and is checked by the same loader, so
  a subsequent normal gate run passes only when the recorded counts agree.

## 4. Commands and exit codes

Run from the repository root with Python 3 (standard library only).
`CARGO_TARGET_DIR` and the rest of the environment are inherited.

```sh
python scripts/ci/complexity_gate.py --list
python scripts/ci/complexity_gate.py
python scripts/ci/complexity_gate.py --capture artifacts/ci/complexity.jsonl --json artifacts/ci/complexity-report.json
# Only after reviewing every added/changed key (see section 5):
python scripts/ci/complexity_gate.py --update-baseline
```

The actual Clippy invocation is:

```sh
cargo clippy --locked --all-features --lib --bins --manifest-path kernel/Cargo.toml --message-format=json -- -W clippy::too_many_lines -W clippy::cognitive_complexity
```

`--lib --bins` selects the normal non-test library and the `hr-host` binary; it
does not pass `--tests`, `--examples`, `--benches` or `--all-targets`, so test
harnesses and `#[cfg(test)]` code are not compiled. The path scope still keeps
only `kernel/src/**`.

Before cargo starts, the gate creates a private temporary directory containing
the generated `clippy.toml` above and runs cargo with `CLIPPY_CONF_DIR` pointing
at it; the rest of the environment (including `CARGO_TARGET_DIR`) is inherited.
`--baseline PATH` overrides the baseline for read-only checks only. It is
rejected together with `--update-baseline` at the CLI (exit 2), and the library
API likewise refuses to update any path except the canonical default.

| Exit | Meaning |
| --- | --- |
| `0` | PASS: every key equals or is below the baseline (decreases are allowed), or `--update-baseline` wrote a valid baseline, or `--list` printed configuration |
| `1` | At least one `(file, lint)` count is above the baseline; all increases are printed with `baseline -> current (+delta)` |
| `2` | Tool/precondition/manifest/measurement error: missing cargo or rustc, cargo non-zero exit, invalid/duplicate JSON, unknown lint, zero in-scope diagnostics, per-lint zero diagnostics when the baseline records debt, missing/invalid baseline (including an invalid existing baseline before update), noncanonical update path, controlled Clippy config setup failure, write failure |

`--capture` saves raw Clippy JSON for triage and `--json` saves the structured
report; both are review artifacts under `artifacts/` and must not be committed.
`--list` never runs cargo and reports the static configuration plus the current
baseline summary (or that the baseline is missing/invalid).

## 5. Baseline state and update policy

Current baseline ([`scripts/ci/complexity-baseline.json`](../../scripts/ci/complexity-baseline.json)):

* schema `hyperreactor-complexity-baseline-v1` (unchanged)
* generated on clean `origin/main` commit `3af6cefe4c828ad9abe8abe76f729446996df735` with `--update-baseline` after reviewing the migration (the legacy baseline was measured on `de5b527` with `--all-targets` and recorded 307 warnings / 76 keys; see section 3)
* Rust/Cargo `1.99.0` (rustc `b940084d7`, cargo `5f94df478`; clippy `0.1.99`), Windows x64
* `147` warnings across `73` keys: `clippy::too_many_lines` 127 warnings / 58 keys, `clippy::cognitive_complexity` 20 warnings / 15 keys
* sorted `counts`, `total`, `recorded_with`, `measured_sha`, `scope`, `lints`, `thresholds`

Policy:

1. **Never refresh the baseline merely to get a green run.** A new or increased
   key should first be fixed by simplifying the function (extract a helper,
   reduce nesting, split responsibilities).
2. **`--update-baseline` is an explicit reviewed decision.** Use it only when
   changes are understood and accepted. Review every added, removed or changed
   key; record why in the PR/commit and mention the measured SHA and toolchain.
   A refresh is a separate, reviewable commit, not a side effect of an unrelated change.
   It only touches the canonical baseline (never combine with `--baseline`),
   validates an existing baseline first, and is the only way to record a
   previously positive lint going to zero; explain that in the review. A pure
   test move under `cfg(test)` no longer changes complexity keys and needs no
   refresh; moving a legacy production function to a new file still adds a key
   and requires explicit review.
3. **Do not hand-edit totals.** The loader enforces `total == sum(counts)` and
   scope/lint consistency. A decrease may be recorded in a reviewed refresh, but
   the gate never auto-refreshes.
4. **Toolchain upgrades** need their own reviewed refresh because default
   thresholds are part of the recorded environment. Do not assume a Windows
   baseline is valid on Linux; measure each platform separately before wiring it.
5. **Do not add allow attributes, lower thresholds, or narrow scope to make the
   gate pass.** Those need a documented policy decision, not a baseline edit.
   The controlled `CLIPPY_CONF_DIR` config pins the thresholds even if a
   repository `clippy.toml` is added later, so lowering thresholds there cannot
   silence this ratchet; policy still discourages it for other Clippy runs.

## 6. Relation to the fmt/Clippy gates and wiring status

`scripts/ci/complexity_gate.py` imports helpers from `quality_gate.py` (strict
JSON duplicate-key detection, span attribution, counting, atomic writes) without
modifying it. The existing fmt and Clippy commands, baselines and exit codes are
unchanged. Complexity is a third, independent ratchet: it uses per-key counts
with the same debt-only-decreases model, but measures two allow-by-default
lints that the default Clippy pass does not see.

**Wiring now present in PR #578's rebased branch:**

* `scripts/ci/gates.json` runs `python scripts/ci/complexity_gate.py` as
  `quality-complexity`, a `tool` step immediately after `quality-clippy` in
  **`fast-windows`**. `test_platform_matrix.py` asserts that placement and
  pins its scope; the Python suite itself is now also the `ci-unit-tests` tool
  step in both fast layers, so these manifest assertions cannot be silently
  dropped. The JSON capture/report CLI options remain optional local review
  output under `artifacts/ci/` (gitignored); the gate step itself writes the
  runner's ordinary per-step log/summary.
* Thresholds, scope and lint configuration were not changed. With Rust/Cargo
  1.99.0 on clean main `48639bea` plus this branch the gate passed **147
  warnings / 73 keys**. After merging upstream `ef7c5b48`, clean main measured
  **149 warnings / 73 keys**: two existing keys each rose by one
  `too_many_lines` (`kernel/src/host/macro_host.rs`, `kernel/src/host/mod.rs`),
  with no new keys and no branch contribution. The baseline was explicitly
  refreshed to 149/73 from that clean-main measurement (see `BASELINE.md` §6);
  this is an upstream-debt acceptance for maintainer review, not a hidden
  allowance. The new `kernel/src/adapter/stdio/unix.rs` module still emits no
  complexity diagnostic.
* **`fast-linux` does not run it yet:** Linux needs its own clean baseline on
  the Linux toolchain before enabling; no cross-OS assumption is made. The
  branch's Linux WSL verification runs `ci-unit-tests` but not complexity.
* **No workflow was changed and nothing is active on GitHub.** Proposals under
  `scripts/ci/workflows/` remain inactive because the token has no `workflow`
  scope and applying them needs maintainer review. A local manifest step is
  not a hosted required check.

Remaining follow-up: measure and review a clean Linux complexity baseline,
wire the step into `fast-linux` only after that, then have a maintainer apply
the workflow drafts. Until then local Windows runs enforce complexity only when
the `fast-windows` layer is actually executed by a developer or a workflow.

**Rollback:** for the original complexity tool revert its commits; for the
wiring remove the `quality-complexity` step (and its matrix-test assertion)
from this branch's manifest. Deleting the gate/baseline/tests/doc restores no
production Rust change; existing fmt/Clippy baselines are unchanged. No
workflow is active, so rollback cannot alter current GitHub CI behavior.

## 7. Verification and evidence — original gate validation at `3af6cef` (pre-#578 wiring)

This section preserves the historical measurements taken while the gate was being introduced on `3af6cef`, before it was wired into `fast-windows`. Current post-wiring counts and evidence are in §6 and `X64-MATRIX.md` §3.4.

* Independent unit tests: `scripts/ci/tests/test_complexity_gate.py` has 29
  stdlib tests (2 added for the production-scope change: measured-target
  selection excludes test/example target flags, and migration from a legacy
  all-targets baseline passes on decreases, writes only via explicit reviewed
  `--update-baseline`, and still fails a new production key with a lower total).
  Existing coverage includes lint/scope filtering, span attribution, strict
  JSON, unknown lint detection, baseline canonicalisation/validation, per-key
  ratchet (equal PASS, any key increase FAIL, lower total cannot hide a new
  key), partial decreases passing, cargo failure, zero diagnostics, invalid
  JSON, update policy and CLI exit codes. Regressions cover the controlled
  `clippy.toml` content/digest/env override (including repo and inherited
  drift configs and temp cleanup), the per-lint zero guard (both directions),
  zero-debt baseline acceptance and explicit refresh to zero, corrupt
  existing-baseline refusal before cargo, noncanonical update refusal, CLI
  `--update-baseline` + `--baseline` rejection, read-only custom baseline
  compatibility, and atomic write failure preserving the old baseline and
  cleaning temporary files. All use fake cargo/rustc and never compile Rust.
* Full suite: `PYTHONDONTWRITEBYTECODE=1 python -m unittest discover -s scripts/ci/tests -p 'test_*.py' -v`
  -> 78 tests passed (49 pre-existing + 29 complexity tests) in about 46.6 s on this shared machine.
* Real Clippy at clean `origin/main` `3af6cef` on the shared target directory
  with controlled `clippy.toml` (thresholds 100/25; digest `fada642e3ea6...`):
  - legacy `--all-targets` command exit 0 in 20.1 s: 1709 warnings, 307 in-scope
    complexity warnings across 76 keys (264/59 + 43/17, exactly equal to the
    legacy baseline; 698 out-of-scope complexity warnings, 704 other lints).
    Artifacts included the kernel lib and hr-host bin each twice
    (`profile.test=false` and `profile.test=true`), plus 179 test and 35
    example units. `#602` and `#601` added no measured production key; the
    legacy command still passes the legacy 307/76 baseline.
  - new `--lib --bins` command exit 0 in 5.5 s: 334 warnings total, 147
    in-scope warnings across 73 keys (127/58 + 20/15), 0 out-of-scope
    complexity warnings, 187 other lints. Artifacts were only the kernel lib and
    hr-host bin, each once with `profile.test=false`; no test/example units and
    no diagnostics in `*_tests.rs`/`tests.rs` test module files.
  - diff at 3af6cef: 160 fewer warnings = 147 duplicate production copies + 13
    test-only inline diagnostics (`managed/sandbox.rs` 6, `targets.rs` 4,
    `signals.rs` 2, `host/program.rs` 1); 3 keys were test-only and disappear;
    0 increases and 0 new production keys. The same counts were measured at
    the earlier clean bases `298ed43` and `478ed3b`.
* Explicit update and recheck: `python scripts/ci/complexity_gate.py
  --update-baseline --capture ... --json ...` exit 0, writing 147 warnings / 73
  keys with measured SHA `3af6cef`, recorded rustc/cargo 1.99.0; the following
  normal gate run exit 0 (`PASS - 147 warnings across 73 keys`) with controlled
  config digest `fada642e3ea6...`, thresholds 100/25, toolchain match and zero
  decreases.
* An unknown-lint probe confirmed the fail-closed trigger: adding
  `-W clippy::definitely_not_a_real_lint` made cargo emit 218 `E0602` warnings
  with exit 0 and no stderr clue; the gate detects those JSON diagnostics.
* Not verified in that original gate validation: Linux/macOS runs, hosted GitHub Actions, or cold-target timing after wiring. Post-#578 Windows evidence is now recorded in §6 and `X64-MATRIX.md` §3.4 (final merged fast-windows 8/8; Python gate suite emits `Ran 86 tests`, OK; refreshed complexity baseline 149 warnings/73 keys after ef7c upstream drift). Linux/macOS and hosted runs remain follow-up work; Linux does not run this ratchet.
