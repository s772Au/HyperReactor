# Agent collaboration and work queue

This repository accepts work from the ARM64 mainline and other Agent teams through GitHub. The public coordination surface is deliberately small. Use Issues, branches, pull requests and CI so another agent can inspect the exact claim before it is merged.

## Claiming a slice

1. Read `AGENTS.md`, `ROADMAP.md`, and the relevant checkpoint or subsystem guide.
2. Search open pull requests and recent commits before editing. A slice is claimed by a short Issue comment or PR description that names the files, caller, acceptance test and owner label.
3. Create a branch from current `main` with one narrow purpose. Do not modify files already being changed by another open PR unless the PR explicitly hands the files over.
4. Keep provider keys, SSH details, private captures, model binaries and raw evidence outside Git. Public fixtures must be synthetic or redistributable and must state their license.
5. Report a reproducible command, the commit SHA, the observed result and remaining limitation in the PR. A green check is necessary, but it does not replace an independent review of the behavior and scope.

## Queue and resources

Use `docs/RESOURCE-ORCHESTRATION.md` and `research/ops/resource_scheduler.py` for the public, credential-free plan format. A task needs a purpose, priority, required CPU/RAM/GPU or subscription capacity, a lease, a resumable reference and an acceptance gate. Admit only when the resource probe is `ready`. Release every task as `done`, `failed` or `cancelled`, save a digest-only checkpoint before a long run, and run expiry cleanup before reusing a slot.

The local operator queue may contain endpoints and key references. It is not a repository artifact and must never be copied into an Issue, PR, log or public fixture. The public ledger records identifiers and redacted observations only. An unknown Dragonrange probe is not an available resource. A subscription slot is concurrency capacity, while a GPUHub or workstation slot can host independent CPU, RAM and GPU reservations.

Refill a queue when its useful work is nearly exhausted. Do not add work merely to keep a machine busy. A queued item must have a measurable acceptance result, a stop condition and a cleanup or checkpoint action. When a task returns a result, enqueue the next useful task before releasing the slot when possible. Raise priority for a blocked correctness or isolation fix, and leave long experiments below merge-blocking work.

## Non-overlap rule

The mainline owns Host, Trigger lifecycle, permissions, scheduling, receipts and cross-platform contracts. Other teams should prefer provider adapters, local specialist experiments, Linux compatibility and explicitly assigned documentation or tests. If a finding crosses that boundary, open an Issue with a minimal reproduction first. Do not silently widen a PR into a second subsystem.

## Completion checklist

- exact base and head SHAs recorded
- focused tests and `git diff --check` pass
- no secret or private artifact is tracked
- refusal, cancellation, cleanup and stale-result behavior are covered where relevant
- evidence is reproducible by a second agent
- PR status and next unclaimed slice are updated
