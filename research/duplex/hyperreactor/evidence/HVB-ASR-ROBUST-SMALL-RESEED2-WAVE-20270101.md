# SLUE-HVB Whisper-small robust head reseed wave

This independent two-server reseed froze Whisper-small and multilingual DistilBERT, then trained a query/none fusion head on decoder transcripts from the same 740-row bounded SLUE-HVB slice. Overlap rows remain forced abstentions, and the Trigger replay keeps `execution_authorized=false` and `effect_invoked=false`.

| server | seed | all accuracy | macro-F1 | non-overlap accuracy | selective coverage | selective accuracy | head p95 (ms) | checkpoint bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 401 | 0.954167 | 0.954147 | 0.974227 | 0.969072 | 0.978723 | 0.170357 | 1,197,065 |
| GPUHub-B | 402 | 0.945833 | 0.945832 | 0.963918 | 0.974227 | 0.978836 | 0.166003 | 1,197,065 |
| mean | ¡ª | **0.950000** | **0.949990** | **0.969072** | **0.971649** | **0.978780** | **0.168180** | **1,197,065** |

Relative to the prior robust-small seeds161/162 mean (accuracy 0.941667, macro-F1 0.941658, non-overlap accuracy 0.963918, selective coverage 0.969072, selective accuracy 0.976077, p95 0.176858 ms), this reseed improves all-row accuracy by 0.008333, macro-F1 by 0.008332, non-overlap accuracy by 0.005155, selective accuracy by 0.002702 and p95 by -0.008678 ms. It is an advisory candidate, not a production promotion.

Checkpoint SHA-256 values are `119e41bd14d6c1a50f0fccf4159991ca3c0ad30976ef483910149168698def89` and `5b7cbf88e8022f53db59cea0d4f5ed0d14757593ceaa67df6d91102a32b60122`. Base snapshots, raw audio and private transcripts remain excluded.

The machine-readable result is [hvb-asr-robust-small-reseed2-wave-20270101.json](hvb-asr-robust-small-reseed2-wave-20270101.json).
