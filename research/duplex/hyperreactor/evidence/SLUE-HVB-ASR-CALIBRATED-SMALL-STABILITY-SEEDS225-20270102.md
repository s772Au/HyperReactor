# SLUE-HVB calibrated-small stability diagnostic

Two GPUHub runs with seeds 225 and 226 completed with return code 0. Mean accuracy/F1 were 0.941667/0.941666, non-overlap accuracy was 0.958763, selective accuracy/coverage were 0.983468/0.935567 and mean head-only p95 was 0.195861 ms. Per-seed thresholds diverged to 0.80 and 0.85.

The wave regresses the retry3 advisory candidate, so both 1,197,129-byte checkpoints are `diagnostic-negative-control`. Overlap rows abstain, outputs remain query/none only and execution is disabled. A transient remote-process observation occurred during SFTP/cleanup, but runner records reported return code 0 and complete artifacts before releasing leases.
