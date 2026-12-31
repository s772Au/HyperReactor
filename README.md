# HyperReactor

[简体中文](README.zh-CN.md) · [Why this design](docs/PHILOSOPHY.md) · [Documentation](docs/README.md) · [Project governance](docs/GOVERNANCE.md) · [Roadmap](ROADMAP.md) · [Contribute](CONTRIBUTING.md)

[Harness 设计方向](docs/HARNESS-DIRECTION.md) · [DeepSeek 能力记录](docs/AGENT-CAPABILITIES.md) · [DeepSeek 资源槽接入](docs/RESOURCE-COORDINATOR.md) · [GitHub 主线设计同步](docs/checkpoints/2027-01-01-github-design-sync.md)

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

## Try concurrent input and a rollback

Both examples run the Rust Host with synthetic data. Once the locked dependencies are cached, run them offline from the repository root.

```sh
cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example composable_harness
cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example evaluate_program_routes
```

- [Concurrent input](kernel/examples/composable_harness.rs) keeps a scripted draft stream open while a separate Trigger answers two messages. Both runs end with `draft=committed`. With the optional layer, expect `deliveries=[1, 0]`. The first notification starts a listener round. The second arrives after the listener is removed.
- [Program selection](kernel/examples/evaluate_program_routes.rs) scores 16 calls per trial and makes one more to confirm the route. The first candidate causes extra false alarms. Restoring the original program advances the Trigger configuration to version 3. The second candidate passes at version 4. Check `keep` and `active.config` in the two JSON records.

## See a click before the stream ends

Install Node.js 24 with npm and a local copy of Google Chrome (default) or Microsoft Edge. From the same directory, run `npm ci` and choose one command.

```sh
npm run test:ring2                            # Chrome
HRT_TEST_CHANNEL=msedge npm run test:ring2    # Edge
```

In PowerShell, set `$env:HRT_TEST_CHANNEL='msedge'` before running `npm run test:ring2` for Edge. Clear it with `$env:HRT_TEST_CHANNEL=$null` to restore the default. For normal Host runs, set [`device.channel`](docs/CONFIG.md) in the configuration instead. Both choices use Chromium.

Check the `BROWSER` line. The host summary's `device.engine.channel` records the request. The adapter reports `product` and `version` from the running browser. The existing `CHROME` timing label stays the same for both channels.

The test opens a local page in the selected headless browser. A loopback model sends `X` and withholds the end of its stream. The host resolves `X` to a bounded action. The test checks the blue pixels sent to the model and verifies the click before allowing the stream to finish. A missing or late frame can fail this test. This is an ordering check, not a latency guarantee.

The test substitutes a local endpoint for the [fixture configuration](browser/check-reaction.json). Running that configuration directly selects an external provider. Its local-file and coordinate exceptions belong only to the fixture. Read [security and operator guidance](SECURITY.md) before connecting other devices or providers.

## See one run: JSONL, manifest and the local panel

Build the local scripted example from [CONFIG.md §6.1](docs/CONFIG.md) (`scripts/model-script.json` + `local-demo.json`) and start it without `--self-test`; the panel listens on `http://127.0.0.1:17391/` (or whatever URL `hr-host` prints). While it runs:

```sh
curl.exe http://127.0.0.1:17391/summary
curl.exe "http://127.0.0.1:17391/events?since=0"
```

The first `/summary` during startup may be empty; poll `/events?since=0` until events appear. For the latest run in `obs/events.jsonl` (the file appends across runs; `events.jsonl.manifest.json` contains only the latest run's metadata, not event counts):

```sh
node -e "const fs=require('fs');const es=fs.readFileSync('obs/events.jsonl','utf8').trim().split(/\r?\n/).map(JSON.parse);const i=es.findLastIndex(e=>e.kind==='host.started');const r=es.slice(i);const n=k=>r.filter(e=>e.kind===k).length;console.log({run_id:r[0].data.run_id,committed:n('round.committed'),aborted:n('round.aborted'),applied:n('effect.applied')})"
```

This counts from the last `host.started` to the end, so it isolates one run. `exit 0` means a normal stop, not that every fired round committed: always check `round.aborted` beside `applied`. See [OBSERVABILITY.md](docs/OBSERVABILITY.md) for event fields and [RECOVERY.md](docs/RECOVERY.md) for durable checkpoints and the embedded recovery example.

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
