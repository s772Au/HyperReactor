# SLUE-HVB Whisper transcript substitution

This bounded two-server check measures how a frozen HyperReactor query/none head changes when its text input comes from the local Whisper-tiny decoder instead of the reference transcript.

The source is the [ASAPP SLUE Phase 2 dataset](https://huggingface.co/datasets/asapp/slue-phase-2), using the Harper Valley subset and its CC BY 4.0 dialog-act annotations. The evaluation uses 40 native validation rows, balanced between 20 query and 20 none rows. Ten rows have cross-channel overlap and remain forced abstentions.

| metric | reference transcript | Whisper transcript | ASR minus reference |
| --- | ---: | ---: | ---: |
| accuracy | 0.950000 | 0.812500 | -0.137500 |
| non-overlap accuracy | 0.933333 | 0.866667 | -0.066667 |
| macro-F1 | 0.949780 | 0.803813 | — |

Mean word error rate against the reference text was 0.196511. Whisper output differed on 21 of 40 rows. Decoder time averaged 17.047 ms per row. The frozen head's p95 was 0.096 ms with reference text and 0.090 ms with decoded text. GPUHub-A and GPUHub-B both completed the retry3 run with the same 40-row metadata hash.

## Trigger contract

- The specialist emits only `query` or `none`.
- Overlap rows stay `abstain`.
- The source taxonomy has no HyperReactor stop or redirect mapping.
- `execution_authorized` remains `false` for every result.
- The observation is advisory and cannot create a Host effect.

This is a transcript substitution check. It does not measure streaming microphone capture, acoustic echo cancellation, partial-transcript timing, capture-to-decision latency or device effects. Reference transcripts were used for the baseline branch. The small sample and simulated customer-service domain are insufficient for production policy promotion.
