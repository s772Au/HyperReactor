# SLUE-HVB Whisper-small hidden48 weighted partial-revision diagnostic

This dual-GPUHub wave reduces the frozen Whisper-small plus DistilBERT fusion head to 48 hidden units while retaining 1.5x final-revision weighting and offline 35/70/100 percent prefix augmentation. The lifecycle contract remains partial-defer, overlap-abstain and effect-free.

| metric | GPUHub-A | GPUHub-B | mean |
|---|---:|---:|---:|
| final accuracy | 0.904167 | 0.891667 | 0.897917 |
| macro-F1 | 0.904125 | 0.891546 | 0.897836 |
| non-overlap accuracy | 0.927835 | 0.912371 | 0.920103 |
| selective accuracy | 0.945652 | 0.924324 | 0.934988 |
| selective coverage | 0.948454 | 0.953608 | 0.951031 |
| head p95 ms | 0.166247 | 0.145846 | 0.156047 |

Compared with the public hidden64 weighted head, mean accuracy drops from 0.918750 to 0.897917, mean head p95 rises from 0.153554 ms to 0.156047 ms, while each checkpoint shrinks from 409,737 to 311,113 bytes. The 2.08 percentage-point quality loss and latency regression make hidden48 a diagnostic lower bound, not an advisory deployment candidate.

A SHA-256 `7235ba7e4f2d4e2c1dc51b95c0a3be6d2f680a43a783bb3970dd97ae6aea2bd8`
B SHA-256 `5faba873acf35f9c1c0d7e27c560551f89a8bbaf5aa0c674e88f2cac312e9748`
