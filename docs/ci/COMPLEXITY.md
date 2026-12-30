# Complexity anti-growth ratchet

> Status: proposed ratchet, measured and tested locally but **not yet wired** into
> `scripts/ci/gates.json` or any workflow. See section 6. This document does not
> modify the existing fmt/Clippy gates or their baselines.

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
from tests and examples. It supports the current engineering-convergence and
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
was written: the probe exited 0 and emitted 563 `too_many_lines` and 442
`cognitive_complexity` diagnostics across all targets (1005 total). Real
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

* **Scope is `kernel/src/**` only**, matched after repository-relative path
  normalisation. Diagnostics in `kernel/tests/**`, `kernel/examples/**`, other
  packages and dependency/toolchain code are excluded. `#[cfg(test)]` modules
  that physically live under `kernel/src/**` are counted: the scope is
  path-based, and separating test items inside a production file would need
  span-to-item analysis that is not inexpensive or robust. This is a known
  boundary, not an accident.
* **Measured baseline at clean `origin/main`**: in-scope production has 307
  warnings across 76 keys (264 `too_many_lines` in 59 files, 43
  `cognitive_complexity` in 17 files). Out of scope in the same run: 698
  complexity warnings in tests/examples. The narrow scope keeps the baseline
  small and reviewable; it does not claim that tests/examples are simple.
* **Unit is `(repo-relative file, lint)`**, never line number. Moving code
  inside the same file does not change a key. Adding a new long function in a
  different file adds a key and fails even if another file improved; a lower
  total can never hide a new key.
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
  macros, and spans wholly in dependencies/toolchain are ignored. `--all-targets`
  counts diagnostics as emitted per target; baseline and gate use the same
  exact command, so the ratchet is consistent.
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
cargo clippy --locked --all-features --all-targets --manifest-path kernel/Cargo.toml --message-format=json -- -W clippy::too_many_lines -W clippy::cognitive_complexity
```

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

* schema `hyperreactor-complexity-baseline-v1`
* generated on clean `origin/main` commit `de5b527fc882b25aa163bda8b6604f7a7c6768a2` (main advanced from the initially expected `5ac6f6c` to `8b320440` and then `de5b527` while this task ran; the final baseline was measured at `de5b527`, whose tree does not change `kernel/src` relative to `8b320440`)
* Rust/Cargo `1.99.0` (rustc `b940084d7`, cargo `5f94df478`; clippy `0.1.99`), Windows x64
* `307` warnings across `76` keys: `clippy::too_many_lines` 264 warnings / 59 keys, `clippy::cognitive_complexity` 43 warnings / 17 keys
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
   previously positive lint going to zero; explain that in the review.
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

## 6. Relation to the fmt/Clippy gates and why wiring is pending

`scripts/ci/complexity_gate.py` imports helpers from `quality_gate.py` (strict
JSON duplicate-key detection, span attribution, counting, atomic writes) without
modifying it. The existing fmt and Clippy commands, baselines and exit codes are
unchanged. Complexity is a third, independent ratchet: it uses per-key counts
with the same debt-only-decreases model, but measures two allow-by-default
lints that the default Clippy pass does not see.

It is intentionally **not yet in `scripts/ci/gates.json` or workflows**:

* PR #578 currently owns `scripts/ci/README.md`, `docs/ci/BASELINE.md`,
  `docs/ci/GATES.md`, `scripts/ci/gates.json`, `scripts/ci/workflows/*` and
  `package.json`; editing those here would create avoidable conflicts.
* Changing `.github/workflows/**` needs workflow scope/maintainer confirmation
  and the current token must not be widened; no workflow file was touched.
* A new required check changes CI policy/cost and needs maintainer review; this
  branch only provides the tested, reviewable tool, baseline, tests and docs.

Suggested follow-up after #578 lands: add a `tool` step to the Windows fast
layer (for example `python scripts/ci/complexity_gate.py --capture
artifacts/ci/complexity.jsonl --json artifacts/ci/complexity-report.json`)
after the existing Clippy step, keep the JSONL out of git, and reference this
page from the CI docs. Add Linux only after measuring a clean Linux baseline
with the Linux toolchain. Until then local runs are evidence, not an enforced check.

**Rollback:** revert the commit (or delete the new gate, baseline, tests and
doc). No production Rust, existing gate, baseline, manifest or workflow is
changed by this work, so rollback cannot alter current CI behavior.

## 7. Verification and evidence

* Independent unit tests: `scripts/ci/tests/test_complexity_gate.py` has 27
  stdlib tests (10 added by the hardening pass) covering lint/scope filtering,
  span attribution, strict JSON, unknown lint detection, baseline
  canonicalisation/validation, per-key ratchet (equal PASS, any key increase
  FAIL, lower total cannot hide a new key), partial decreases passing, cargo
  failure, zero diagnostics, invalid JSON, update policy and CLI exit codes.
  Hardening regressions cover the controlled `clippy.toml` content/digest/env
  override (including repo and inherited drift configs and temp cleanup), the
  per-lint zero guard (both directions), zero-debt baseline acceptance and
  explicit refresh to zero, corrupt existing-baseline refusal before cargo,
  noncanonical update refusal, CLI `--update-baseline` + `--baseline` rejection,
  read-only custom baseline compatibility, and atomic write failure preserving
  the old baseline and cleaning temporary files. All use fake cargo/rustc and
  never compile Rust.
* Full suite: `PYTHONDONTWRITEBYTECODE=1 python -m unittest discover -s scripts/ci/tests -p 'test_*.py' -v`
  -> 76 tests passed (49 pre-existing + 27 complexity tests) in about 113 s on this shared machine.
* Real Clippy on the shared target directory: probe exit 0 (64 s first run,
  about 106 s after a flags change, 1.6 s warm replay of all 1005 diagnostics);
  `--update-baseline` exit 0 in 4.1 s warm, writing 307 warnings / 76 keys with
  the measured SHA `de5b527`; the following gate run exit 0 in 1.2 s warm
  (`PASS - 307 warnings across 76 keys`).
* Hardening run on worktree base `581bd074bef32edb48d1f0bfa76f0519783ad12e` (latest
  `origin/main`, whose `kernel/src` matches the baseline commit): real gate exit
  0, 307 warnings / 76 keys (264 `too_many_lines` / 59 keys, 43
  `cognitive_complexity` / 17 keys), toolchain matches the recorded 1.99.0
  baseline, report records the controlled `clippy.toml` digest
  (`fada642e3ea6...`) and thresholds 100/25. The first run took 77.5 s on the
  shared target; a warm contention-free timing was not re-established because
  other agents were building in the same target.
* An unknown-lint probe confirmed the fail-closed trigger: adding
  `-W clippy::definitely_not_a_real_lint` made cargo emit 218 `E0602` warnings
  with exit 0 and no stderr clue; the gate detects those JSON diagnostics.
* Not verified here: Linux/macOS runs, hosted GitHub Actions, cold-target timing
  after wiring, or behaviour after #578 changes. These remain follow-up work.
