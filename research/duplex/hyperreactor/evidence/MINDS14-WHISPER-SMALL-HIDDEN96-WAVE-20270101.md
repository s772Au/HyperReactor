# MINDs14 Whisper-small paired fusion hidden-96 diagnostic wave

This two-server diagnostic froze the Whisper-small audio encoder and
multilingual DistilBERT transcription encoder, then trained only a 96-unit
paired fusion head on the same 502-row zh-CN MINDs14 split used by the existing
hidden-128 and 256-unit comparisons. The source has 14 generic banking intent
labels. They remain unchanged and are never mapped to HyperReactor stop,
redirect, query or none.

| server | seed | accuracy | macro-F1 | head p95 (ms) | checkpoint bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 401 | 0.930693 | 0.928941 | 0.218024 | 610,761 |
| GPUHub-B | 402 | 0.910891 | 0.901511 | 0.139688 | 610,761 |
| mean | — | **0.920792** | **0.915226** | **0.178856** | **610,761** |

The hidden-96 mean is 25.0% smaller than the hidden-128 checkpoint, but its
quality is 1.48 percentage points lower in accuracy and 1.68 points lower in
macro-F1. Head p95 is 52.8% slower than hidden-128 in this two-seed comparison.
It is therefore retained as a lower-bound diagnostic for Harness footprint
trade-offs and is not a promotion candidate.

Checkpoint SHA-256 values are

- GPUHub-A `6d6923caeefdcfddc0c9f1fb3c15d2685b910b36897e17fe284f1d328440de33`
- GPUHub-B `25f4cb6c0be7517d5432071d7f13bfcd21b953cf7dd48ed8c8f0424d345bf121`

The paired Trigger replay retained `defer`, `suggestion` and abstention cases
for partial, stale, overlap, echo and low-confidence inputs. Receipt order was
strict. Every record kept `execution_authorized=false` and
`effect_invoked=false`. MINDs14 is a generic banking benchmark, so this wave
does not establish HyperReactor policy accuracy, microphone quality, streaming
ASR, AEC, speaker overlap or production Host latency.

The machine-readable result is
[`minds14-whisper-small-hidden96-wave-20270101.json`](minds14-whisper-small-hidden96-wave-20270101.json).
