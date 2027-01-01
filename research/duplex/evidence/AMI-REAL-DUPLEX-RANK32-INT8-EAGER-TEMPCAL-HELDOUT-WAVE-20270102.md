# AMI real duplex rank32 int8 eager-dequant held-out wave

Status **diagnostic only**. The packed per-channel int8 weights are dequantized once into fp32 Linear layers before calibration, evaluation and timing.

| metric | int8 eager mean | rank32 float mean | int8 dequant-each-forward |
|---|---:|---:|---:|
| all accuracy | 0.797436 | 0.797436 | 0.797436 |
| macro F1 | 0.769840 | 0.769840 | 0.769840 |
| non-overlap accuracy | 0.773333 | 0.773333 | 0.773333 |
| selective accuracy | 0.881957 | 0.881957 | 0.881957 |
| selective coverage | 0.310000 | 0.310000 | 0.310000 |
| head p95 (ms) | 0.132893 | 0.124051 | 0.171599 |
| checkpoint bytes | 64959 | 212169 | 65151 |

Eager dequantization recovers most of the latency penalty while preserving quality and compressed checkpoint storage. It expands weights to fp32 at runtime, so this is a storage/latency diagnostic and is not a quality or runtime-memory candidate.

- `gpuhub-a` seed 231: all acc 0.789744, F1 0.760636, non-overlap 0.766667, selective 0.877551 at coverage 0.326667, p95 0.134381 ms, checkpoint 64959 B SHA256 `efbe02ee05a9de72a29d251b5c8abb03990d0129e4d80cb6df5a72b1e9327941`.
- `gpuhub-b` seed 232: all acc 0.805128, F1 0.779043, non-overlap 0.780000, selective 0.886364 at coverage 0.293333, p95 0.131406 ms, checkpoint 64959 B SHA256 `98d165e99317584349158da8e35da7f95aa998405585ccadbb28f75575f18ad2`.

## Safety contract

- `query_or_none_only=true`, overlap rows abstain.
- `execution_authorized=false` and `effect_invoked=false`.
- No Trigger replay or receipt-order measurement was run.
- Source and checkpoints remain in staging pending parent review.
