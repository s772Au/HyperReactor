# 2027-01-01 · Trigger concurrency and scheduler scan follow-up

## Decision

The Trigger runtime keeps one scheduling authority and one admission contract,
while removing two avoidable sources of cross-branch serialization.

1. Revocation sidecar writes use a mutex per canonical journal path. The lock
   registry is held only while finding or creating the short-lived lock object.
   Read/merge/replace and fsync work are serialized for one archive and can run
   concurrently for unrelated archives.
2. Scheduler, expiry, host wake, preroll and due-item checks iterate an
   append-only candidate index of slots that have been registered. Vacant
   capacity is no longer visited on every pass. Generation and live-state
   checks remain in the existing paths, so slot reuse does not change behavior.

The index is deliberately simple and reversible. It does not introduce a
second scheduler, a background polling loop or a cross-device queue. A future
profile may split the index by source kind or deadline if measurements show
that live candidate counts, rather than unused capacity, are the next limit.

## Evidence

- `history::revocation_journal_lock_tests` verifies both same-journal
  contention accounting and independent-journal progress with the
  `lock-diagnostics` feature.
- `kernel/tests/model_capacity.rs` keeps two Hosts, 128 model branches, two
  model routes and two independent device lanes progressing. The test records
  host-step count and elapsed microseconds as a smoke benchmark while using a
  deterministic step bound for pass/fail.
- The Trigger regression workflow already runs `model_capacity` with the stop,
  wiring, host LLM and voice checks.

## Limits and rollback

The benchmark is synthetic and does not claim provider, GPU, network or device
latency. The scheduler remains single-threaded within one Host, and the
append-only index still visits every registered candidate. If a workload shows
that candidate count is the dominant cost, retain the regression and split the
index by timer and event source after collecting a comparable baseline.
