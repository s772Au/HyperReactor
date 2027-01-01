# AMI rank32 coverage-constrained held-out calibration wave

Status **coverage-oriented diagnostic**. The rank32 training structure is unchanged. IS1000a calibration constrains the confidence threshold to retain at least 0.50 non-overlap coverage, then maximizes calibration selective accuracy.

| metric | coverage-constrained mean | default rank32 mean |
|---|---:|---:|
| all accuracy | 0.797436 | 0.797436 |
| macro F1 | 0.769840 | 0.769840 |
| non-overlap accuracy | 0.773333 | 0.773333 |
| selective accuracy | 0.865441 | 0.881957 |
| selective coverage | 0.683333 | 0.310000 |
| head p95 (ms) | 0.099284 | 0.124051 |
| checkpoint bytes | 212233 | 212169 |

Held-out coverage rises from 0.31 to 0.683333 (+120.4%), while selective accuracy falls 1.9%. Seed thresholds diverge to 0.87 and 0.71, producing coverages 0.566667 and 0.800000. Keep this as a diagnostic, not the default candidate.

- gpuhub-a seed 231: threshold 0.87, selective 0.905882 at coverage 0.566667, p95 0.088535 ms, checkpoint 212233 B SHA256 `082fd8666bbd5926e5577510e06d5bb5d710ec2f10f27b64ef369e3d439b2893`.
- gpuhub-b seed 232: threshold 0.71, selective 0.825000 at coverage 0.800000, p95 0.110033 ms, checkpoint 212233 B SHA256 `5375bd6ce8976d667db1edb5dfc9daedaf48a5ff7d38576fd5b0168614a16863`.

## Safety contract

- `query_or_none_only=true`, overlap rows abstain.
- `execution_authorized=false` and `effect_invoked=false`.
- No Trigger replay or receipt-order measurement was run.
- Target coverage is calibration-only and is not a held-out guarantee.
