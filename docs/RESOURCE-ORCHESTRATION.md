# Resource orchestration ledger

`research/ops/resource_scheduler.py` defines the public
`hyperreactor.resource-plan/1` state format. It is a small, deterministic
ledger for coordinating experiments and deployment checks. The module does
not connect to GPUHub, DR, SSH, or a model provider. An adapter may project a
redacted observation into this format, then a runner can reserve capacity and
write an audit event.

## Resource records

Each resource has a lowercase ID, a kind, an architecture label, free-form
labels, capacity, state, and optional expiry and probe timestamps. Capacity is
explicitly reserved across CPU threads, RAM GiB, GPU count, aggregate GPU VRAM
GiB, and subscription concurrency. A subscription resource uses
`architecture: "api"` and must expose a positive concurrency value. Other
resources expose zero subscription concurrency.

The initial public labels are intentionally provider-neutral. They can refer
to the two GPUHub slots as `gpuhub-a` and `gpuhub-b`, the x86 validation host
as `dragonrange`, and the three model-provider pools as `deepseek-go-1`,
`deepseek-go-2`, and `deepseek-pro`. Labels are identifiers only. They must not
contain addresses, ports, cookies, tokens, passwords, or private paths.

Resource state `unknown` is valid. It is the state to use when a DR probe or
provider adapter cannot establish a current observation. Unknown resources
cannot be admitted until an independent adapter reports `ready`.

## Tasks and leases

Tasks carry a purpose, priority from 0 through 100, required capacity, queue
time, optional deadline, optional lease expiry, and a resumable context. An admitted task materializes opaque `run_id`, `profile_id`, and `observation_id` identifiers when they are absent. These identifiers are unique within a plan and let a local adapter allocate separate browser profiles and observation directories without placing private paths in the public ledger. The
queue order is deterministic. Higher priority wins, then earlier queue time,
then task ID. `admit` performs a copy-on-write admission check and records the
allocation and lease. GPU indices are exclusive within one resource. GPU VRAM,
CPU, RAM, and subscription concurrency are additive reservations.

`cleanup_expired` is safe to run repeatedly. It marks expired resources and
expires running tasks whose lease elapsed or whose allocated resource expired.
Expired allocations are released and an event records the reason. A task past
its deadline is marked expired when admission is attempted.

`release_task` is the normal completion path. It accepts `done`, `failed`, or
`cancelled`, clears the allocation and lease, and writes a `released` or
`failed` event. Releasing a task twice is rejected, so a runner cannot silently
double-free a reservation.

## Checkpoints and events

`save_checkpoint` stores only a short label, a SHA-256 digest, and a timestamp.
It deliberately excludes filesystem paths and payloads, so the ledger can be
published without leaking private evidence. Event records have monotonic
sequence numbers and identify the resource. Probe events have a null task ID
because they describe resource observation rather than task execution.

The `state_digest` function hashes canonical JSON for handoff between agents.
It is suitable for a resume note or CI artifact. The ledger itself is not a
live monitor and does not claim that a reservation is still running after its
lease has expired.

## Example and local checks

`research/ops/resource-plan.example.json` is a synthetic, credential-free
starting plan. Validate it with:

```text
python research/ops/resource_scheduler.py validate research/ops/resource-plan.example.json
```

Run the focused tests with:

```text
python -m unittest discover -s research/ops -p "test_*.py" -v
```

Provider adapters should update `probe_at_us`, `state`, and expiry fields from
their own authenticated channels. Credentials remain outside this schema and
outside the repository.
