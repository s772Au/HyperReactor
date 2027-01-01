# MINDs14 real paired audio and transcription replay · 2027-01-01

This record summarizes a private GPUHub replay of the same 101-row holdout on
both servers. It uses frozen Whisper-small audio features, DistilBERT
transcription features, and a paired fusion head. The original 14 generic
banking labels are preserved. They are not converted to HyperReactor
`stop`, `redirect`, `query`, or `none` policy labels.

| server | audio accuracy | text accuracy | fusion accuracy | audio/text agreement | fusion/text agreement | encode p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.732673 | 0.900990 | 0.910891 | 0.732673 | 0.960396 | 608.934 |
| GPUHub-B | 0.732673 | 0.900990 | 0.910891 | 0.732673 | 0.960396 | 474.264 |

The two runs used the same source-data hash
`cea0246e1a54afe5a3ab9d9542baa53c7cb45fc8f4e28e7872ebafefb25ba99d` and
holdout split digest
`0c08a0f653ed42e9a4cff2b564833605a3532aeeeb9ab027f98e148e2497e3c4`.
Audio and transcription predictions disagreed on 27 of 101 rows. Fusion
matched the text head on 97 of 101 rows.

The Trigger wrapper exercised partial, current-final, stale-revision,
overlap-conflict, echo-conflict, and low-confidence cases. The statuses were
`defer`, `suggestion`, `abstain`, `suggestion`, `abstain`,
`abstain`, and `abstain`. Every record kept
`execution_authorized=false`.

## Boundary

This is paired audio/transcription evidence for a generic single-language
banking benchmark. The policy cases use `intent=none` only as an
effect-free safety placeholder. Encode timing excludes microphone capture,
streaming ASR, queue contention, device I/O, and Host acknowledgement. The
result is advisory and does not promote a production voice policy model.
