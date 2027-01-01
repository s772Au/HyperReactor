# SLUE-HVB transcript-consistency reseed negative control

This two-server reseed used Whisper-tiny and multilingual DistilBERT frozen encoders, a 192-unit query/none head and four bounded transcript corruptions per training row. The data remains a research SLUE-HVB slice, and outputs preserve overlap abstention and `execution_authorized=false`.

| server | seed | clean acc | corrupt acc | clean selective coverage / accuracy | corrupt selective coverage / accuracy | p95 ms | checkpoint bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 201 | 0.900000 | 0.879167 | 0.953608 / 0.924324 | 0.932990 / 0.917127 | 0.243607 | 899,145 |
| GPUHub-B | 202 | 0.912500 | 0.925000 | 0.938144 / 0.945055 | 0.958763 / 0.935484 | 0.249433 | 899,145 |
| mean | ¡ª | **0.906250** | **0.902083** | **0.945876 / 0.934690** | **0.945876 / 0.926305** | **0.246520** | **899,145** |

The published aug4 consistency candidate averages clean accuracy 0.943750, corrupted accuracy 0.925000 and p95 0.188317 ms. This reseed reaches 0.906250, 0.902083 and 0.246520 ms. It regresses clean accuracy by -0.037500, corrupted accuracy by -0.022917 and latency by 0.058203 ms. Both checkpoints are therefore marked `negative-control` and must not become a default.

The machine-readable result is [SLUE-HVB-ASR-CONSISTENCY-RESEED-NEGATIVE-20270101.json](SLUE-HVB-ASR-CONSISTENCY-RESEED-NEGATIVE-20270101.json). Checkpoint SHA-256 values are `d489cb20d7534ad751957ede1d27f16e122393f241ec9de5bbb1d7d90c967012` and `887bcc6e5db7b495b44b9922e366e4a34334948a1a3d6a73d81747ec5ee85178`.
