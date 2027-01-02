# MOT17 target-presence mild jitter calibration diagnostic

Two GPUHub runs with seeds 401 and 402 used affine crop jitter with translation plus or minus 5 percent and train-only temperature calibration. Both runs completed with exit code 0 and released their leases.

Seed 401 original-dev accuracy/F1 were 0.962096/0.944863 and jittered-dev accuracy/F1 were 0.957392/0.938199 at temperature 0.95. Seed 402 reached 0.875028/0.776840 and 0.909230/0.847886 at temperature 2.15. Mean original-dev accuracy/F1 were 0.918562/0.860851, mean jittered-dev accuracy/F1 were 0.933311/0.893043 and mean head-only p95 was 0.244975 ms.

The large cross-seed divergence and seed-402 collapse make both checkpoints `diagnostic-negative-control`. The head remains oracle-box, advisory-only and effect-free.
