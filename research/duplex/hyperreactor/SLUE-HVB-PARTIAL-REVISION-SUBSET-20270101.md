# SLUE-HVB partial-prefix and revision subset

This bounded, public-summary-only experiment evaluates the HyperReactor duplex Trigger lifecycle on ASAPP SLUE Phase 2 Harper Valley data. Two GPUHub servers used frozen local snapshots of Whisper-tiny and multilingual DistilBERT with a lightweight query/none fusion head.

## Configuration

- 120 training rows and 80 validation rows, balanced across query and none
- Actual audio prefixes decoded at 35%, 70% and 100% offline
- Two independent GPUHub runs, seeds 131 and 132
- Partial events defer, stale revisions abstain, overlap-final events abstain
- Every advice record keeps `execution_authorized=false`

| server | final accuracy | macro-F1 | non-overlap accuracy | selective coverage | selective accuracy | head p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.862500 | 0.862479 | 0.857143 | 0.841270 | 0.905660 | 0.113229 |
| GPUHub-B | 0.887500 | 0.887059 | 0.873016 | 0.888889 | 0.875000 | 0.246411 |
| mean | 0.875000 | 0.874769 | 0.865079 | 0.865079 | 0.890330 | 0.179820 |

Each server produced 320 ordered lifecycle events. Partial defer, stale-revision abstain and overlap-final abstain were all 1.0. Receipt order was strict and no event authorized execution.

This is a bounded smoke subset. It is offline decoder evidence, without live microphone capture, AEC, online partial-decoder timing, device effects or production policy labels. Stop and redirect remain unmapped because SLUE-HVB supplies query/none dialog-act labels only.
