# MOT17 proposal-calibration low-resolution raw+head probability fusion evaluation (evaluation-only, 2027-01-02)

Status: diagnostic (no advisory-comparison candidate). Evaluation-only wave using four existing published adapt checkpoints (seeds437/438 x adapt150/adapt350; 14,773 B each, 59,092 B total) and private MOT17 raw detector confidences; no training, no checkpoint/temperature refit, no new checkpoint and no manifest change. For 1920x1080 sequences the score is the previously published ensemble4 head probability p_H = mean_m sigmoid(logit_m / T_m) at fixed threshold 0.28 (recomputed equal in this run). For 640x480 MOT17-05 the score is s_w = w*p_H + (1-w)*raw_conf; the primary predeclared weight is w=0.50 with threshold selected only on 05 calib [351,500] by a per-proposal F1 grid (0.05-0.99) and frozen on 05 holdout [501,837]. Secondary weights w=0.25/0.75 are descriptive and never alter the primary verdict. Raw MOT17 det/gt files remain private/untracked; advisory/effect-free only.

| MOT17-05 holdout [501,837] | threshold | F1 | AUROC | TP/FP/FN/TN |
| --- | ---: | ---: | ---: | --- |
| raw detector confidence (reference) | 0.62 | 0.957956 | 0.939973 | 1481/27/103/57 |
| p_H at fixed ensemble4 threshold (reference) | 0.28 | 0.977472 | 0.891467 | 1562/50/22/34 |
| p_H at 05-calib F1 threshold (reference) | 0.24 | 0.978444 | 0.891467 | 1566/51/18/33 |
| fusion w=0.25 (descriptive) | 0.14 | 0.977336 | 0.933442 | 1574/63/10/21 |
| fusion w=0.50 (primary) | 0.23 | 0.975671 | 0.928850 | 1564/58/20/26 |
| fusion w=0.75 (descriptive) | 0.23 | 0.977542 | 0.921499 | 1567/55/17/29 |

| seen holdout (1920x1080 branch, p_H @0.28) | raw F1 / AUROC | strategy F1 / AUROC |
| --- | ---: | ---: |
| MOT17-02-FRCNN | 0.9088 / 0.6051 | 0.9766 / 0.9802 |
| MOT17-04-FRCNN | 0.9576 / 0.4764 | 0.9989 / 0.9999 |
| MOT17-09-FRCNN | 0.9783 / 0.9830 | 0.9936 / 0.9952 |
| MOT17-10-FRCNN | 0.8838 / 0.6504 | 0.8954 / 0.8821 |

Gate and hypothesis: primary w=0.50 achieves 05 F1 0.975671 (>= raw 0.957956, a passes) and 05 AUROC 0.928850 (< raw 0.939973, b fails); seen F1/AUROC criteria c/d pass and threshold consistency e passes. Therefore gate is diagnostic_only (no advisory-comparison candidate) and hypothesis lowres_raw_head_fusion_bridge fails only b -> hypothesis_not_supported. All three fusion weights have F1 above raw but AUROC below raw: w=0.25 .977336/.933442 (best fusion AUROC, still .006531 below raw), w=0.50 .975671/.928850, w=0.75 .977542/.921499. Raw detector confidence remains the strongest AUROC scorer on MOT17-05; fusing head probability improves F1 at threshold but does not exceed raw AUROC. Descriptive weights are not cherry-picked into the verdict; no rule changed.

Integrity: all four member checkpoints match the public bundle/manifest/source artifacts; single members, raw baseline, ensemble4 and quoted adapt seed means reproduce prior published values within 1e-12; raw confidences come from the same detector rows used by the feature pipeline; per-sequence assertions pass; both GPUHub hosts ran the identical evaluation with deterministic digests equal (7613 numeric + 888 other comparisons, 0 mismatches). Queue revision 1637, leases empty, both terminal slots done; remote scratch cleaned. No new checkpoint, no manifest change, no training. 05 is target-adapted in source checkpoints (not unseen); old all-837 completely-held-out values are not directly comparable; single fixed split, two seeds; threshold selected on 05 calib only for the 05 branch and merged calib for the 1920 branch; four-head inference cost; optional logistic fusion was not implemented; no statistical tests; advisory/effect-free only.

Existing checkpoints used (public, unchanged)

- `mot17-proposal-adapt-seed437-adapt150-20270102.pt` (14773 bytes, SHA-256 `fbef20bf3df0d88b8865f2c772e0ef7133ca5c5a8cdcce776cb5c6f6a80b2f6a`; existing public checkpoint, no new file)
- `mot17-proposal-adapt-seed437-adapt350-20270102.pt` (14773 bytes, SHA-256 `95a20e2c745e26b9e070c32d92916ea10514642a9fdcbe1e939662d1ec786009`; existing public checkpoint, no new file)
- `mot17-proposal-adapt-seed438-adapt150-20270102.pt` (14773 bytes, SHA-256 `986328664c6eae7bc61314ee06d62ea171e22e55edc6901a2094f8996c492f5a`; existing public checkpoint, no new file)
- `mot17-proposal-adapt-seed438-adapt350-20270102.pt` (14773 bytes, SHA-256 `759b4e2510ae23b2623f351948c5061209485174cbdb6c0cac79e89d43a5df4e`; existing public checkpoint, no new file)

Full predeclared design, all weight curves, calib threshold selection, seen and 05 per-sequence metrics, gate/hypothesis checks, reproduction/cross-host/evidence verification, queue proof and limitations are in [evidence/mot17-proposal-calibration-lowres-fusion-eval-20270102.json](mot17-proposal-calibration-lowres-fusion-eval-20270102.json). Reproduction scripts: `mot17_proposal_calibration_lowres_fusion_eval.py` and `run_mot17_proposal_calibration_lowres_fusion_eval.py`.
