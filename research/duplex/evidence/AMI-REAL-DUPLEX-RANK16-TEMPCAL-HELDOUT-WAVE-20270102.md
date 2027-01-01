# AMI real duplex rank16 temperature-calibrated held-out wave

Status **diagnostic only**. This wave reuses two terminal queue task IDs while retaining their events and audit records. It trains a compact `LayerNorm -> Linear(1536,16) -> GELU -> Dropout(0.10) -> Linear(16,2)` fusion head on ES2008a, calibrates scalar temperature and threshold on IS1000a, then evaluates once on held-out ES2008b.

| metric | rank16 mean | rank32 mean | 192-unit baseline |
|---|---:|---:|---:|
| all accuracy | 0.774359 | 0.797436 | 0.802564 |
| macro F1 | 0.746068 | 0.769840 | 0.787568 |
| non-overlap accuracy | 0.743333 | 0.773333 | 0.780000 |
| selective accuracy | 0.881944 | 0.881957 | 0.806475 |
| selective coverage | 0.316667 | 0.310000 | 0.896667 |
| head p95 (ms) | 0.107726 | 0.124051 | 0.145911 |
| checkpoint bytes | 113673 | 212169 | 899145 |

Rank16 is the smallest tested head. It cuts footprint and latency, but quality regresses materially against rank32 and the 192-unit comparison. Keep it as a lower-bound diagnostic and do not promote it.

- `gpuhub-a` seed 231: all acc 0.758974, F1 0.735582, non-overlap 0.726667, selective 0.888889 at coverage 0.420000, p95 0.092063 ms, checkpoint 113673 B SHA256 `6ba959d2f1ca5b913c6d6ab24fa393ece6509f71610873c818d21a04263b5c96`.
- `gpuhub-b` seed 232: all acc 0.789744, F1 0.756554, non-overlap 0.760000, selective 0.875000 at coverage 0.213333, p95 0.123389 ms, checkpoint 113673 B SHA256 `c22429e722c3ef8f9d608661f5069b899d1d54942bdaf4e9ca31f6689721f791`.

## Safety contract

- `query_or_none_only=true`, overlap rows abstain.
- `execution_authorized=false` and `effect_invoked=false`.
- No Trigger replay or receipt-order measurement was run.
- Source and checkpoints remain in staging pending parent review.
