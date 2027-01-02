# SLUE-HVB hidden64 partial-revision stable-seed diagnostic

Two GPUHub runs with seeds 223 and 224 completed with return code 0. Final accuracy/F1 were 0.908333/0.908276 and 0.904167/0.904032. Mean final accuracy/F1 were 0.906250/0.906154, non-overlap accuracy was 0.927835, selective accuracy/coverage were 0.951426/0.953608 and mean head-only p95 was 0.118563 ms.

Partial rows deferred at rate 1.0 and overlap rows were forced to abstain. The pair regresses the published hidden64 weighted candidate, so both 409,737-byte checkpoints are `diagnostic-negative-control`. Outputs remain query/none only, effect-free and execution-disabled.

The local queue/PID observation briefly showed remote processes exiting before artifact retrieval, but both runner records subsequently reported return code 0, complete result files and released leases. This transient observation does not alter the verified artifact status.
