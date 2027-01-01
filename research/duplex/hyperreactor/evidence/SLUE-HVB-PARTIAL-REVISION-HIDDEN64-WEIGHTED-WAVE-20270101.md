# SLUE-HVB Whisper-small hidden64 weighted partial-revision wave

This dual-GPUHub wave reduces the frozen Whisper-small plus DistilBERT fusion head to 64 hidden units and weights final revision examples 1.5x. Offline 35/70/100 percent prefixes remain partial-defer, overlap-abstaining and effect-free.

| metric | GPUHub-A | GPUHub-B | mean |
|---|---:|---:|---:|
| final accuracy | 0.929167 | 0.908333 | 0.918750 |
| macro-F1 | 0.929165 | 0.908327 | 0.918746 |
| non-overlap accuracy | 0.958763 | 0.943299 | 0.951031 |
| selective accuracy | 0.978378 | 0.961957 | 0.970167 |
| selective coverage | 0.953608 | 0.948454 | 0.951031 |
| head p95 ms | 0.164536 | 0.142572 | 0.153554 |

Compared with the public 96-unit compact head, mean accuracy rises from 0.914583 to 0.918750, p95 falls from 0.160483 ms to 0.153554 ms and each checkpoint shrinks from 606,985 to 409,737 bytes. This is an advisory latency/footprint candidate.

A SHA-256 `5ab33f22ccf45a0f6aaf4438023400b7ee2b04d321bbf7d3dea2a80518e2ac48`
B SHA-256 `5c315cf4e39bac912d8f053dbe1d7c482dfa7203c340bb85f11d00f269ce87fa`
