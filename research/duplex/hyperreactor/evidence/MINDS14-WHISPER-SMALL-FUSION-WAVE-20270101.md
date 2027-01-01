# MINDs14 Whisper-small paired fusion wave

Both GPUHub servers trained a frozen Whisper-small plus multilingual DistilBERT fusion head on the same 502-row MINDs14 zh-CN paired audio/transcript split used by the tiny comparison.

| server | accuracy | macro-F1 | head p95 (ms) |
| --- | ---: | ---: | ---: |
| GPUHub-A | 0.910891 | 0.909557 | 0.171778 |
| GPUHub-B | 0.920792 | 0.923772 | 0.095676 |

Mean accuracy was 0.915842 versus 0.905941 for the Whisper-tiny fusion comparison. Mean macro-F1 was 0.916665 versus 0.899704, and mean head p95 was 0.133727 ms versus 0.148508 ms.

The paired replay retained defer, suggestion and abstention cases with strict receipt order, `execution_authorized=false` and `effect_invoked=false`. MINDs14 labels are generic banking intents and remain unmapped to HyperReactor policy labels. These checkpoints are advisory candidates for Harness comparison and do not authorize effects.

