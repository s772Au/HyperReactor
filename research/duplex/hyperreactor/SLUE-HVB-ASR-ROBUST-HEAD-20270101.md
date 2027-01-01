# SLUE-HVB ASR-robust decoder-transcript head

This two-server experiment trains the text branch on Whisper-tiny decoder transcripts instead of reference transcripts. It uses the Harper Valley subset from [ASAPP SLUE Phase 2](https://huggingface.co/datasets/asapp/slue-phase-2), with CC BY 4.0 dialog-act annotations. The bounded slice has 500 balanced training rows and 240 balanced validation rows.

| server | accuracy | macro-F1 | non-overlap accuracy | selective coverage | selective accuracy | head p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.904167 | 0.904032 | 0.912371 | 0.943299 | 0.939891 | 0.204423 |
| GPUHub-B | 0.920833 | 0.920799 | 0.932990 | 0.974227 | 0.947090 | 0.236070 |
| mean | 0.912500 | 0.912415 | 0.922680 | 0.958763 | 0.943490 | 0.220247 |

The earlier reference-transcript head evaluated with decoded text reached 0.812500 accuracy and 0.803813 macro-F1 on a 40-row substitution check. This decoder-transcript-trained head reaches 0.912500 accuracy and 0.912415 macro-F1 on its 240-row held-out slice. The comparison is directional because the evaluation sizes differ.

## Trigger contract

- The head emits only `query` or `none`.
- Forty-six overlap validation rows remain forced to `abstain`.
- The source taxonomy has no HyperReactor stop or redirect mapping.
- `execution_authorized` remains `false` for every result.
- The observation is advisory and cannot create a Host effect.

Decoder transcripts were generated offline in batches. This experiment does not measure streaming microphone capture, acoustic echo cancellation, partial-transcript timing, capture-to-decision latency or device effects. Raw audio and checkpoints remain private.
