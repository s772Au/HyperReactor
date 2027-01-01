# SLUE-HVB Whisper-small partial-revision wave (2027-01-01)

This dual-GPUHub wave trains a frozen Whisper-small plus DistilBERT fusion head on ASAPP SLUE-HVB. Each training utterance is augmented with 35%, 70% and 100% transcript prefixes. Partial inputs are always deferred, overlap is always abstained, and the model remains advisory with `execution_authorized=false`.

## Pareto result

Against the selected Whisper-tiny full-corrected-v2 baseline, the two-server mean final accuracy moved from **0.891667** to **0.918750** and macro-F1 from **0.891595** to **0.918729**. Mean non-overlap accuracy moved from **0.902062** to **0.943299**. Mean selective accuracy moved from **0.926019** to **0.954770**, while head-only p95 latency increased from **0.174920 ms** to **0.209268 ms**. This is an accuracy-oriented advisory candidate with a latency trade-off.

| GPUHub | final accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 | checkpoint SHA-256 |
|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | 0.904167 | 0.904125 | 0.927835 | 0.941799 | 0.974227 | 0.227241 ms | `84c94bccd16c27875b3ecc0056140698ebd8e2d7d014e9e07b4984767ab3ed80` |
| gpuhub-b | 0.933333 | 0.933333 | 0.958763 | 0.967742 | 0.958763 | 0.191296 ms | `be1f1088ddfacc1dd39119b1edd94a2ba9a8faf74fab335de5109f21c32b8693` |

## Reproduction and scope

The published checkpoints are small head-only files. The Whisper and DistilBERT base-model caches, raw audio and private manifests remain excluded. This wave does not grant Trigger execution authority and does not validate live microphone capture, AEC or transport timing.

