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

The index remains simple and reversible. It now keeps static partitions for
timer candidates, provider/model routes and configured expiry instants. Host
wake selection uses the expiry tree instead of rescanning every slot. Contract
ready collection walks the model-route buckets, while legacy schedule-only
slots remain with Harness. Device identity stays at the Host and
resource-coordinator boundary because one Host owns one device adapter.
The cross-device runner maps local, Dragonrange and GPUHub resources to model
pools without changing the Trigger contract.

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
- `research/ops/mixed_load_bench.py` runs a redacted mixed device/model load
  against the resource plan. Its default path is synthetic and deterministic.
  An explicit `--real-provider` opt-in can exercise a configured endpoint while
  keeping keys and payloads outside the repository.
- The pre-fix provider-only Dragonrange probe completed 24/24 requests with
  aggregate p50 1437.7 ms and p95 2157.7 ms. It is retained as a
  provider-only baseline. After the lease-lifetime fix, a controlled
  live-provider run with six mixed-load branches admitted five and refused one
  while five device/provider lease pairs remained held through their provider
  futures. The five admitted requests completed successfully, with peak
  in-flight 5, p50 1501.7 ms and p95 1507.9 ms. GPUHub probes for the two
  named device resources returned `ok`. The provider requests originated on
  Dragonrange, so this validates coordinator/provider orchestration and lease
  contention. It does not claim GPU kernel saturation or simultaneous physical
  execution on every named device.

## Limits and rollback

The checked-in benchmark does not claim provider, GPU, network or device
latency. A live run needs an authenticated provider adapter and a host-side
resource plan. The scheduler remains single-threaded within one Host, while
model and device parallelism is supplied by separate Hosts and the coordinator.
The event-opportunity pass still visits the registered candidates. If that pass
dominates a measured workload, the next safe step is a state-change index for
pending offers and Grace rounds rather than a second scheduler authority.
