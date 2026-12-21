# HyperReactor

[简体中文](README.zh-CN.md) · [Why this design](docs/PHILOSOPHY.md) · [Documentation](docs/README.md) · [Roadmap](ROADMAP.md) · [Contribute](CONTRIBUTING.md)

**A Rust runtime for agents that keep observing and acting while a model is still thinking.** HyperReactor runs as a standalone agent harness. Coordination with external agents is a research direction, not yet integrated. Early alpha · Windows-first · Apache-2.0

## What starts the next turn?

You're talking to an agent that operates your screen. You ask why it missed a moving target. Halfway through the explanation, the target comes back.

The agent needs to keep watching. It might have time to click while it speaks. If you say “stop”, that instruction matters even while the click is waiting for the pointer.

A sequential agent loop gives the explanation, the click and the interruption a single clock. They each have a different deadline. **Finishing a turn is only one reason to start another.**

In HyperReactor, a **Trigger** can start work on a timer, a scene change or a signal from a program. It specifies which slice of time to observe, which history to start from, which function or model to run, what it's allowed to do and when it should stop.

Sample the screen every 100 ms. The model takes 300 ms to propose an action. Cancel every old decision when a new sample arrives and the agent will never click. Execute every late answer and an old decision can undo the work of a newer one. [Run four small experiments](docs/README.md) or [see how the runtime decides which actions still matter](docs/PHILOSOPHY.md).

## Who improves the next reaction?

After the first miss, a model might ask for the frames just before the target appeared. For the next attempt, a local function could track motion and ask for help only when it loses the target. Another agent could spend minutes comparing both approaches and change how future turns are triggered.

Our aim is to let an agent **change how it works while the task is still running**, from a single function call to a long collaboration. That's why we see this runtime as infrastructure for recursive self-improvement at the harness layer. You can experiment with concurrent turns, active vision, streaming actions, permissions and branching context today. Sustained improvement over repeated use is an [open research question](ROADMAP.md).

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
