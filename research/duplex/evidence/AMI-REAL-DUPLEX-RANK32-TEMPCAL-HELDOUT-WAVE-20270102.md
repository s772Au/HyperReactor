# AMI real duplex rank32 temperature-calibrated held-out wave

Status **diagnostic only**. This wave reuses two terminal queue task IDs while retaining their original events and audit records. It trains a compact `LayerNorm -> Linear(1536,32) -> GELU -> Dropout(0.10) -> Linear(32,2)` fusion head on ES2008a, calibrates scalar temperature and threshold on IS1000a, then evaluates once on held-out ES2008b.

## Aggregate

| metric | rank32 mean | 192-unit baseline | hidden128 tempcal |
|---|---:|---:|---:|
| all accuracy | 0.797436 | 0.802564 | 0.792308 |
| macro F1 | 0.769840 | 0.787568 | 0.771638 |
| non-overlap accuracy | 0.773333 | 0.780000 | 0.760000 |
| selective accuracy | 0.881957 | 0.806475 | 0.862290 |
| selective coverage over non-overlap | 0.310000 | 0.896667 | 0.363333 |
| head p95 (ms) | 0.124051 | 0.145911 | 0.136984 |
| checkpoint bytes | 212169 | 899145 | 803209 |

Rank32 cuts checkpoint size by 76.4% versus the 192-unit baseline and reduces head p95 by 15.0%. Accuracy and coverage are lower. Strict thresholding gives high selective precision only on about 31% of non-overlap rows, so this is a useful latency/footprint diagnostic and is not an active candidate.

## Per-server evidence

- `gpuhub-a` seed 231: all acc 0.789744, F1 0.760636, non-overlap 0.766667, selective 0.877551 at coverage 0.326667, p95 0.119087 ms, checkpoint 212169 B SHA256 `2c84900bc97f884567f25e0fa0d94fd145c4e4015a1645c00c1fbdbde1865a21`.
- `gpuhub-b` seed 232: all acc 0.805128, F1 0.779043, non-overlap 0.780000, selective 0.886364 at coverage 0.293333, p95 0.129015 ms, checkpoint 212169 B SHA256 `0c145260addaf3d08a82550d2f211e42db4e957e42670cff3f538fcb7c83dac5`.

## Safety contract

- `query_or_none_only=true`, overlap rows abstain.
- `execution_authorized=false` and `effect_invoked=false`.
- No Trigger replay or receipt-order measurement was run in this head-only wave.
- Source and checkpoints remain in staging pending parent review.
