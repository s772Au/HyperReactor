# SLUE-HVB calibrated consistency loss-weight 2.0 seeds 229/230 (2027-01-02)

Status: **diagnostic-negative-control**. Frozen Whisper-small and multilingual DistilBERT encoders feed a 192-unit query/none head trained with three bounded synthetic transcript corruptions per row, query weight 1.25 and corruption cross-entropy weight 2.0. Mean clean accuracy/F1 are 0.941667/0.941618; corruption accuracy/F1 are 0.910417/0.910264. Mean clean selective accuracy/coverage are 0.970048/0.945876; corrupt selective accuracy/coverage are 0.946612/0.917526. Mean head-only p95 is 0.184069 ms.

Increasing the corruption-loss weight from 0.65 to 2.0 regresses both clean and corrupt quality on this split, while the mean p95 is lower. The pair is retained as a diagnostic negative control. The contract remains query/none, partial defer, stale/cancelled/low-confidence/overlap abstention, `execution_authorized=false`, `effect_free=true` and `effect_invoked=false`.

Checkpoints

- `hvb-asr-calibrated-consistency-weight2-seed229-gpuhub-a-20270102.pt` (1197129 bytes, SHA-256 `02195f97b88c6a960ecb3fec539f61e88b1cceeeb79888ef96cc598bbc558fd6`)
- `hvb-asr-calibrated-consistency-weight2-seed230-gpuhub-b-20270102.pt` (1197129 bytes, SHA-256 `e62b25211c10414914b82e90c9a6eccc6660d99d42e9e356fe4a90cf34d6ecc0`)

Reproduction uses `hvb_asr_calibrated_consistency_weight2_head.py` with `--variants 3 --query-weight 1.25 --corrupt-loss-weight 2.0` and `run_hvb_asr_calibrated_consistency_weight2_seeds229.py`.
