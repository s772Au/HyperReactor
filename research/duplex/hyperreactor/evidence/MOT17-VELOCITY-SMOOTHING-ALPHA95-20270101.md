# MOT17 velocity smoothing alpha=.95 wave (2027-01-01)

This formal two-GPUHub replay evaluates an EMA velocity smoother with `alpha=0.95` and a 10.0-pixel acceleration threshold. Acceleration is computed as the pixel-space vector norm with `[1920,1080]` scaling. This corrected implementation does not use the earlier mean-image-dimension unit error.

## Metrics

| server | ADE CV | ADE alpha=.95 | FDE CV | FDE alpha=.95 | p95 CV | p95 alpha=.95 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 1.424315 | 1.389735 | 2.388442 | 2.328570 | 9.219539 | 9.215521 |
| GPUHub-B | 1.202917 | 1.178622 | 2.044006 | 2.001392 | 8.014825 | 8.062647 |
| mean | 1.313616 | 1.284179 | 2.216224 | 2.164981 | 8.617182 | 8.639084 |

GPUHub-A improves all three metrics. GPUHub-B improves ADE and FDE, while p95 FDE regresses by 0.047823 px. The mean trade-off is ADE -0.029438 px, FDE -0.051243 px and p95 +0.021903 px. This is therefore a **mixed Pareto advisory comparison**. It is not a default and must not be promoted as a Trigger policy.

## Contract and limitations

- `execution_authorized=false`, advisory-only output, no device effects.
- Partial input defers. Stale, cancelled and low-confidence observations abstain.
- This uses one MOT17-02-FRCNN sequence, oracle track centers and a track-ID split. Detector association, calibration, camera variation and physical effects are unmeasured.
- Raw frames, private datasets and heavy model snapshots are excluded.

Machine-readable details are in [mot17-velocity-smoothing-alpha95-20270101.json](mot17-velocity-smoothing-alpha95-20270101.json). The source adapter is [mot17_velocity_smoothing_fixed.py](../mot17_velocity_smoothing_fixed.py). Both tiny checkpoints are listed in `checkpoints/20270101/manifest.json`.
