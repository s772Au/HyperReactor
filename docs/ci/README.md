# CI and regression-test governance

This directory records how HyperReactor turns test intent into repeatable merge evidence. It does not replace the module references or the testing guide; it explains which checks are gates, why they are split into layers, and what is still a proposal.

- [Gates and admission proposal](GATES.md) — local layers, proposed CI workflows, required checks, costs and rollback.
- [Measured baseline and improvements](BASELINE.md) — fixed commit, environment, timings, failures and same-environment comparison.
- [Test inventory](TEST-INVENTORY.md) — every Cargo/Node target, feature/platform gates, ignored cases and entry-point gaps at the fixed baseline.
- [Tool guide](../../scripts/ci/README.md) — commands for `run_gate.py`, the debt ratchets and applying the workflow drafts.

## Design in one paragraph

A green `core` job is not evidence by itself. Evidence must name the tested commit, platform, toolchain and feature set; must count passed, failed and ignored tests; and must keep a failure distinguishable from a cancellation, an environment limit or a real regression. The layers here make those facts explicit. Fast checks fail early, full integration covers the shared runtime and security boundaries on both x64 platforms, and expensive resident/browser/heavier tests stay in scheduled or release validation rather than being silently dropped. Checks that protect shared state, authorization, observation freshness, archive visibility and effect/recovery semantics stay required even when they cost more than a unit test.

## Rules for changes

1. A behaviour change or bug fix carries a test that fails before the fix and passes after it, or states why behaviour-neutral work needs no new test (for example pure docs).
2. No gate is made green by weakening an assertion, widening a timeout without diagnosis, ignoring a test permanently or adding an unlabelled lint exemption.
3. A new Rust line must be rustfmt-clean; existing debt is grandfathered by the diff-aware ratchet and must be reduced deliberately, not reformatted across unrelated files. A new or increased Clippy file+lint count fails until its baseline is explicitly refreshed and reviewed.
4. Environment limits are reported, not converted into passes. A command that matches zero tests fails. A cancelled PR run from a superseded commit is not a code failure; a timed-out or failed run keeps its log.
5. The live workflow, branch protection, merge queue and runner spend are maintainer decisions. Drafts under `scripts/ci/workflows/` do not take effect until copied and confirmed.

## Baseline note

The measurement baseline is commit `0a0057311aa61c9f1e85b07cab210d910038b96a` (2026-12-30). Open PRs #489/#492/#498/#445 were reviewed against it and later merged; their useful outputs are referenced rather than rebuilt. #248 (Linux portability and its CI draft) remained open at the snapshot and is a precondition for enabling the proposed Linux job. See [BASELINE.md](BASELINE.md) for exact snapshots and limitations.
