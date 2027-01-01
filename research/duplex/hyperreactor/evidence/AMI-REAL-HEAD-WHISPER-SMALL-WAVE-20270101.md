# AMI Whisper-small real duplex head comparison

Both GPUHub servers trained the same frozen audio plus text fusion head on the fixed AMI meeting-level split. This is a direct Whisper-tiny to Whisper-small comparison with query/none-only labels.

| server | all accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.769231 | 0.748488 | 0.746667 | 0.787879 | 0.880000 | 0.171678 |
| GPUHub-B | 0.800000 | 0.785925 | 0.773333 | 0.807692 | 0.866667 | 0.111534 |

Whisper-small mean accuracy was 0.784615, below the existing Whisper-tiny real-head mean of 0.802564. Mean non-overlap accuracy was 0.760000 versus 0.780000 for tiny, and mean selective accuracy was 0.797786 versus 0.806475. The wave is therefore retained as a negative control for Harness regression rather than a replacement.

Overlap rows were forced to abstain. Both runs preserved strict receipt order with `execution_authorized=false` and `effect_invoked=false`. AMI does not provide HyperReactor stop or redirect labels, so those mappings remain `none`. Raw audio and base-model snapshots remain private.

