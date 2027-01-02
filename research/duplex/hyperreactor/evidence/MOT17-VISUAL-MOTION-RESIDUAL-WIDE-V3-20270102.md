# MOT17 visual-motion residual wide-v3 diagnostic wave (2027-01-02)

This independent two-GPUHub wave retrains the wide visual residual motion head with seeds 301 and 302 on the private MOT17-02-FRCNN oracle-box crop split. Trigger replay remains strict and effect-free with `execution_authorized=false` and `effect_invoked=false`.

| GPUHub | seed | model ADE | CV ADE | model FDE | CV FDE | model p95 FDE | CV p95 FDE | ADE delta | FDE delta | p95-FDE delta | head p95 | bytes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| A | 301 | 2.052132 | 1.498015 | 3.295838 | 2.506389 | 10.710400 | 9.302923 | +0.554117 | +0.789449 | +1.407476 | 0.336589 ms | 553,949 |
| B | 302 | 1.853517 | 1.498015 | 3.030496 | 2.506389 | 11.087710 | 9.302923 | +0.355502 | +0.524107 | +1.784787 | 0.419841 ms | 553,949 |
| mean | — | **1.952824** | **1.498015** | **3.163167** | **2.506389** | **10.899055** | **9.302923** | **+0.454809** | **+0.656778** | **+1.596132** | **0.378215 ms** | **553,949** |

Both seeds are worse than the constant-velocity baseline on ADE, FDE and p95 FDE. Relative to the prior wide-v2 seeds281/282, deltas improve modestly but remain positive, so both checkpoints are retained as `negative-control` diagnostic artifacts and are not advisory candidates.

This remains oracle-box crop evidence. It does not establish detector proposals, association, camera calibration or 3D motion. Raw frames and derived crops are excluded. Checkpoint SHA-256 values are `0dd22d99368e93d5facf910cb983e334112882176d0d94efb98c7560e96439d0` and `5b7ab8e93c373aac5de1d8cdf37d3da61c08c12b6d02ae0aafd94aea293afe01`.

The machine-readable result is [mot17-visual-motion-residual-wide-v3-20270102.json](mot17-visual-motion-residual-wide-v3-20270102.json).
