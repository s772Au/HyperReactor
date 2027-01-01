# Robust specialist third wave

This note records an additional independent-seed wave for the read-only target observer and advisory motion forecaster.

## Coverage

- Target seeds 81, 84 and 86 ran across GPUHub-A and GPUHub-B.
- Motion seeds 83, 85 and 87 ran across GPUHub-A and GPUHub-B.
- The resource queue ended at revision 400 with zero active leases.

## Aggregate observations

| slice | model metric | baseline metric | model better fraction |
| --- | ---: | ---: | ---: |
| target clean center MAE | 0.025680 normalized | — | — |
| target partial-occlusion center MAE | 0.030360 normalized | — | — |
| motion clean MAE | 0.951610 px | 2.116212 px | 0.744303 |
| motion missing/outlier/irregular MAE | 2.568668 px | 4.846308 px | 0.688721 |
| motion heavy-occlusion MAE | 3.645089 px | 6.557463 px | 0.708252 |

The target observer reports a read-only observation. The motion forecast remains advisory. Neither model emits a device coordinate or an effect.

All scenes and trajectories are synthetic. These results do not establish camera calibration, real-world trajectory accuracy, actuator behavior or production latency.
