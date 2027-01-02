# SLUE-HVB calibrated query-weight 1.0 seeds 217/218 (2027-01-02)

Status: **diagnostic / negative control**. Mean all accuracy/F1 are 0.937500/0.937495, non-overlap accuracy 0.953608, selective accuracy 0.981266 at coverage 0.961340 and head-only p95 0.173696 ms. Relative to retry3 query weight 1.25, accuracy and F1 regress by about -0.016667 while p95 rises 0.007892 ms. The wave is retained to document the query-weight tradeoff and is not a default.

Query/none labels, overlap abstention, partial defer and stale/cancelled/low-confidence refusal remain enforced. `execution_authorized=false`, `effect_invoked=false`.

Checkpoints:

- `hvb-asr-calibrated-queryweight1-seed217-gpuhub-a-20270102.pt` (seed 217, 1197129 bytes, SHA-256 `a495e54fcfaa0656aa01688bd779f063a918e26078a87d24128dd03d2ab062d9`)\n- `hvb-asr-calibrated-queryweight1-seed218-gpuhub-b-20270102.pt` (seed 218, 1197129 bytes, SHA-256 `8d7a2d00e67447fd22bfa8bdbf2a0f48c7fb514ea4d149a990abac7274851fb5`)\n