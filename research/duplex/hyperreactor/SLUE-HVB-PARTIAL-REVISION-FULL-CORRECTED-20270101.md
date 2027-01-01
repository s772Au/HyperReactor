# SLUE-HVB full corrected partial-prefix and revision evaluation

This public summary records the explicit full rerun of the HyperReactor duplex Trigger lifecycle evaluation on ASAPP SLUE Phase 2 Harper Valley. Two GPUHub servers used frozen local Whisper-tiny and multilingual DistilBERT snapshots with a lightweight query/none fusion head.

## Configuration

- 500 training rows and 240 validation rows
- Actual audio prefixes decoded at 35%, 70% and 100% offline
- Two independent GPUHub runs, seeds 151 and 152
- 480 partial events per server defer
- Stale revisions and overlap-final events abstain
- Every advice record keeps `execution_authorized=false`

| server | final accuracy | macro-F1 | non-overlap accuracy | selective coverage | selective accuracy | head p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.900000 | 0.899889 | 0.907216 | 0.943299 | 0.928962 | 0.188298 |
| GPUHub-B | 0.883333 | 0.883301 | 0.896907 | 0.938144 | 0.923077 | 0.161542 |
| mean | 0.891667 | 0.891595 | 0.902062 | 0.940722 | 0.926019 | 0.174920 |

Each server produced 960 ordered lifecycle events. Partial defer, stale-revision abstain and overlap-final abstain were all 1.0. Receipt order was strict and no event authorized execution.

This is offline decoder evidence. It does not measure live microphone capture, AEC, online partial-decoder timing, device effects or production policy labels. Stop and redirect remain unmapped because SLUE-HVB supplies query/none dialog-act labels only.
