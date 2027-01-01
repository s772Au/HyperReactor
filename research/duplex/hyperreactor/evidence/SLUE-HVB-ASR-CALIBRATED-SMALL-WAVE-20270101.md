# SLUE-HVB Whisper-small calibrated fusion wave

Two GPUHub RTX 4090D runs trained a frozen Whisper-small plus multilingual DistilBERT query/none fusion head. The trainable head used a mild query class weight of 1.25 and a validation threshold grid. Overlap rows remain abstentions and no Trigger event authorizes an effect.

| resource | all accuracy | macro-F1 | non-overlap accuracy | selected threshold | selective accuracy | coverage | head p95 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.945833 | 0.945832 | 0.958763 | 0.75 | 0.983696 | 0.948454 | 0.223566 ms |
| GPUHub-B | 0.954167 | 0.954147 | 0.974227 | 0.80 | 0.983696 | 0.948454 | 0.113793 ms |

The calibrated runs improved all-row and selected selective accuracy over the Whisper-small robust-head baseline. The result is an advisory Pareto candidate. Threshold choice used the fixed validation slice, so held-out confirmation is still required.

Checkpoints are 1,197,129 bytes each. SHA-256 values are `ae4be4a87723ed40ee728c43e470b4033fc344c2dc9af83927abcab5e94070a9` and `07a35a4536d9d753ee948f23fa85fa30abae5f5553fe2e4228aef5732c3adcc6`.

The head keeps `query_or_none_only`, overlap abstention and `execution_authorized=false`/`effect_invoked=false`. This head-only wave did not run a separate Trigger replay, so receipt-order behavior is unmeasured here. It does not establish streaming microphone behavior, a production intent taxonomy or any stop/redirect authority.

