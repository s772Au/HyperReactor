# MOT17 proposal-calibration multi-sequence capacity and macro-F1 threshold comparison (2027-01-02)

Status: mixed. **advisory-candidate**: large_macro seeds 433/434 (7->64->32->1, fixed 1920x1080). **diagnostic**: small_macro seeds 433/434 (7->16->8->1). Same multi-sequence splits as the previous wave: train 02[1-300]/04[1-700]/09[1-350]/10[1-400]; calib 02[301-400]/04[701-900]/09[351-450]/10[401-500]; holdout 02[401-600]/04[901-1050]/09[451-525]/10[501-654]; MOT17-05 all frames unseen (640x480). Temperature selected by NLL on combined calib; head and raw thresholds selected by **macro-F1** (mean of per-sequence F1 over the four calib sequences) on combined calib only; holdout untouched. Thresholds: large seeds 433/434 temperature 1.95/1.95 and head threshold 0.20/0.22; small 2.175/2.375 and 0.23/0.28; raw macro-F1 threshold 0.62 (previous pooled-F1 rule was 0.23). Proposal matching per-frame IoU>=0.5 class==1/mark==1 greedy one-to-one; advisory/effect-free only.

| sequence (holdout frames) | raw F1 / AUROC | small_macro F1 / AUROC | large_macro F1 / AUROC | old fixed1920 (431/432 pooled) F1 / AUROC |
| --- | ---: | ---: | ---: | ---: |
| MOT17-02-FRCNN ([401, 600]) | 0.9088 / 0.6051 | 0.9704 / 0.9622 | 0.9733 / 0.9694 | .9678 / .9665 |
| MOT17-04-FRCNN ([901, 1050]) | 0.9576 / 0.4764 | 0.9947 / 0.9994 | 0.9955 / 0.9979 | .9867 / .9939 |
| MOT17-09-FRCNN ([451, 525]) | 0.9783 / 0.9830 | 0.9958 / 0.9771 | 0.9909 / 0.9867 | .9958 / .9904 |
| MOT17-10-FRCNN ([501, 654]) | 0.8838 / 0.6504 | 0.8485 / 0.8361 | 0.9014 / 0.8880 | .7859 / .8022 |
| MOT17-05-FRCNN ([1, 837]) | 0.9620 / 0.9437 | 0.9713 / 0.8846 | 0.9783 / 0.8445 | .9731 / .8590 |

Aggregates (seed mean; pooled/macro F1 and AUROC): seen 02/04/09/10 raw F1 0.9295/0.9321 and AUROC 0.6131/0.6787; small F1 0.9584/0.9523 AUROC 0.9621/0.9437; large F1 0.9690/0.9653 AUROC 0.9699/0.9605. Unseen 05: raw F1 0.9620/AUROC 0.9437; small 0.9713/0.8846; large 0.9783/0.8445. All sequences: raw F1 0.9389/0.9381, AUROC 0.6338/0.7317; small F1 0.9623/0.9561, AUROC 0.9481/0.9319; large F1 0.9718/0.9679, AUROC 0.9563/0.9373.

MOT17-10 recovery and stability: previous fixed1920 seeds431/432 had F1 .7859 (seed431 .8480, seed432 .7239; raw old .8770). large_macro reaches F1 .9014 (seed433 .8931, seed434 .9096), both above raw .8838 under the new macro-F1 raw threshold; cross-seed 10 F1 range falls from .1241 to .0165 and head threshold range from .09 to .02. small_macro reaches .8485 (seed433 .9076, seed434 .7894; seed434 below raw) and remains unstable (range .1182). The macro-F1 threshold rule itself changes head thresholds by at most .01 and improves calib macro-F1 by at most .0007; the main gain is the larger 64/32 capacity. However 05 AUROC remains below raw (.8445 large / .8846 small vs .9437 raw), 09 large AUROC .9867 is above raw .9830 while small .9771 is below, and 10 large AUROC .8880 is above raw .6504. The full all-sequence F1/AUROC and pooled/macro gains are recorded in evidence JSON; these remain single-split, two-seed, advisory-only results and do not establish production or tracking performance.

Large_macro seeds 433/434 are the only advisory-candidate checkpoints: both 14,873 bytes; small_macro seeds 433/434 (5,401 bytes each) are diagnostic. Full per-sequence raw/small/large metrics, thresholds per seed, macro-vs-pooled rule comparison, seed stability, checkpoint assessments, quoted previous-wave comparison, provenance and limitations are in [evidence/mot17-proposal-calibration-multiseq2-20270102.json](mot17-proposal-calibration-multiseq2-20270102.json). Reproduction scripts: `mot17_proposal_calibration_multiseq_capacity.py` and `run_mot17_proposal_calibration_multiseq_capacity.py`.

Checkpoints

- `mot17-proposal-multiseq2-seed433-large_macro-20270102.pt` (14873 bytes, SHA-256 `3efe8ef1245bb782e6b8b0823adf48390d088332eee41b98b33b0988984f1b78`, advisory-candidate)
- `mot17-proposal-multiseq2-seed434-large_macro-20270102.pt` (14873 bytes, SHA-256 `8fac74f7f8d059066a925b3d94c774d7c2a99c594563fe2ee0140e4ad9c24fd8`, advisory-candidate)
- `mot17-proposal-multiseq2-seed433-small_macro-20270102.pt` (5401 bytes, SHA-256 `1ae1a892a6fa103ef53bc51b2509174ce09593e858efe935a28434cf2f9f7fe6`, diagnostic)
- `mot17-proposal-multiseq2-seed434-small_macro-20270102.pt` (5401 bytes, SHA-256 `2ef6aadba421ca588ce48ffb390b49b266f2f8fbe4fe24a6e6939eed6e15e306`, diagnostic)
