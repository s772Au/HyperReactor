# MOT17 narrow target-presence wave (2027-01-01)

This dual-GPUHub wave narrows the grayscale crop CNN to 4/8/12 channels with an 8-unit head, keeping the same track-ID separated MOT17-02-FRCNN crop split and advisory replay.

## Pareto result

Against the previous target-presence Pareto head, mean accuracy moved from **0.951437** to **0.955791**, macro-F1 from **0.926663** to **0.934023**, AUROC from **0.988750** to **0.990292**, and head-only p95 from **0.242629 ms** to **0.230075 ms**. This narrow model improves the measured dev-set frontier and is a candidate for low-latency Harness experiments.

| GPUHub | variant | accuracy | precision | recall | F1 | AUROC | p95 | SHA-256 |
|---|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | baseline | 0.955753 | 0.925815 | 0.942806 | 0.934233 | 0.990944 | 0.203365 ms | `fe0edfbe6dc3373bb5be55c9134454a7171f925b2145df88e4aa62eb8d39700f` |
| gpuhub-b | baseline | 0.955828 | 0.932817 | 0.934812 | 0.933813 | 0.989639 | 0.256785 ms | `ee4d175d7c1826f002661cff150e71a810acc1738278de8444833d1f9530f3ae` |

This remains oracle-box crop evidence. It does not establish detector proposals, association, camera calibration or physical effects.

