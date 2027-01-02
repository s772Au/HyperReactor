# SLUE-HVB calibrated consistency seeds 227/228 (2027-01-02)

Status: **diagnostic-negative-control**. Frozen Whisper-small and multilingual DistilBERT encoders feed a 192-unit query/none head trained with clean transcripts plus three bounded synthetic corruptions per row and query weight 1.25. Mean clean accuracy/F1 are 0.952083/0.952078, while corruption accuracy/F1 fall to 0.916667/0.916653. Mean clean selective accuracy/coverage are 0.975949/0.963918; corrupt selective accuracy/coverage are 0.946293/0.958763. Mean head-only p95 is 0.252416 ms.

The wave is retained as a diagnostic tradeoff. Clean quality is close to the calibrated-small candidate, but corruption robustness regresses and latency is higher than the retry3 calibrated-small reference. The contract remains query/none, partial defer, stale/cancelled/low-confidence/overlap abstention, `execution_authorized=false`, `effect_free=true` and `effect_invoked=false`.

Checkpoints

- `hvb-asr-calibrated-consistency-seed227-gpuhub-a-20270102.pt` (1197129 bytes, SHA-256 `078b5ad9372124e18f953bde7b08cef527743f4c4c6df15f1014f795b93fbe41`)
- `hvb-asr-calibrated-consistency-seed228-gpuhub-b-20270102.pt` (1197129 bytes, SHA-256 `219c0a49db0a06048ebf2393e4f71024b4304422124504b178e380057a69b0a7`)

Reproduction uses `hvb_asr_calibrated_consistency_head.py` with `--variants 3 --query-weight 1.25` and `run_hvb_asr_calibrated_consistency_seeds227.py`.
