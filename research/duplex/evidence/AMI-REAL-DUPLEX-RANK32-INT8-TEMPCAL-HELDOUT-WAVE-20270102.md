# AMI real duplex rank32 int8 weight-only held-out wave

Status **diagnostic only**. The same ES2008a/IS1000a/ES2008b split is used as floating rank32. The trained Linear weights are quantized per output channel to symmetric int8. LayerNorm, scales and biases remain fp32 and are dequantized on each forward.

| metric | rank32 int8 mean | rank32 float mean | hidden128 mean |
|---|---:|---:|---:|
| all accuracy | 0.797436 | 0.797436 | 0.792308 |
| macro F1 | 0.769840 | 0.769840 | 0.771638 |
| non-overlap accuracy | 0.773333 | 0.773333 | 0.760000 |
| selective accuracy | 0.881957 | 0.881957 | 0.862290 |
| selective coverage | 0.310000 | 0.310000 | 0.363333 |
| head p95 (ms) | 0.171599 | 0.124051 | 0.136984 |
| checkpoint bytes | 65151 | 212169 | 803209 |

Predictions and held-out quality match floating rank32, while checkpoint size falls 69.3%. The reference dequantizing path is slower than floating rank32, so retain it as a memory-footprint diagnostic, not a latency candidate.

- `gpuhub-a` seed 231: all acc 0.789744, F1 0.760636, non-overlap 0.766667, selective 0.877551 at coverage 0.326667, p95 0.146830 ms, checkpoint 65151 B SHA256 `3f27a2ab4d09741c6d245c3fe976eec3c002d1ff5718eb3b4a72dc88aa8013f3`.
- `gpuhub-b` seed 232: all acc 0.805128, F1 0.779043, non-overlap 0.780000, selective 0.886364 at coverage 0.293333, p95 0.196368 ms, checkpoint 65151 B SHA256 `bfe80058bc321a47f1fdce0811d5974e2dde8a490802672489b256df516a3529`.

## Safety contract

- `query_or_none_only=true`, overlap rows abstain.
- `execution_authorized=false` and `effect_invoked=false`.
- No Trigger replay or receipt-order measurement was run.
- Source and checkpoints remain in staging pending parent review.
