# About this public snapshot

This is the first public alpha of HyperReactor. It starts a new Git history. The import was selected from the Rust runtime, tests, example workers, local Chrome adapter and module references. It also includes work on clock notices, relative browser startup timing, ordered vision turns and generation of the documented hot-expiry behavior.

The public tree adds a first-run configuration, a bounded scheduling example, guides and contribution workflows. The panel now reads the retained event batch and its cursor from one snapshot. That prevents an event arriving during response formatting from being skipped by a client that advances to the returned cursor.

The Rust test target for emission-time regressions is named `regress_emission_time`. Its earlier executable name caused a Windows launch failure on one ARM64 environment. The assertions are unchanged.

## Interpreting the data

- The two short JSONL files under `kernel/benchmarks` are protocol replay inputs. They contain numeric measurements, flags and short sample commands. The transport tests reconstruct event streams from them. They are not a current provider or latency benchmark.
- The Chrome examples run on local fixture pages. A successful mock-model test does not establish provider availability, cache behavior or performance on other sites.
- Historical design identifiers and selected past measurements in the Chinese module references describe their original experiments. They do not certify the public tree.
- Raw development conversations, task assignments, private assessment archives, internal branch history, experimental scheduler patches and generated binaries are excluded.

See [how to run the checks](TESTING.md), [current limitations](../ROADMAP.md) and [operator safety](../SECURITY.md).
