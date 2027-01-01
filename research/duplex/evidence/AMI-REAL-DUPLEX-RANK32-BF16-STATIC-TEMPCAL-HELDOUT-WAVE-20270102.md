# AMI real duplex rank32 static BF16 held-out wave

Status **diagnostic only**. This wave stores the two rank32 head Linear layers as static BF16 weights. Inputs are cast to BF16 for singleton-friendly GPU GEMV and logits are materialized back to float32. No `torch._int_mm` or M=17 padding is used.

| metric | static BF16 mean | rank32 float mean | eager int8 mean |
|---|---:|---:|---:|
| all accuracy | 0.797436 | 0.797436 | 0.797436 |
| macro F1 | 0.769840 | 0.769840 | 0.769840 |
| non-overlap accuracy | 0.773333 | 0.773333 | 0.773333 |
| selective accuracy | 0.881957 | 0.881957 | 0.881957 |
| selective coverage | 0.310000 | 0.310000 | 0.310000 |
| head p95 (ms) | 0.180420 | 0.124051 | 0.132893 |
| checkpoint bytes | 113545 | 212169 | 64959 |
| BF16 parameter bytes | 110788 | n/a | n/a |

Static BF16 exactly matches the rank32 float held-out quality in this two-seed wave and avoids the packed-int8 shape restriction. Mean p95 is +45.4% versus float rank32, while checkpoint storage is -46.5%. Keep as a memory-oriented diagnostic, not an active latency candidate.

- `gpuhub-a` seed 231: all acc 0.789744, F1 0.760636, non-overlap 0.766667, selective 0.877551 at coverage 0.326667, p95 0.205056 ms, checkpoint 113545 B SHA256 `b6e97ff521888effde06277d50fdcbb869990d1b058a10a85051ca8f24aa1b0c`.
- `gpuhub-b` seed 232: all acc 0.805128, F1 0.779043, non-overlap 0.780000, selective 0.886364 at coverage 0.293333, p95 0.155783 ms, checkpoint 113545 B SHA256 `ccee769defa2d79f3bb1b36776f08f42ebf87409bd6e8f96ef6beccd5bb40ce1`.

## Safety contract

- `query_or_none_only=true`, overlap rows abstain.
- `execution_authorized=false` and `effect_invoked=false`.
- No Trigger replay or receipt-order measurement was run.
- Runtime peak memory is reported as a CUDA allocator observation after encoder loading, not as isolated head allocation.
