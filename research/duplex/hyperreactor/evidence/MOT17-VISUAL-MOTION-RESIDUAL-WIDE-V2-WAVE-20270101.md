# MOT17 wider residual visual-motion wave (2027-01-01)

The corrected dual-GPUHub run widened the residual visual-motion network to 16/32/48 CNN channels with a 256/128 residual MLP. The first attempt had a stale reshape width and produced no artifacts. The corrected v2 run completed on both servers.

## Result

Both corrected runs were worse than the constant-velocity baseline. Mean ADE was **2.036225 px** versus **1.498015 px**, mean FDE **3.294921 px** versus **2.506389 px**, and mean p95 FDE **11.084639 px** versus **9.302923 px**. Mean head-only p95 was **0.379118 ms**. The checkpoints are retained as negative controls for Harness regression and are not promoted.

| GPUHub | model ADE | model FDE | model p95 FDE | CV ADE | CV FDE | CV p95 FDE | head p95 | SHA-256 |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | 2.077775 | 3.331686 | 11.520023 | 1.498015 | 2.506389 | 9.302923 | 0.344286 ms | `df9f7d50d089d39fd7c5234344c9a49d073e703cc1d921246a2b684d73b0a0c9` |
| gpuhub-b | 1.994675 | 3.258155 | 10.649254 | 1.498015 | 2.506389 | 9.302923 | 0.413950 ms | `a86af4013cf798fb0dfe91d138c10ae2dc300274d780f4ae8c631348d79ce298` |

All outputs remained advisory and effect-free. Raw frames and derived crops remain private.

