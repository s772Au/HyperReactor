# MINDs14 real paired replay — 2027-01-01

The same 101-row seed-45 holdout was replayed on GPUHub-A and GPUHub-B through frozen Whisper-small audio, DistilBERT transcription and paired fusion heads. The original 14 generic banking labels remain unchanged.

| server | audio accuracy | text accuracy | fusion accuracy | audio/text agreement | fusion/text agreement | encode p95 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.732673 | 0.900990 | 0.910891 | 0.732673 | 0.960396 | 608.934 |
| GPUHub-B | 0.732673 | 0.900990 | 0.910891 | 0.732673 | 0.960396 | 474.264 |

The two runs used the same data hash and split digest. Audio/text predictions disagreed on 27 of 101 rows. Fusion matched the text head on 97 of 101 rows and reached 0.910891 accuracy on the generic banking labels.

The contract wrapper produced `defer` for partial input, `suggestion` for current final candidates, and `abstain` for stale revision, overlap, echo and low confidence. Every case kept `execution_authorized=false`.

## Boundary

This is real paired audio/transcription evidence for a generic 14-class banking task. It does not supply HyperReactor policy labels. Contract cases use a `none` placeholder strictly to test the safety envelope. Encode timing excludes capture, streaming ASR, resource contention, device I/O and Host acknowledgement.

