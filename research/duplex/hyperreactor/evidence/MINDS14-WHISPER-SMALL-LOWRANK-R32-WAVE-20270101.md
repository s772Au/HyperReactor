# MINDs14 Whisper-small paired fusion low-rank rank-32 negative control

Two GPUHub servers froze the Whisper-small audio encoder and multilingual
DistilBERT transcription encoder, then trained a hidden-128 fusion head whose
first projection is factored through rank 32. The 502-row zh-CN MINDs14 split
and 14 generic banking labels match the rank-64 comparison. Labels remain
unchanged and are never mapped to HyperReactor stop, redirect, query or none.

| server | seed | accuracy | macro-F1 | head p95 (ms) | checkpoint bytes | head params |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 601 | 0.930693 | 0.925194 | 0.189092 | 236,164 | 58,254 |
| GPUHub-B | 602 | 0.881188 | 0.820925 | 0.177101 | 236,164 | 58,254 |
| mean | — | **0.905941** | **0.873059** | **0.183097** | **236,164** | **58,254** |

The rank-32 head stores 71.106% fewer trainable parameters than the dense
hidden-128 reference and is 47.4% smaller than the rank-64 checkpoint. Quality
regresses by 1.98 percentage points in accuracy and 5.17 points in macro-F1
against rank-64. This is a negative-control diagnostic for the lower footprint
bound, not a Pareto candidate or production default.

Checkpoint SHA-256 values are

- GPUHub-A `7f226985587bdf90ddc7bee21661cbeee1b20cd34da3b595976f522d1161fd59`
- GPUHub-B `ca014d4b012d82b0690a54d4606269f39cde6010e71091bc5d0f0147d5480f0d`

The effect-free paired replay contract retains defer, suggestion and
abstention cases with strict receipt order, `execution_authorized=false` and
`effect_invoked=false`. MINDs14 is a generic banking benchmark and does not
establish HyperReactor policy accuracy, microphone quality, streaming ASR,
AEC, speaker overlap or production Host latency.
