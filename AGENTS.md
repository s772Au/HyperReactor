# Working on HyperReactor

Read [the design principles](docs/PHILOSOPHY.md) or [中文设计原则](docs/DESIGN-COMPASS.md), then the module reference and relevant tests. The Rust host is the runtime entry point. A roadmap item is a hypothesis or intention until there is implementation evidence.

For current priorities see the [roadmap](ROADMAP.md), [中文方向与验收](docs/checkpoints/2026-12-29-trigger-directions.md) and the latest [Trigger concurrency checkpoint](docs/checkpoints/2027-01-01-trigger-concurrency.md). Check active branches and pull requests before taking on a shared interface. Identify a caller, a rejection case and an independent task that must keep running.

## Decide at the right scope

- Proceed with local, reversible changes when the public contract is clear. Add a focused test and explain the tradeoff.
- For a change to a default, on-disk format, authorization rule or externally visible protocol, trace the affected callers, identify migration and rollback behavior, and discuss incompatible choices with maintainers.
- Preserve independent work. Check the branch, commit and status before editing. Never publish private captures, histories, tokens or local paths.

## Invariants to verify

1. A Trigger owns its work. Programs and models share admission, lifecycle and stop semantics.
2. Check what a model sees separately from what the host permits. A grant revoked while an effect waits must be respected at commit.
3. Check observation age and scene identity. An expired frame cannot justify a current action.
4. Branch selection changes the next input. It cannot undo a physical action. Recovery must not blindly replay an uncertain effect.
5. Report effects on other workloads. A shorter median can hide starvation, a worse tail or work moved into another thread.
6. Compare old and new procedures on the same inputs. Preserve counterexamples and keep evaluation conditions independent of the candidate.

## Verification and handoff

Use [testing instructions](docs/TESTING.md). Start with a focused local case and run the next wider suite when shared behavior changes. Keep live provider calls and tests on real accounts out of routine runs. Do not weaken a failing assertion or increase a time limit solely to get a green run.

In your handoff, identify the beneficiary, the behavior that must stay intact, the reason for the choice, the test evidence and the remaining risk. Record significant design changes in the relevant public document. Keep private conversations out of the repository.
