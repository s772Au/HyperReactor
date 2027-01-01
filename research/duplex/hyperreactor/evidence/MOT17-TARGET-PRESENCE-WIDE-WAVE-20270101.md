# MOT17 wider target-presence wave (2027-01-01)

This dual-GPUHub wave widens the grayscale crop CNN from 8/16/24 channels to 16/32/48 and uses a 32-unit head. It keeps the same track-ID separated MOT17-02-FRCNN crop split and advisory Trigger replay.

## Pareto result

Against the previous target-presence Pareto head, mean accuracy moved from **0.951437** to **0.957010**, macro-F1 from **0.926663** to **0.935146**, AUROC from **0.988750** to **0.990749**, and head-only p95 from **0.242629 ms** to **0.264271 ms**. The wider model is an accuracy-oriented candidate with a measured latency cost.

| GPUHub | variant | accuracy | precision | recall | F1 | AUROC | p95 | SHA-256 |
|---|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | low_lr | 0.952826 | 0.933584 | 0.924229 | 0.928883 | 0.988300 | 0.238100 ms | `665701294c14e36fab51fa1d4a23f8c0a8ee0822196f7ddca4a9216078cfacb6` |
| gpuhub-b | low_lr | 0.961195 | 0.947639 | 0.935262 | 0.941410 | 0.993199 | 0.290443 ms | `9ddba5d43c1031201c674f942c381a426ea31b5f96d01d179f31d77369424f58` |

This remains oracle-box crop evidence. It does not establish detector proposals, association, camera calibration or physical effects.

