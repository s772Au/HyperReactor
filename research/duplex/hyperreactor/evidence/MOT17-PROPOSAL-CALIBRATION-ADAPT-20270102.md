# MOT17 proposal-calibration target-domain adaptation with partial MOT17-05 frames (2027-01-02)

Status: diagnostic. Seen splits for 02/04/09/10 are unchanged. MOT17-05 is no longer completely unseen: common 05 calib [351,500] and common holdout [501,837] (337 frames); adapt150 trains on 05 [1,150] and adapt350 on 05 [1,350]; only the 05 train budget differs. Same fixed1920 large_macro MLP (7->64->32->1); temperature by merged-calib NLL; head/raw thresholds by macro-F1 across five calib sequences (02/04/09/10 + 05 calib), holdout untouched. Proposal matching is per-frame IoU>=0.5 class==1/mark==1 greedy one-to-one; raw MOT17 det/gt files remain private and untracked; advisory/effect-free only.

New raw baseline (five-sequence macro-F1 threshold 0.62, identical across variants/seeds) on the 05 holdout [501,837]: F1 0.957956 / AUROC 0.939973. On the same 05 holdout, adapt150 mean F1 0.977572 / AUROC 0.789344 (seed437 0.976686/0.810418, threshold .21/temp 2.325; seed438 0.978458/0.768271, threshold .20/temp 1.9) and adapt350 mean F1 0.977067 / AUROC 0.891809 (seed437 0.978525/0.894683, threshold .18/temp 1.9; seed438 0.975610/0.888934, threshold .26/temp 1.85). Both variants beat raw on 05 F1 by about +.019, but both 05 AUROC values are below raw 0.939973 (adapt150 -.1506, adapt350 -.0482). Using 350 instead of 150 target train frames lifts 05 AUROC by +0.102464 while 05 F1 changes -0.000505 (mean thresholds .205 range .01 vs .22 range .08).

| seen holdout sequence | raw F1 / AUROC | adapt150 mean F1 / AUROC | adapt350 mean F1 / AUROC | quoted old four-seed mean F1 / AUROC |
| --- | ---: | ---: | ---: | ---: |
| MOT17-02-FRCNN | 0.9088 / 0.6051 | 0.9723 / 0.9795 | 0.9736 / 0.9789 | 0.9614 / 0.9673 |
| MOT17-04-FRCNN | 0.9576 / 0.4764 | 0.9896 / 0.9987 | 0.9966 / 0.9988 | 0.9909 / 0.9970 |
| MOT17-09-FRCNN | 0.9783 / 0.9830 | 0.9920 / 0.9867 | 0.9946 / 0.9973 | 0.9879 / 0.9886 |
| MOT17-10-FRCNN | 0.8838 / 0.6504 | 0.8939 / 0.9089 | 0.8806 / 0.8266 | 0.8901 / 0.8406 |

Gate (transparent post-hoc descriptive admission; each variant evaluated on its seeds 437/438): adapt150 fails only (b) 05 holdout AUROC >= raw for both seeds; passes 05 F1 >= raw, seen seed-mean F1 >= raw on all four sequences, seen seed-mean AUROC > raw, and threshold range .01 <= .05. adapt350 fails (b) 05 holdout AUROC >= raw, (c) seen seed-mean F1 >= raw (MOT17-10 0.880561 < raw 0.883756), and (e) threshold range .08 <= .05; it passes 05 F1 >= raw and seen AUROC > raw. Therefore both variants are diagnostic_only; no checkpoint is advisory-candidate. All four 14,773-byte checkpoints are diagnostic.

Budget and domain-shift caveats: adding 350 vs 150 05 train frames improves 05 AUROC by about .1025 but does not reach raw .9400, and it reduces seen MOT17-10 mean F1 (.8939 -> .8806, below raw .8838) while widening head thresholds (.18/.26). Old four-seed completely held-out MOT17-05 metrics covered all 837 frames with 05 excluded from train/calib and a four-sequence macro-F1 rule; they are quoted only as historical context and are not directly comparable to the new [501,837] holdout and five-sequence protocol. Raw baseline is recomputed on the new calibration/holdout scope. Single fixed split, two seeds per variant; front/back segment descriptive results (not used in gate) are in the evidence JSON; no tracking/association claim; no holdout selection; advisory/effect-free only.

Checkpoints

- `mot17-proposal-adapt-seed437-adapt150-20270102.pt` (14773 bytes, SHA-256 `fbef20bf3df0d88b8865f2c772e0ef7133ca5c5a8cdcce776cb5c6f6a80b2f6a`, diagnostic)
- `mot17-proposal-adapt-seed437-adapt350-20270102.pt` (14773 bytes, SHA-256 `95a20e2c745e26b9e070c32d92916ea10514642a9fdcbe1e939662d1ec786009`, diagnostic)
- `mot17-proposal-adapt-seed438-adapt150-20270102.pt` (14773 bytes, SHA-256 `986328664c6eae7bc61314ee06d62ea171e22e55edc6901a2094f8996c492f5a`, diagnostic)
- `mot17-proposal-adapt-seed438-adapt350-20270102.pt` (14773 bytes, SHA-256 `759b4e2510ae23b2623f351948c5061209485174cbdb6c0cac79e89d43a5df4e`, diagnostic)

Full per-seed target 05 and seen-holdout metrics, five-sequence threshold rule, front/back segments, gate evidence, quoted old baseline and caveats are in [evidence/mot17-proposal-calibration-adapt-20270102.json](mot17-proposal-calibration-adapt-20270102.json). Reproduction scripts: `mot17_proposal_calibration_multiseq_adapt.py` and `run_mot17_proposal_calibration_multiseq_adapt_seeds437.py`.
