# SLUE-HVB Whisper-small compact partial-revision wave (2027-01-01)

This dual-GPUHub wave keeps the frozen Whisper-small and DistilBERT encoders but reduces the fusion head hidden layer from 192 to 96 units. The same 500/240 SLUE-HVB split and 35/70/100 percent prefix augmentation are used. Partial inputs defer, overlap abstains, and execution remains advisory.

## Latency-oriented Pareto result

Against the paired 192-unit Whisper-small head, mean final accuracy moved from **0.916667** to **0.914583**, macro-F1 from **0.916610** to **0.914491**, and head-only p95 from **0.184876 ms** to **0.160483 ms**. This is a latency-oriented candidate rather than a replacement for the accuracy-oriented head.

| GPUHub | final accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 | checkpoint SHA-256 |
|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | 0.929167 | 0.929156 | 0.963918 | 0.978261 | 0.948454 | 0.147343 ms | `fedcbfabbd538e2241893d2e6050b303bc9794ae56646c5f615cb9173b425b78` |
| gpuhub-b | 0.900000 | 0.899826 | 0.917526 | 0.945055 | 0.938144 | 0.173623 ms | `813397aab8bcfbb6c2b722d84aba8164939935244b66e1ea1fa71512ec396ce8` |

The two compact checkpoints are small head-only files. Base-model caches, raw audio and private manifests remain excluded.

