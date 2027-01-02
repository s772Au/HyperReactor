# MOT17 velocity-smoothing alpha95t6 reseed wave (2027-01-02)

This independent two-GPUHub annotation-only wave retrains the alpha=0.95, acceleration-threshold=6 px velocity smoother with seeds 241 and 242. It uses oracle track centers and preserves strict effect-free Trigger replay with `execution_authorized=false` and `effect_invoked=false`.

| GPUHub | seed | selected-gate ADE | CV ADE | selected-gate FDE | CV FDE | selected-gate p95 FDE | CV p95 FDE | ADE delta | FDE delta | p95 delta | bytes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| A | 241 | 1.391216 | 1.424315 | 2.331293 | 2.388442 | 9.215521 | 9.219539 | -0.033099 | -0.057149 | -0.004018 | 1,383 |
| B | 242 | 1.178964 | 1.202917 | 2.001951 | 2.044006 | 8.000493 | 8.014825 | -0.023954 | -0.042054 | -0.014332 | 1,383 |
| mean | — | **1.285090** | **1.313616** | **2.166622** | **2.216224** | **8.608007** | **8.617182** | **-0.028526** | **-0.049602** | **-0.009175** | **1,383** |

The pair is retained as a `pareto-advisory-candidate` for the small oracle-track quality improvement. It remains annotation-only and does not measure detector recall, association, camera calibration or physical capture. Checkpoint SHA-256 values are `6b631dea8a9b12c8af6a0cd18a3e1577921c000fe1e14f4981d633b2744463c9` and `30bdd0fe2140c309a57b3903f8db63c39eb9a1cf3680f778e1ddc0b142558f99`.

The machine-readable result is [mot17-velocity-smoothing-alpha95t6-reseed2-20270102.json](mot17-velocity-smoothing-alpha95t6-reseed2-20270102.json).
