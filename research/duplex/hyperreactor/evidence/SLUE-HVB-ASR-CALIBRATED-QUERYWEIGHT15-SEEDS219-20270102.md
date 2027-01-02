# SLUE-HVB calibrated query-weight 1.5 seeds 219/220 (2027-01-02)

Status: **diagnostic / negative control**. Mean all-row accuracy/F1 are 0.943750/0.943744, non-overlap accuracy 0.963918, selective accuracy 0.986336 at coverage 0.940722, and head-only p95 0.183521 ms. Query-weight is 1.5.

Compared with retry3 query-weight 1.25 (accuracy/F1 0.954167/0.954160, selective 0.983691 at 0.948454 coverage, p95 0.165804 ms), this wave regresses mean quality while improving selective accuracy. Per-seed thresholds diverge, so the pair is retained as a diagnostic tradeoff.

Query/none labels, partial defer, overlap abstention, stale/cancelled/low-confidence refusal, `execution_authorized=false` and `effect_invoked=false` remain enforced.

Checkpoints:

- `hvb-asr-calibrated-queryweight15-seed219-gpuhub-a-20270102.pt` (seed 219, 1197129 bytes, SHA-256 `69f070127641f3607cd46ac90e99c41f9594225caf2177c0dc2a58b5bd4ff7df`)
- `hvb-asr-calibrated-queryweight15-seed220-gpuhub-b-20270102.pt` (seed 220, 1197129 bytes, SHA-256 `6b49a43e5d4f729139ffa0c6e613a9ee3985dbb47402cb4c67384193937723e2`)
