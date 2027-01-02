# MOT17 target-presence proposal-aware jitter calibration

Two GPUHub runs with seeds 391 and 392 trained the target-presence head using affine crop jitter with translation plus or minus 10 percent and scale 0.90 to 1.10, followed by train-only temperature calibration. Both runs completed with exit code 0 and released their leases.

Mean original-dev accuracy/F1 were 0.951700/0.929003. Mean three-repeat jittered-dev accuracy/F1 were 0.949617/0.927089. Mean head-only p95 was 0.234088 ms. The reseed3 target-presence baseline was accuracy/F1/p95 0.963090/0.944871/0.266479 ms, so this wave regressed quality despite testing crop tolerance.

Both checkpoints are marked `diagnostic-negative-control`. The head remains oracle-box, advisory-only and effect-free. It does not authorize Trigger effects or measure detector recall, association, stale-frame refusal or host acknowledgement latency.
