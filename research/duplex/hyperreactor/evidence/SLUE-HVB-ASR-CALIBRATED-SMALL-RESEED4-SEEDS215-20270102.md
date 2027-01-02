# SLUE-HVB calibrated-small reseed4 seeds 215/216 (2027-01-02)

Status: **diagnostic / negative control**. Mean all accuracy/F1 are 0.943750/0.943744, non-overlap accuracy 0.963918, selective accuracy 0.983641 at coverage 0.945876 and head-only p95 0.203151 ms. Relative to retry3 seeds213/214, quality regresses by about -0.010417 accuracy and -0.010416 F1 while p95 rises +0.037347 ms. Per-seed selective thresholds diverge, and the pair is retained only to document cross-seed instability.

Query/none labels, overlap abstention, partial defer and stale/cancelled/low-confidence refusal remain enforced. `execution_authorized=false`, `effect_invoked=false`.

Checkpoints:

- `hvb-asr-calibrated-small-reseed4-seed215-gpuhub-a-20270102.pt` (seed 215, 1197129 bytes, SHA-256 `48285bc3db8f77efd12dd359a504aa891e13ba81fb7af24100a50b4687cebf16`)\n- `hvb-asr-calibrated-small-reseed4-seed216-gpuhub-b-20270102.pt` (seed 216, 1197129 bytes, SHA-256 `2c28f3c903598a10d99bc01c4beb145f6e175ef92e8871ede1dd935159090afb`)\n