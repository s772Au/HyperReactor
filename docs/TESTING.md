# Reproducible local checks

Run these commands from the repository root. Use a recent Rust toolchain, a C/C++ compiler for bundled SQLite, a writable temporary directory and Node.js 24. Use `npm ci` for the locked adapter dependency. The first build needs network access to the package registries. No model key is required.

| Command | Scope | Expected signal |
| --- | --- | --- |
| `cargo run --locked --manifest-path kernel/Cargo.toml --example tg_demo` | Timer, request assembly, scripted decisions, commit and renewal | Five independent branches |
| `cargo check --locked --manifest-path kernel/Cargo.toml --all-targets --all-features` | Compile all targets | Successful exit |
| `npm test` | Library, contract, model rounds, streaming, input and transport | Each active suite passes |
| `npm run test:resident` | Release host processes with local model and device fixtures | 11 active cases. Browser cases are marked ignored |
| `npm run test:ring2` | Local Chrome page and one streaming action | `panel_applied_before_completion=true` |
| `npm run test:browser` | All ignored browser cases from both Chrome modules | 12 cases including pixel-only canvas changes |

The browser checks require Google Chrome. They use an isolated test page. Some cases send keyboard or pointer input to the browser fixture. Keep the default headless mode during other work. Do not pass private paths or real API keys.

## Focus a change

```sh
cargo test --manifest-path kernel/Cargo.toml --locked --test contract_doc --test contract_tg
cargo test --manifest-path kernel/Cargo.toml --locked --test ring_autonomy
cargo test --manifest-path kernel/Cargo.toml --locked --lib panel_cursor
```

After dependencies have been fetched, add `--offline` to Cargo commands. The default features include the browser host, SQLite archive and HTTP transport. A feature-minimal host is outside the supported alpha configuration.

For a broader check use `cargo test --manifest-path kernel/Cargo.toml --locked --release --all-features --tests --no-fail-fast -- --test-threads=1`. Review the test set first. Some integration tests start subprocesses, manage local worker jobs, open loopback sockets or use an installed browser. Platform-specific tests and intentionally ignored cases require separate attention.

## Regenerate the contract

The source of truth is the Rust field registry and generator. In PowerShell, run the following from the repository root and inspect the diff.

```powershell
$env:HR_CONTRACT_DOC_WRITE = '1'
try {
  cargo test --locked --manifest-path kernel/Cargo.toml --test contract_doc contract_doc_is_current
} finally {
  Remove-Item Env:HR_CONTRACT_DOC_WRITE
}
cargo test --locked --manifest-path kernel/Cargo.toml --test contract_doc --test contract_tg
git diff -- docs/CONTRACT.md
```

## Interpret timing failures

Write down the first failure before retrying. Record host start, Trigger registration, due time, capture start and completion, observation age, request dispatch, action receipt and stream completion. Distinguish a startup offset from a slow capture and from stale policy. The local fixture grants extra lead time to a static page. Re-evaluate that tradeoff for moving targets. Report P50/P95/P99, sample count and throughput per class for performance comparisons.
