# SLUE-HVB Whisper-small robust head hidden-128 wave

This independent two-server wave freezes Whisper-small and multilingual DistilBERT, then trains a 128-unit query/none fusion head on decoder transcripts from the same 740-row bounded SLUE-HVB slice. It preserves the effect-free contract. Overlap rows are forced to abstain, and Trigger replay keeps `execution_authorized=false` and `effect_invoked=false`.

| server | seed | all accuracy | macro-F1 | non-overlap accuracy | selective coverage | selective accuracy | head p95 (ms) | checkpoint bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 501 | 0.950000 | 0.949986 | 0.969072 | 0.963918 | 0.978610 | 0.140085 | 803,145 |
| GPUHub-B | 502 | 0.950000 | 0.949986 | 0.969072 | 0.963918 | 0.978610 | 0.166227 | 803,145 |
| mean | — | **0.950000** | **0.949986** | **0.969072** | **0.963918** | **0.978610** | **0.153156** | **803,145** |

Compared with the 192-unit robust-small reseed2 mean, this hidden-128 head keeps all-row accuracy and non-overlap accuracy unchanged, loses 0.000003 macro-F1 and 0.000170 selective accuracy, reduces head p95 by 0.015024 ms (8.9%) and shrinks each checkpoint by 393,920 bytes (32.9%). It is retained as an advisory quality/latency/footprint candidate for Harness comparison, with no production promotion.

Checkpoint SHA-256 values are `f8cbf0e0ef0d1be06172c9a8c705e03cc4d54c460b246ee2cc4ddc73346cda4f` and `a1d58a9beb1fc6c2794e45021c05a8768fe5313f048a59eb4234906dcc4eb228`. Base snapshots, raw audio and private transcripts remain excluded.

The machine-readable result is [hvb-asr-robust-small-hidden128-wave-20270101.json](hvb-asr-robust-small-hidden128-wave-20270101.json). The source adapter is [`../hvb_asr_robust_head_hidden128.py`](../hvb_asr_robust_head_hidden128.py).
