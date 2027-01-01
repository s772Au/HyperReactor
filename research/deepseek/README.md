# DeepSeek Harness research slice

This directory contains a review-only proposal task for the Harness design work. It is deliberately separate from the HyperReactor runtime and the default test gate.

The slice has four boundaries.

- The baseline is the static research configuration in `deepseek-harness-config.json`.
- A candidate may be described under `research/deepseek/candidates/` only.
- `kernel/`, `browser/`, `desktop/`, `package.json`, `tools/` and `docs/` are protected by the task manifest.
- The evaluator validates a proposal and prints a receipt. It never writes a candidate, edits source, calls a provider or performs an auto-merge.

The path check normalizes both slash styles and rejects absolute paths and traversal before comparing the repository-relative path. This keeps the research boundary portable across Windows and Linux.

The default `test:runtime-boundaries` entry remains unchanged on `main`. Governance review is a required next gate for any future candidate. A4 remains an MVP and this slice does not promote it.

Run the focused review locally.

```powershell
node --test tools/tests/deepseek-research-slice.test.mjs
node tools/evaluate-deepseek-research-proposal.mjs --proposal <proposal.json>
```

No timestamped run receipts or provider captures belong in this pull request. Keep those artifacts outside the repository unless Governance explicitly requests a fixed, reviewed summary.