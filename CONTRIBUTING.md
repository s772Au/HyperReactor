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
