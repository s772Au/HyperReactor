# AMI real duplex rank32 packed int8 held-out wave

Status **diagnostic only**. This wave uses `torch._int_mm` with per-row activation scales and int8 packed weights. The final output dimension is padded to 8 and singleton inputs are padded to 17 rows because GPUHub PyTorch requires `M > 16`.

| metric | packed int8 mean | rank32 float mean | eager int8 mean |
|---|---:|---:|---:|
| all accuracy | 0.787179 | 0.797436 | 0.797436 |
| macro F1 | 0.762724 | 0.769840 | 0.769840 |
| non-overlap accuracy | 0.763333 | 0.773333 | 0.773333 |
| selective accuracy | 0.885897 | 0.881957 | 0.881957 |
| selective coverage | 0.263333 | 0.310000 | 0.310000 |
| head p95 (ms) | 0.527244 | 0.124051 | 0.132894 |
| checkpoint bytes | 65151 | 212169 | 64959 |

Packed runtime confirms true CUDA int8 GEMM, but quality drops slightly and p95 is much slower. Retain as backend diagnostic, not an active candidate.

- `gpuhub-a` seed 231: backend `torch._int_mm`, all acc 0.784615, F1 0.757692, non-overlap 0.760000, selective 0.900000 at coverage 0.266667, p95 0.636758 ms, checkpoint 65151 B SHA256 `5227185206b51cd2a69bc4bf86d4eacabc4e285168dc7c7f78da3ba90936d891`.
- `gpuhub-b` seed 232: backend `torch._int_mm`, all acc 0.789744, F1 0.767756, non-overlap 0.766667, selective 0.871795 at coverage 0.260000, p95 0.417730 ms, checkpoint 65151 B SHA256 `25a7cd85a84b502815757e1836028e17ff558eb280df20f2feab6fb04dadb063`.

## Safety contract

- `query_or_none_only=true`, overlap rows abstain.
- `execution_authorized=false` and `effect_invoked=false`.
- No Trigger replay or receipt-order measurement was run.
- Packed v1-v3 failures remain private evidence.
