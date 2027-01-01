# SLUE-HVB Whisper-small robust head wave

Both GPUHub servers retrained the frozen Whisper-small plus multilingual DistilBERT decoder-transcript fusion head on the same 740-row SLUE-HVB slice used by the Whisper-tiny baseline. The corrected rerun uses the explicit `openai/whisper-small` model path on both servers.

| server | all accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.937500 | 0.937490 | 0.958763 | 0.978610 | 0.963918 | 0.241962 |
| GPUHub-B | 0.945833 | 0.945825 | 0.969072 | 0.973545 | 0.974227 | 0.111753 |

Mean all-row accuracy is 0.941667 versus 0.912500 for the Whisper-tiny robust head. Mean selective accuracy is 0.976077 versus 0.943490. Overlap rows are forced to abstain, empty transcripts are rejected, and both runs preserve strict receipt order with `execution_authorized=false` and `effect_invoked=false`.

The two 1,197,065-byte adapter checkpoints are marked `advisory-candidate`. They contain the trainable fusion head and metadata. Base-model snapshots, raw audio and private transcripts remain excluded. This is an exploratory query/none specialist on a bounded development slice, so Harness can compare it while an independent holdout and full policy-label mapping remain required before promotion.

