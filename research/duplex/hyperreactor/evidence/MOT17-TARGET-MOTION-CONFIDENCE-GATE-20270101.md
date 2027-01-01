# MOT17 target-motion confidence gate - negative comparison

A two-server gate learned when to substitute a visual residual forecast for the constant-velocity baseline using oracle MOT17 track-conditioned crops. The gate stayed advisory-only and was evaluated on the single MOT17-02-FRCNN split.

| server | visual residual ADE/FDE/p95 FDE | best gated threshold | model fraction | gated ADE/FDE | constant-velocity ADE/FDE |
| --- | --- | ---: | ---: | ---: | ---: |
| GPUHub-A | 1.7750 / 2.9358 / 10.2630 px | 0.30 | 0.8322 | 1.7088 / 2.8263 px | 1.4980 / 2.5064 px |
| GPUHub-B | 1.7400 / 2.9360 / 9.2527 px | 0.90 | 0.0419 | 1.5054 / 2.5188 px | 1.4980 / 2.5064 px |

The learned residual remains worse than constant velocity. GPUHub-A's gate returned to constant velocity for thresholds at or above 0.40. GPUHub-B selected the learned model for only 4.7% of dev samples at threshold 0.50, yet still remained slightly worse. This is preserved as a negative control for future gating work and is not a Trigger candidate.

Source code is mot17_target_motion_confidence_gate.py. Lifecycle probes retained partial defer, stale/cancelled/low-confidence abstention, strict receipt order and execution_authorized=false.
