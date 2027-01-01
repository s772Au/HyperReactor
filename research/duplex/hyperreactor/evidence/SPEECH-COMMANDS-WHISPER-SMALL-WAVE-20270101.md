# Speech Commands Whisper-small keyword wave

Both GPUHub servers trained a frozen Whisper-small encoder with an MLP head on a speaker-disjoint Google Speech Commands v0.02 ten-label split.

| server | accuracy | macro-F1 | head p95 (ms) |
| --- | ---: | ---: | ---: |
| GPUHub-A | 0.975570 | 0.975889 | 0.172179 |
| GPUHub-B | 0.973941 | 0.974158 | 0.136108 |

Mean accuracy was 0.974756 versus 0.952769 for the Whisper-tiny comparison. Mean macro-F1 was 0.975024 versus 0.953093. Head-only p95 increased from 0.086544 ms to 0.154144 ms, giving Harness a clear quality/latency choice.

The speaker-disjoint split has zero overlap. Trigger replay covered suggestion, partial defer, stale, expired, revoked, cancelled and low-confidence abstentions with strict receipt order and `execution_authorized=false`. Source keyword labels remain separate from HyperReactor policy labels.

