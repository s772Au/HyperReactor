# SLUE-HVB gated audio-text fusion wave

A new structure was tested on the fixed SLUE-HVB split with frozen Whisper-small and multilingual DistilBERT encoders. The trainable head uses separate 96-unit audio and text projections, a sigmoid modality gate, and fused, product and absolute-difference features.

| resource | all accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.937500 | 0.937473 | 0.958763 | 0.963542 | 0.989691 | 0.637822 ms |
| GPUHub-B | 0.945833 | 0.945825 | 0.963918 | 0.973822 | 0.984536 | 0.684605 ms |

This gated structure does not improve mean accuracy and adds substantial head latency compared with the existing concatenation heads. GPUHub-B gains a small selective-coverage margin at the fixed 0.70 threshold, but the latency cost is large. It is retained as a negative-control/diagnostic checkpoint and is not recommended for the active path.

The checkpoints are 686,373 bytes each. SHA-256 values are `2cada8ead7f826110552f1a289da7e3d635a2d5da5a3a5f4d282276b58bdcd0f` and `7ad0aa4cbf142bb9af6e4602c63151adafc914e6753a97958ea0f2818b8f2b67`.

The head keeps query/none semantics, overlap abstention and `execution_authorized=false`/`effect_invoked=false`. This head-only wave did not run a separate Trigger replay, so receipt-order behavior is unmeasured here. It does not establish streaming microphone behavior or any Host effect authority.

