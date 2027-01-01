# SLUE-HVB ASR-robust decoder-transcript head

Two GPUHub servers trained a frozen Whisper-tiny plus multilingual DistilBERT fusion head using Whisper decoder transcripts for the text branch. The bounded SLUE-HVB slice contains 500 balanced training rows and 240 balanced validation rows. The source is [ASAPP SLUE Phase 2](https://huggingface.co/datasets/asapp/slue-phase-2), Harper Valley, under CC BY 4.0. Metadata hash is `23ecadbd6a028709eb12aed61d68cdb7bfa089d71bd807df990448dcf677b917`.

| server | accuracy | macro-F1 | non-overlap accuracy | selective coverage | selective accuracy | head p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.904167 | 0.904032 | 0.912371 | 0.943299 | 0.939891 | 0.204423 |
| GPUHub-B | 0.920833 | 0.920799 | 0.932990 | 0.974227 | 0.947090 | 0.236070 |
| mean | 0.912500 | 0.912415 | 0.922680 | 0.958763 | 0.943490 | 0.220247 |

The earlier reference-transcript head evaluated with decoded text reached 0.812500 accuracy and 0.803813 macro-F1 on a 40-row substitution check. This decoder-transcript-trained head reaches 0.912500 accuracy and 0.912415 macro-F1 on its 240-row held-out slice. The comparison is directional because the evaluation sizes differ.

The 46 validation overlap rows remain forced to `abstain` with rate 1.0. The head emits only `query` and `none`, stop and redirect remain unmapped and `execution_authorized=false` is preserved. Decoder transcripts were generated offline in batches. This does not measure streaming microphone capture, AEC, partial-transcript timing, capture latency or device effects. Raw audio and checkpoints stay private.

