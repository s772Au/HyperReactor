# MINDs14 Whisper-small paired fusion low-rank rank-64 wave

Two GPUHub servers froze the Whisper-small audio encoder and multilingual
DistilBERT transcription encoder, then trained a hidden-128 fusion head whose
first projection is factored through rank 64. The 502-row zh-CN MINDs14 split
and 14 generic banking labels match the hidden-128 comparison. Labels remain
unchanged and are never mapped to HyperReactor stop, redirect, query or none.

| server | seed | accuracy | macro-F1 | head p95 (ms) | checkpoint bytes | head params |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 401 | 0.940594 | 0.942194 | 0.247769 | 449,156 | 111,502 |
| GPUHub-B | 402 | 0.910891 | 0.907290 | 0.206271 | 449,156 | 111,502 |
| mean | — | **0.925743** | **0.924742** | **0.227020** | **449,156** | **111,502** |

The factorized head stores 44.695% fewer trainable parameters than the dense
hidden-128 reference and each checkpoint is 44.5% smaller than the dense
hidden-128 checkpoint. Mean quality is comparable to the hidden-128 retry, but
head p95 is 66.8% slower. This is an advisory Pareto candidate for Harness
footprint studies and should not be selected for latency-sensitive defaults.

Checkpoint SHA-256 values are

- GPUHub-A `a3fc7ab55ac86a807af394a12025efd679f3e884704bda562c0c7d6a21268d41`
- GPUHub-B `5cb6581f3d1aae7a9c7825389948c4ad8857fd2cb39f8f76b301b5ae5f265914`

The effect-free paired replay contract retains defer, suggestion and
abstention cases with strict receipt order, `execution_authorized=false` and
`effect_invoked=false`. MINDs14 is a generic banking benchmark and does not
establish HyperReactor policy accuracy, microphone quality, streaming ASR,
AEC, speaker overlap or production Host latency.
