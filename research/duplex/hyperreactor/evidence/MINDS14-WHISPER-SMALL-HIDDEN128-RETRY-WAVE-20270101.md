# MINDs14 Whisper-small paired fusion hidden-128 retry wave

This independent two-server retry froze Whisper-small and multilingual DistilBERT encoders and trained only a 128-unit paired fusion head on the same 502-row zh-CN MINDs14 split. The source has 14 generic banking intent labels. They remain unmapped to HyperReactor policy labels.

| server | seed | accuracy | macro-F1 | head p95 (ms) | checkpoint bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 301 | 0.940594 | 0.940540 | 0.171879 | 809,289 |
| GPUHub-B | 302 | 0.910891 | 0.905827 | 0.100321 | 809,289 |
| mean | ¡ª | **0.925743** | **0.923183** | **0.136100** | **809,289** |

Against the existing Whisper-small 256-unit comparison (mean accuracy 0.915842, macro-F1 0.916665, head p95 0.133727 ms, 1,603,401 bytes), this retry improves mean accuracy by 0.99 percentage points and macro-F1 by 0.65 points. Mean p95 is 0.136100 ms, a small latency increase, while the checkpoint is 49.5% smaller. The seed spread is material, so this remains an advisory Harness candidate.

The paired Trigger replay retained defer, suggestion and abstention cases with strict receipt order. Every record kept `execution_authorized=false` and `effect_invoked=false`. MINDs14 is a generic banking benchmark and does not establish HyperReactor policy accuracy, microphone quality, streaming ASR, AEC, speaker overlap or Host latency.

Checkpoint SHA-256 values are `415ed188d322ba612474ea9d7fcf65f787be9b0890ba0ce1cd47d3e610f6117b` for GPUHub-A and `1232474dac70151d345440351eca538b35a34cd73af57ca7f72624a47bfaff4e` for GPUHub-B. The machine-readable result is [minds14-whisper-small-hidden128-retry-wave-20270101.json](minds14-whisper-small-hidden128-retry-wave-20270101.json).
