# HyperReactor

**A runtime for agents that need to act now and improve how they act over time.**

[简体中文](README.zh-CN.md) · [Design philosophy](docs/PHILOSOPHY.md) · [Architecture](docs/ARCHITECTURE.md) · [Roadmap](ROADMAP.md) · [Contribute](CONTRIBUTING.md)

**Early alpha** · Rust · Windows-first · Apache-2.0

A button changes color while a model response is still streaming. Should an agent wait for the last token? Who decides what a click is allowed to do? Can a slower planner revise the next response without interrupting the current one?

HyperReactor gives these decisions a common unit, the **Trigger**. A Trigger specifies when to run, what to observe, which program or model to call, what authority it has, and when to stop. A program can handle a routine event locally. A model can choose a pre-authorized action or organize more work.

Our long-term goal is **recursive self-improvement at the agent harness layer**. A slower planner should be able to observe failures, refine a procedure, and delegate a better version to future runs. The runtime already supports scheduling, controlled edits, versioned macros and branchable context. Measuring sustained self-improvement and scaling long-running teams are open research problems.

## Run your first Trigger

Install a recent stable Rust toolchain with a working C/C++ build environment for bundled SQLite. Start in the repository root. The first build downloads the locked crates. This example needs no API key, Node.js or browser.

```sh
cargo run --locked --manifest-path kernel/Cargo.toml --example tg_demo
```

The [example](kernel/examples/tg_demo.rs) uses a real scheduler and scripted model responses. A parent creates a periodic child, then takes one final inspection turn. The child runs three times. Its renewal requests cannot extend its firing limit. The last line should be:

```text
5 independent branches
```

Try changing the child's `"ms":100` to `"ms":500`. The timestamps should spread out while the number of committed branches stays the same.

## See a click before the stream ends

Install Node.js 24 with npm and a local Google Chrome. From the same directory, run:

```sh
npm ci
npm run test:ring2
```

The test opens a local page in headless Chrome. A loopback model sends `X` and withholds the end of its stream. The host resolves `X` to a bounded action. The test checks the blue pixels sent to the model and verifies the click before allowing the stream to finish. A missing or late frame can fail this test. This is an ordering check, not a latency guarantee.

The test substitutes a local endpoint for the [fixture configuration](browser/check-reaction.json). Running that configuration directly selects an external provider. Its local-file and coordinate exceptions belong only to the fixture. Read [security and operator guidance](SECURITY.md) before connecting other devices or providers.

## How the work fits together

| Need | Mechanism | Start here |
| --- | --- | --- |
| React to a timer or changing scene | Event routing, observation windows, pre-encoded frames | [Trigger contract](docs/CONTRACT.md) · [Frame changes](docs/CHANGE.md) |
| Decide who can act | Grants, budgets, revocation and versioned macros | [Delegation](docs/RINGS.md) · [Macros](docs/MACROS.md) |
| Keep long tasks manageable | Committed history, editable branches, context selection | [Archive](docs/ARCHIVE-HOST.md) · [Access control](docs/CONTEXT-ACL.md) |
| Understand failures | Host events, a local panel and reproducible tests | [Observability](docs/OBSERVABILITY.md) · [Testing](docs/TESTING.md) |

The English and Chinese introductions cover the design and first run. Most detailed engineering references are in Chinese. [Browse the documentation](docs/README.md).

## Help shape the next version

An especially useful contribution is a reproducible case where one workload delays another. See the [starter tasks](CONTRIBUTING.md#starter-tasks) for work on scheduling, cache behavior, browser timing and documentation. Include the failure case as well as any improvement.

[Apache License 2.0](LICENSE) · [Dependency notices](THIRD_PARTY.md)
