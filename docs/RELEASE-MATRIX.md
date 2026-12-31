# Release verification matrix

HyperReactor's default pull-request gate is intentionally offline and reproducible. It does **not** imply that every platform, process, browser, recovery, or isolation path has been exercised.

## Default pull-request gate

The required gate is the workflow in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml):

- `cargo run --locked --manifest-path kernel/Cargo.toml --example tg_demo`
- `cargo check --locked --all-features --all-targets --manifest-path kernel/Cargo.toml`
- `npm test`
- `git diff --exit-code` on the checked-out tree
- Unix adapter lifecycle tests on Ubuntu

`npm test` covers the host, infrastructure, operator, recovery, browser-contract, and synthetic desktop suites from `package.json`. It does not launch a real browser, a release `hr-host` child process, or the ignored recovery/isolation cases.

## Extended release matrix

Run the following on the matching, explicitly recorded environment before calling a release candidate. Keep the complete output and the exact commit SHA. A failure is evidence to investigate, not a reason to increase a timeout or mark the command successful.

| Area | Command | Environment / interpretation |
| --- | --- | --- |
| Resident Host | `npm run test:resident` | Windows release build. Includes managed-process lifecycle and local fixture cases. Browser cases remain ignored. |
| Browser acceptance | `npm run test:browser` | Windows with the selected installed Chromium channel. This runs ignored `acceptance_strict` cases and must record engine/version and leftover-process checks. |
| Firefox adapter | `npm run test:firefox` | Windows with the Playwright Firefox cache. This validates the direct controlled adapter; it is not proof that the `hr-host` Windows Job path works. |
| Firefox Host path | `cargo test --release --locked --manifest-path kernel/Cargo.toml --all-features --test acceptance_strict -- --ignored --nocapture --test-threads=1` (Firefox channel) | Requires a reproducible Host → Firefox environment. A typed capability refusal is preferable to claiming support when startup or cleanup is not verified. |
| Recovery macro | `cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test recovery_macro_workflow -- --nocapture --test-threads=1` | Run serially. Record every branch root, generation, grant and archive assertion. This is separate from `npm run test:recovery`. |
| Resident process recovery | `cargo test --release --locked --manifest-path kernel/Cargo.toml --all-features --test recovery_process -- --nocapture --test-threads=1` | Windows process boundary and restart evidence; preserve exit status and child cleanup. |
| Untrusted isolation | `cargo test --release --locked --manifest-path kernel/Cargo.toml --all-features --test isolation_untrusted -- --ignored --nocapture --test-threads=1` | Requires the Windows permissions needed by AppContainer. Access-denied setup is an environment blocker, not a passing positive-path result. |
| Feature-minimal compile | `cargo check --locked --manifest-path kernel/Cargo.toml --no-default-features --all-targets` | Run separately from all-features. Treat failures caused by missing integration-test assumptions as a support-matrix decision, not as a green default build. |
| Warning budget | `RUSTFLAGS="-D warnings" cargo check --locked --manifest-path kernel/Cargo.toml --all-targets --all-features` | Use the shell-equivalent syntax on Windows. Existing warnings must be recorded until deliberately removed; do not silently downgrade them. |

## Reporting rules

For each extended command, record:

1. repository commit SHA and toolchain versions;
2. OS, architecture, installed browser/provider versions, and relevant feature flags;
3. command, start/end time, exit status, and the full failure/cleanup log;
4. whether the result is **passed**, **failed**, **blocked by environment**, or **not tested**.

The current main branch has known evidence gaps in the resident child-process path, Firefox Host → Windows Job startup, AppContainer positive-path setup, and recovery/ACL combinations. Until those are independently reproduced and fixed, the default green CI result should be described as the offline core gate only.
