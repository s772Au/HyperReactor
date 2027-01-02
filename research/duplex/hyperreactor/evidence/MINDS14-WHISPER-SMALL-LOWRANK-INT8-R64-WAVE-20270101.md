# MINDs14 Whisper-small low-rank int8 fusion wave

- Artifact ID `model-training-20270101`, task owner `codex-minds14-lowrank-int8-wave`.
- Dataset `PolyAI/minds14` zh-CN paired audio/transcription local parquet, 502 rows, 401 train and 101 dev. The 14 banking intents are a proxy benchmark and are not HyperReactor stop/redirect policy labels.
- Frozen encoders are Whisper-small audio and multilingual DistilBERT text. The trainable fusion head uses hidden dimension 128 and low-rank dimension 64, then exports weight-only per-tensor symmetric int8 tensors with explicit float32 scales for tensors with `ndim >= 2`.

## GPUHub runs

| seed | resource | quantized accuracy | quantized macro-F1 | float accuracy | float macro-F1 | p95 head-only ms | packed bytes | float bytes | packed SHA-256 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 701 | gpuhub-a | 0.900990 | 0.900206 | 0.891089 | 0.893038 | 0.210136 | 124,917 | 449,618 | `7004c8145de933a400b8cd6a7f5641f5d1935be68dc81d0f9ef64a9e8d876c54` |
| 702 | gpuhub-b | 0.900990 | 0.898332 | 0.881188 | 0.876546 | 0.182309 | 124,917 | 449,618 | `0c12be7b76176c9fa62632f66ab7fee179da1d1a79fc0ddf9c1d5566488f7f58` |
| **mean** |  | **0.900990** | **0.899269** | **0.886139** | **0.884792** | **0.196223** | **124,917** | **449,618** |  |

The packed checkpoint is 27.78% of the float checkpoint size, a 72.22% byte reduction. The head has 111,502 parameters versus 201,614 for the dense hidden-128 reference, a 44.695% parameter reduction.

The quantized values shown above are dequantized from the packed checkpoint. They are higher than the corresponding float-retraining observations on this split. This is an observed split-level result only. It must not be interpreted as a general quantization improvement. The wave is therefore an **advisory candidate with a diagnostic caveat**. It has a smaller footprint than the rank-64 float checkpoint, while latency is measured only for the fusion head after frozen encoders and does not cover streaming ASR or device I/O.

## Trigger replay contract

The aggregate replay uses statuses `defer`, `suggestion`, and `abstain` with strict receipt ordering. All replay cases have `execution_authorized=false` and `effect_invoked=false`. This is effect-free evidence. The benchmark does not authorize host actions, and no microphone, AEC, queue contention, or host acknowledgement is included.

## Artifacts

- Aggregate: `MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.json`
- Source adapter: `minds14_fusion_head_lowrank_int8.py`
- Runner: `run_minds14_lowrank_int8_wave.py`
- Checkpoints: `int8-minds14-tiny-fusion-gpuhub-a-20270101/result.pt` and `int8-minds14-tiny-fusion-gpuhub-b-20270101/result.pt`

Both GPUHub leases were released after successful completion. Full machine-readable metrics and replay metadata are in the aggregate JSON.
