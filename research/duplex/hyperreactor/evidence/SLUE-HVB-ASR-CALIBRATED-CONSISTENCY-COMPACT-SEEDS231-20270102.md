# SLUE-HVB compact hidden-128 consistency seeds 231/232 (2027-01-02)

Status: **diagnostic-negative-control**. Frozen Whisper-small and multilingual DistilBERT encoders feed a 128-unit query/none head trained with clean plus three bounded synthetic transcript corruptions per row, query weight 1.25 and the same consistency objective as the 192-unit consistency wave. Unlike earlier training scripts, this script calls `head.eval()` before computing metrics, so the numbers are deterministic eval-mode values.

| seed | clean Acc/F1 | corrupt Acc/F1 | clean non-overlap | corrupt non-overlap | clean sel .70 | corrupt sel .70 | p95 ms | bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 231 | 0.945833/0.945832 | 0.912500/0.912498 | 0.958763 | 0.917526 | 0.9536→0.9730 | 0.9433→0.9454 | 0.215285 | 803145 |
| 232 | 0.937500/0.937473 | 0.908333/0.908231 | 0.943299 | 0.907216 | 0.9588→0.9570 | 0.9381→0.9341 | 0.147054 | 803145 |
| mean | 0.941667/0.941653 | 0.910417/0.910365 | 0.951031 | 0.912371 | 0.9562→0.9650 | 0.9407→0.9397 | 0.181169 | 803145 |

Relative to the 192-unit consistency seeds 227/228 published mean (clean 0.952083/0.952078, corrupt 0.916667/0.916653, clean selective 0.975949 at 0.963918 coverage, corrupt selective 0.946293 at 0.958763 coverage, p95 0.252416 ms, 1,197,129 B), the compact head loses 0.010417 clean accuracy, 0.006250 corrupt accuracy and 0.006288 corrupt macro-F1 while reducing checkpoint bytes by 393,984 (32.9%) and mean head p95 by 0.071246 ms. Relative to the prior hidden-128 robust-small seeds 501/502 wave (all-row accuracy 0.950000, p95 0.153156 ms, same 803,145 B, no corruption metrics published), it is lower on clean accuracy and slower, so it is retained as a diagnostic negative control; its new contribution is explicit hidden-128 corruption/selective evidence and a corrected eval-mode script.

Both 803,145-byte checkpoints remain query/none-only, partial-defer, stale/cancelled/low-confidence/overlap-abstain, `execution_authorized=false`, `effect_free=true`, `effect_invoked=false` and `receipt_order_strict=true` advisory artifacts; overlap rows (46 per run) are forced to abstain.

Checkpoints

- `hvb-asr-calibrated-consistency-compact-seed231-gpuhub-a-20270102.pt` (803145 bytes, SHA-256 `6662b2137f1b4581abe0fe11c88e0c9ad8b9318689fa1765f8d1ec9a11fc8838`)
- `hvb-asr-calibrated-consistency-compact-seed232-gpuhub-b-20270102.pt` (803145 bytes, SHA-256 `b25727a0856078ada0899e3619626c0fe16332343530428e46f51938dba3926e`)

Reproduction uses `hvb_asr_calibrated_consistency_compact.py` with `--hidden 128 --variants 3 --query-weight 1.25` and `run_hvb_asr_calibrated_consistency_compact_seeds231.py`.
