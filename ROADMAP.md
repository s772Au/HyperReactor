# Roadmap

This is an early alpha. The source, tests and [public baseline](docs/BASELINE.md) describe what can be exercised today. These priorities are open to revision based on reproducible results.

## Now · Make the first run and the timing model reliable

- Keep the keyless Trigger example, offline model fixtures and real-browser checks reproducible on a clean checkout.
- Exercise cold browser start, nonzero host clocks, slow captures and delayed navigation. Report frame age and rejection reasons. Preserve fail-closed behavior on stale observations.
- Reduce large-image assembly cost. The research target for the eight-image case is P99 below 1 ms on a documented controlled machine. Repeated-load evidence is still missing. Include the cost of serialization and completion.

## Next · Keep independent work responsive

Compare light and heavy workloads with identical arrival traces. Report tail latency, completed work by class, longest wait, cancellation and cleanup. Include a case with sustained arrivals that could starve one class. Establish a repeatable benchmark with raw samples, 10,000 observations per configuration, five runs and a longer stability run before making performance claims.

## Research · Longer tasks and better procedures

- **Context policy.** Compare fixed-prefix loops for Ring 2, selective prefix replacement for Ring 1, and branch synthesis for Ring 0. Check the actual next request and provider cache accounting independently.
- **SIC and Super Agent coordination.** Explore the proposed SIC-SA integration using Trigger-based delegation, bounded concurrency and durable handoffs. No external implementation is bundled or required.
- **Harness-level recursive self-improvement.** Version candidate procedures, test on held-out tasks and retain evidence of regressions. Evaluate improvements to the selection process over several iterations under fixed budgets.

Real-provider evaluation requires separately authorized access and a spending limit. Independent clean-room evaluation, safety review of new deployment environments and long-run performance remain open. No paid API call is required for a contribution.

[Starter tasks](CONTRIBUTING.md#starter-tasks) · [Design rationale](docs/PHILOSOPHY.md)
