# MOT17 fixed velocity-smoothing gate · negative control · 2027-01-01

This two-server validation tested a small gate that applies a fixed velocity smoother only when the observed acceleration is at most 0.4 px. The base velocity is weighted with alpha 0.7. The input is the MOT17-02-FRCNN annotation track center history, and all output remains advisory.

| server | constant velocity ADE/FDE/p95 | selected gate ADE/FDE/p95 | delta ADE/FDE/p95 |
| --- | --- | --- | --- |
| GPUHub-A | 1.424315 / 2.388442 / 9.219539 px | 1.424314 / 2.388442 / 9.219539 px | -0.000000 / -0.000000 / 0.000000 |
| GPUHub-B | 1.202917 / 2.044006 / 8.014825 px | 1.202917 / 2.044005 / 8.014825 px | -0.000000 / -0.000000 / 0.000000 |

The apparent gains are below measurement precision, so the gate is retained as a negative control and is not a production candidate. A previous offline calculation reported larger gains because it scaled acceleration with the mean image dimension instead of the vector norm. That calculation is excluded from the evidence.

The source is `mot17_velocity_smoothing_fixed.py`. The two 1,383-byte checkpoints are included in the public checkpoint manifest for Harness regression. Both servers retained strict receipt order, partial defer, stale/cancelled/low-confidence abstention and `execution_authorized=false`.
