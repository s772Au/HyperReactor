# SLUE-HVB top6-ensemble distillation with corruption variants=5 (seeds 237/238, 2027-01-02)

Status: **diagnostic** (hypothesis negative). Two single 192-unit query/none students (seeds 237/238) are distilled from the predeclared top6 teacher ensemble (average probabilities) with the same fixed hyperparameters as seeds 233-236 except training corruption variants per row increased from 3 to 5 (hidden 192, dropout 0.10, 35 epochs, batch 32, query weight 1.25, label smoothing 0.02, corrupt CE weight 0.65, KD weight 1.0, consistency KL weight 0.25; fixed thresholds 0.70/0.85, eval-mode head.eval(), no validation selection).

| seed | corrupt seed | clean acc/F1 | corrupt acc/F1 | clean sel .70 | corrupt sel .70 | p95 ms | bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 237 | 701 | 0.958333/0.958322 | 0.912500/0.912377 | 0.9691→0.9787 | 0.9278→0.9556 | 0.178888 | 1196937 |
| 238 | 702 | 0.958333/0.958322 | 0.920833/0.920799 | 0.9845→0.9791 | 0.9433→0.9454 | 0.180529 | 1196937 |
| v5 mean | - | 0.958333/0.958322 | 0.916667/0.916588 | 0.9768→0.9789 | 0.9356→0.9505 | 0.179708 | 1196937 |

Same-run teacher top6 mean: clean .958333/.958330, corrupt .929167/.929147, p95 .515815 ms, 7,182,774 bytes. Quoted previous 4-seed students (seeds 233-236, variants=3): clean .955208/.955200, corrupt .918750/.918678. Therefore variants=5 closes the clean gap to teacher (2-seed clean gap 0; +.003125 over previous 4-seed mean) but does not shrink the corrupt gap: v5 corrupt gap .012500 vs teacher vs quoted 4-seed gap .010417 (+.002083 worse). Both new seeds sit 3/240 rows below teacher corrupt (.9125 vs .925 on seed701; .920833 vs .933333 on seed702); by corrupt seed 701 gap worsens (.0125 vs .004167) and 702 improves (.0125 vs .016667).

Hypothesis classification is **mixed_diagnostic**: both seeds and the 2-seed mean fail the corrupt-gap rule (seed gaps .0125 > .01; mean gap .0125 > .005), while clean is within 0.01 and clean gap shrank. Both 1,196,937-byte checkpoints are retained as diagnostic negative results, not promoted. They remain query/none-only, partial-defer, stale/cancelled/low-confidence/overlap-abstaining, execution_authorized=false, effect_free=true, effect_invoked=false and receipt_order_strict=true advisory artifacts; the 240-row validation set is reused, teacher/student share the 500 train rows, corruptions are synthetic and transcripts offline decoded.

Checkpoints

- `hvb-asr-calibrated-ensemble-distill-v5-seed237-gpuhub-a-20270102.pt` (1196937 bytes, SHA-256 `4d0c40e801210dd23fb82e5eca6faa1a9e3f2be4b62bc62f49369dfde46ad6e3`, diagnostic)
- `hvb-asr-calibrated-ensemble-distill-v5-seed238-gpuhub-b-20270102.pt` (1196937 bytes, SHA-256 `dd95ecf45e77b464fdf009cdb8201a7b5c6895e2f23b19e1f89c0bfb0546dc43`, diagnostic)

Scripts: `hvb_asr_calibrated_ensemble_distill_v5_head.py` and `run_hvb_asr_calibrated_ensemble_distill_v5_seeds237.py`. Full metrics, teacher/quoted comparisons, hypothesis assessment, corrupt gap breakdown, contract and limitations are in [evidence/slue-hvb-asr-ensemble-distill-v5-seeds237-20270102.json](slue-hvb-asr-ensemble-distill-v5-seeds237-20270102.json).
