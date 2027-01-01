# SLUE-HVB hidden64 partial-revision threshold 0.85 diagnostic wave (2027-01-01)

This dual-GPUHub wave keeps frozen Whisper-small and DistilBERT encoders, a 64-unit fusion head, 1.5x final-prefix loss weighting and 35/70/100 percent audio-prefix augmentation. Partial inputs defer, overlaps abstain, and execution remains advisory.

| GPUHub | final accuracy | macro-F1 | non-overlap accuracy | selective accuracy @ 0.85 | coverage @ 0.85 | head p95 | checkpoint bytes |
|---|---:|---:|---:|---:|---:|---:|---:|
| gpuhub-a | 0.916667 | 0.916661 | 0.938144 | 0.965909 | 0.907216 | 0.257223 ms | 409737 |\n| gpuhub-b | 0.908333 | 0.908333 | 0.932990 | 0.958084 | 0.860825 | 0.151875 ms | 409737 |\n
Mean final accuracy is **0.912500**, macro-F1 **0.912497**, non-overlap accuracy **0.935567**, selective accuracy **0.961996** at coverage **0.884021**, and head-only p95 **0.204549 ms**.

Against the hidden64 weighted threshold-0.70 baseline (mean final accuracy 0.918750, non-overlap accuracy 0.951031, selective accuracy 0.970167, coverage 0.951031, p95 0.153554 ms), this threshold loses quality, coverage and latency. It is retained as diagnostic calibration evidence and is not promoted as a default.

Checkpoint SHA-256 values are recorded in the machine-readable evidence JSON. Base-model caches, raw audio and private manifests are excluded.
