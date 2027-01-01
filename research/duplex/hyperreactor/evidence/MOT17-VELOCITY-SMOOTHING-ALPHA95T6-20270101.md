# MOT17 velocity smoothing alpha=.95 threshold=6px wave (2027-01-01)

This formal two-GPUHub replay evaluates an EMA velocity smoother with `alpha=0.95` and a 6.0-pixel acceleration threshold. Acceleration is computed as the pixel-space vector norm with `[1920,1080]` scaling. The corrected implementation does not use the earlier mean-image-dimension unit error.

## Metrics

| server | ADE CV | ADE alpha=.95/6px | FDE CV | FDE alpha=.95/6px | p95 CV | p95 alpha=.95/6px |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 1.424315 | 1.391216 | 2.388442 | 2.331293 | 9.219539 | 9.215521 |
| GPUHub-B | 1.202917 | 1.178964 | 2.044006 | 2.001951 | 8.014825 | 8.000493 |
| mean | 1.313616 | 1.285090 | 2.216224 | 2.166622 | 8.617182 | 8.608007 |

Both servers improve ADE, FDE and p95 FDE. Mean deltas are ADE -0.028526 px, FDE -0.049602 px and p95 -0.009175 px. This is an **advisory Pareto comparison candidate** for Harness evaluation. It is not a production default or a Trigger authorization. Independent-sequence and detector-proposal validation remain required.

## Contract and limitations

- `execution_authorized=false`, advisory-only output, no device effects.
- Partial input defers. Stale, cancelled and low-confidence observations abstain.
- This uses one MOT17-02-FRCNN sequence, oracle track centers and a track-ID split. Detector association, calibration, camera variation and physical effects are unmeasured.
- Raw frames, private datasets and heavy model snapshots are excluded.

Machine-readable details are in [mot17-velocity-smoothing-alpha95t6-20270101.json](mot17-velocity-smoothing-alpha95t6-20270101.json). The source adapter is [mot17_velocity_smoothing_fixed.py](../mot17_velocity_smoothing_fixed.py). Both tiny checkpoints are listed in `checkpoints/20270101/manifest.json`.
