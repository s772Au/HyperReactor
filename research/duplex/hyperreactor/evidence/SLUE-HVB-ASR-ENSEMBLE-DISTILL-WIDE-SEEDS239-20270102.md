# SLUE-HVB top6-ensemble distillation with wider single heads hidden 256/384 (seeds 239/240, 2027-01-02)

Status: **diagnostic**. Two student widths (hidden 256 and 384) are trained per seed 239/240 from the predeclared top6 teacher ensemble with variants=3 and all other hyperparameters fixed (dropout 0.10, 35 epochs, batch 32, query weight 1.25, label smoothing 0.02, corrupt CE weight 0.65, KD weight 1.0, consistency KL 0.25; fixed thresholds 0.70/0.85, eval-mode head.eval(), no validation selection). Both widths share the same frozen Whisper-small/DistilBERT features and teacher soft labels within each GPU run; seeds 239/240 use corrupt eval seeds 701/702.

| seed | width | clean acc/F1 | corrupt acc/F1 | clean sel .70 | corrupt sel .70 | p95 ms | bytes | params |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 239 | hidden256 | 0.950000/0.949986 | 0.912500/0.912316 | 0.9845→0.9791 | 0.9485→0.9565 | 0.080978 | 1591361 | 397058 |
| 239 | hidden384 | 0.950000/0.949997 | 0.916667/0.916522 | 0.9691→0.9787 | 0.9433→0.9563 | 0.070772 | 2379329 | 594050 |
| 240 | hidden256 | 0.958333/0.958330 | 0.925000/0.924979 | 0.9536→0.9784 | 0.9330→0.9392 | 0.125961 | 1591361 | 397058 |
| 240 | hidden384 | 0.954167/0.954147 | 0.916667/0.916615 | 0.9691→0.9787 | 0.9536→0.9459 | 0.101464 | 2379329 | 594050 |
| mean | hidden256 | 0.954167/0.954158 | 0.918750/0.918647 | - | - | 0.103469 | 1591361 | - |
| mean | hidden384 | 0.952083/0.952072 | 0.916667/0.916568 | - | - | 0.086118 | 2379329 | - |

Same-run teacher top6 mean: clean .958333/.958330, corrupt .929167/.929147. Quoted previous 4-seed 192-unit students (233-236): clean .955208/.955200, corrupt .918750/.918678. hidden256 mean clean .954167/corrupt .918750; hidden384 mean .952083/.916667. Widening 192->256/384 does not shrink the corrupt gap: hidden256 seed239 corrupt gap .0125 and mean corrupt gap .010417 exceed the .01/.005 rule; hidden384 seed240 corrupt gap .016667, mean corrupt .0125 and mean clean gap .00625 also fail. Both widths are mixed_diagnostic; no promotion.

Checkpoints are diagnostic, query/none-only, partial-defer, stale/cancelled/low-confidence/overlap-abstaining, execution_authorized=false, effect_free=true, effect_invoked=false and receipt_order_strict=true advisory artifacts. Same 240-row validation set reused, teacher/students share 500 train rows, corruptions synthetic, transcripts offline; head-only single-shot p95 values are order/GPU-state sensitive.

Checkpoints

- `hvb-asr-calibrated-ensemble-distill-wide-seed239-hidden256-gpuhub-a-20270102.pt` (1591361 bytes, SHA-256 `424366f5e5657ac8c42ba53eee2f5fc9865b64e4fd7c90c9eca2b51a8db03d94`, diagnostic)
- `hvb-asr-calibrated-ensemble-distill-wide-seed239-hidden384-gpuhub-a-20270102.pt` (2379329 bytes, SHA-256 `c3a1a34dd4cf9fa2bf43ee9a46566e120ebf6186a2129d2698826f800507aa0f`, diagnostic)
- `hvb-asr-calibrated-ensemble-distill-wide-seed240-hidden256-gpuhub-b-20270102.pt` (1591361 bytes, SHA-256 `d8a9e2e3e70b55b4935c4cf28884b8bd5cfb465ae73a380f36a259d0c07c0773`, diagnostic)
- `hvb-asr-calibrated-ensemble-distill-wide-seed240-hidden384-gpuhub-b-20270102.pt` (2379329 bytes, SHA-256 `5d3b9829c15add78ba8e9d83c0fd1aff23fff65695e66d62100b20dea1716d62`, diagnostic)

Scripts: `hvb_asr_calibrated_ensemble_distill_wide_head.py` and `run_hvb_asr_calibrated_ensemble_distill_wide_seeds239.py`. Full per-width means, comparisons, corrupt-gap breakdown, hypothesis assessment, contract and limitations are in [evidence/slue-hvb-asr-ensemble-distill-wide-seeds239-20270102.json](slue-hvb-asr-ensemble-distill-wide-seeds239-20270102.json).
