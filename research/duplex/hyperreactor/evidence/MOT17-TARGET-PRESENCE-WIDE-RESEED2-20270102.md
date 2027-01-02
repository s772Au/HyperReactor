# MOT17 wider target-presence reseed wave (2027-01-02)

This independent two-GPUHub wave retrains the wider grayscale crop CNN and 32-unit head on the track-ID separated MOT17-02-FRCNN crop split with seeds 351 and 352. Variant selection is per seed. Trigger replay remains strict and effect-free with `execution_authorized=false` and `effect_invoked=false`.

| GPUHub | seed | selected variant | threshold | accuracy | precision | recall | F1 | AUROC | p95 | checkpoint bytes |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|
| A | 351 | baseline | 0.4 | 0.962283 | 0.952545 | 0.933348 | 0.942849 | 0.993312 | 0.252028 ms | 123,321 |
| B | 352 | focal | 0.5 | 0.959469 | 0.948082 | 0.929295 | 0.938594 | 0.990908 | 0.306057 ms | 123,321 |
| mean | — | — | — | **0.960876** | **0.950314** | **0.931322** | **0.940722** | **0.992110** | **0.279043 ms** | **123,321** |

Relative to the prior wide seeds331/332 mean, this reseed improves accuracy by 0.003865, F1 by 0.005576 and AUROC by 0.001361. Mean head p95 increases by 0.014771 ms, so it is an accuracy-oriented advisory candidate with an explicit latency caveat.

This remains oracle-box crop evidence. It does not establish detector proposals, association, camera calibration or physical effects. Raw frames and derived crops are excluded. Checkpoint SHA-256 values are `a69d86bcd67aaeb30fc36840791ef237ccd8bfff9ad432dfebf2153c5d05b927` and `47c9e56f161b891184bd8f1ae7ee06246601b0402392b522f71e8db18db0e0bb`.

The machine-readable result is [mot17-target-presence-wide-reseed2-20270102.json](mot17-target-presence-wide-reseed2-20270102.json).
