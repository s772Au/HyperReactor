# SLUE-HVB low-rank fusion wave

A rank-32 bottleneck head was tested with frozen Whisper-small and multilingual DistilBERT encoders on the fixed SLUE-HVB split. The head is `LayerNorm -> rank32 linear -> GELU -> hidden64 linear -> GELU -> classifier`.

| resource | all accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 | checkpoint |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.945833 | 0.945825 | 0.963918 | 0.973545 | 0.974227 | 0.253272 ms | 220,489 B |
| GPUHub-B | 0.945833 | 0.945787 | 0.969072 | 0.973822 | 0.984536 | 0.118984 ms | 220,489 B |

The rank-32 head cuts checkpoint size by about 81.6% versus the 1,197,129-byte Whisper-small calibrated head. Mean head p95 is 0.186128 ms. Accuracy and selective coverage are lower than the calibrated 192-unit head, so this is a footprint/latency Pareto candidate and requires held-out confirmation before promotion.

SHA-256 values are `27f30ee0f97daea0bbfd404eb17e4759d6a4c7c5d24dd70a3732c14f7815b40c` and `d7c1b205e08031c498e7b44b476f52c85acda34a71d18743999fb44435b59cde`.

The head keeps query/none semantics, overlap abstention and `execution_authorized=false`/`effect_invoked=false`. This head-only wave did not run a separate Trigger replay, so receipt-order behavior is unmeasured here. It does not establish streaming microphone behavior or Host effect authority.
