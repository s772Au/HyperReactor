# MOT17 proposal-calibration adapt150+adapt350 probability-ensemble evaluation (evaluation-only, 2027-01-02)

Status: diagnostic (no advisory-comparison candidate). This evaluation-only wave reuses four already-published adapt checkpoints (seeds437/438 x adapt150/adapt350; 14,773 B each, 59,092 B total) and does not train, refit temperatures, create checkpoints or modify the manifest. Each member score is p_m = sigmoid(logit_m / T_m) with its stored NLL temperature T_m; the primary ensemble4_mean_prob is the unweighted mean probability of all four members with a single threshold selected on merged five-sequence calib by macro-F1 (unchanged rule). Secondary within-seed ensemble2 objects are seed437 and seed438 mean probabilities with their own calib thresholds. Holdout frames (including 05 [501,837]) were never used for selection; member/checkpoint selection was predeclared and deterministic. Raw MOT17 det/gt files remain private/untracked; advisory/effect-free only.

| target 05 holdout [501,837] | threshold | F1 | AUROC |
| --- | ---: | ---: | ---: |
| new raw detector | 0.62 | 0.957956 | 0.939973 |
| quoted adapt150 seed mean (05 train [1,150]) | mean .205 / range .01 | 0.977572 | 0.789344 |
| quoted adapt350 seed mean (05 train [1,350]) | mean .220 / range .08 | 0.977067 | 0.891809 |
| ensemble2 seed437 mean-prob | 0.19 | 0.977350 | 0.884876 |
| ensemble2 seed438 mean-prob | 0.17 | 0.979375 | 0.883853 |
| ensemble2 seed mean (descriptive) | mean 0.18 / range 0.02 | 0.978363 | 0.884364 |
| **ensemble4_mean_prob (primary)** | **0.28** | **0.977472** | **0.891467** |

| seen holdout | raw F1 / AUROC | quoted adapt150 F1 / AUROC | quoted adapt350 F1 / AUROC | ensemble2 seed mean F1 / AUROC | ensemble4 primary F1 / AUROC |
| --- | ---: | ---: | ---: | ---: | ---: |
| MOT17-02-FRCNN | 0.9088 / 0.6051 | 0.9723 / 0.9795 | 0.9736 / 0.9789 | 0.9721 / 0.9798 | 0.9766 / 0.9802 |
| MOT17-04-FRCNN | 0.9576 / 0.4764 | 0.9896 / 0.9987 | 0.9966 / 0.9988 | 0.9897 / 0.9995 | 0.9989 / 0.9999 |
| MOT17-09-FRCNN | 0.9783 / 0.9830 | 0.9920 / 0.9867 | 0.9946 / 0.9973 | 0.9947 / 0.9949 | 0.9936 / 0.9952 |
| MOT17-10-FRCNN | 0.8838 / 0.6504 | 0.8939 / 0.9089 | 0.8806 / 0.8266 | 0.8868 / 0.8759 | 0.8954 / 0.8821 |

Gate (predeclared, object as a single scoring rule; all objects in this wave are diagnostic_only): primary ensemble4 passes (a) 05 F1 >= raw .957956, (c) seen F1 >= raw on all four sequences, (d) seen AUROC > raw on all four, and (e) single-threshold; it fails only (b) 05 AUROC >= raw .939973 (0.891467 < 0.939973). Therefore no advisory-comparison candidate. ensemble2 seed437 fails (b) and (c) (seen10 F1 0.878012 < raw 0.883756); ensemble2 seed438 and seed-mean fail only (b). Predeclared hypothesis adapt_ensemble_pareto_bridge: primary fails only check (i) 05 AUROC >= quoted adapt350 .8918087121 (observed 0.891467; short by 0.000342); checks (ii) 05 F1 >= .9770672497, (iii) seen10 F1 0.895361 >= raw 0.883756, (iv) seen F1/AUROC, and (v) single-threshold all pass, so the strict verdict is hypothesis_not_supported. Descriptively the ensemble restores seen10 F1 above raw and matches quoted adapt350 05 AUROC within 3.4e-4, but the predeclared threshold was not met and no rule was changed.

Integrity: all four member checkpoints match their source artifact, public bundle and manifest (14,773 B each); recomputed single-member metrics match the published adapt aggregate exactly (max abs diff 0); raw baseline (threshold .62) matches; both GPUHub hosts ran the identical evaluation and deterministic result digests match with zero mismatches. Queue leases were empty before and after (final revision 1619, both tasks done) and remote scratch was cleaned. No new checkpoint, no manifest change, no training. All target-05 queries are on the same [501,837] holdout; 05 is target-adapted in the source checkpoints (not unseen), and old all-837 completely-held-out values are not directly comparable. Single fixed split, two seeds; stored member temperatures were fixed (no refit); ensemble inference costs four member heads; no confidence intervals/statistical claims; advisory/effect-free only.

Existing checkpoints used

- `mot17-proposal-adapt-seed437-adapt150-20270102.pt` (14773 bytes, SHA-256 `fbef20bf3df0d88b8865f2c772e0ef7133ca5c5a8cdcce776cb5c6f6a80b2f6a`; existing public checkpoint, no new file)
- `mot17-proposal-adapt-seed437-adapt350-20270102.pt` (14773 bytes, SHA-256 `95a20e2c745e26b9e070c32d92916ea10514642a9fdcbe1e939662d1ec786009`; existing public checkpoint, no new file)
- `mot17-proposal-adapt-seed438-adapt150-20270102.pt` (14773 bytes, SHA-256 `986328664c6eae7bc61314ee06d62ea171e22e55edc6901a2094f8996c492f5a`; existing public checkpoint, no new file)
- `mot17-proposal-adapt-seed438-adapt350-20270102.pt` (14773 bytes, SHA-256 `759b4e2510ae23b2623f351948c5061209485174cbdb6c0cac79e89d43a5df4e`; existing public checkpoint, no new file)

Full per-object thresholds, per-sequence metrics, member temperatures, gate/hypothesis checks, single-member reproduction, cross-host equality, queue/evidence verification and limitations are in [evidence/mot17-proposal-calibration-adapt-ensemble-eval-20270102.json](mot17-proposal-calibration-adapt-ensemble-eval-20270102.json). Reproduction scripts: `mot17_proposal_calibration_adapt_ensemble_eval.py` and `run_mot17_proposal_calibration_adapt_ensemble_eval.py`.
