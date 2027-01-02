# MOT17 geometry-motion reseed3 (2027-01-02)

Status: **diagnostic / negative control**. Seeds 381/382 produce a geometry residual that is dramatically worse than constant velocity. Mean ADE/FDE/p95 FDE are **38.078167/39.089746/116.442818 px** versus constant velocity **1.498015/2.506389/9.302923 px**. Mean head-only p95 is **0.118750 ms**, but latency does not offset the quality regression.

The pair uses oracle track-conditioned boxes and remains strictly effect-free with `execution_authorized=false`, `effect_invoked=false`, ordered receipts and abstention on partial, stale, cancelled or low-visibility input. It is not a default model.

Checkpoints:

- `mot17-geometry-motion-reseed3-gpuhub-a-20270102.pt` (seed 381, 55551 bytes, SHA-256 `1c64a2fd285d35bed03a50a4e5a3540005f6b4bb79baf883b1653dae39f345cc`)\n- `mot17-geometry-motion-reseed3-gpuhub-b-20270102.pt` (seed 382, 55551 bytes, SHA-256 `be952e05abf688fe5177d04aacfb08157fcff584043f62f956c960ccb26228d5`)\n