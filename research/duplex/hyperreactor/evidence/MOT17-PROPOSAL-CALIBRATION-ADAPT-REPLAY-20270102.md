# MOT17 proposal-calibration adapt350 with seen-replay weighting (seeds 439/440, diagnostic)

Status: diagnostic. Seen splits for 02/04/09/10 are unchanged; MOT17-05 train=[1,350], common calib=[351,500], common holdout=[501,837] (337 frames) exactly as adapt350. Same fixed1920 large_macro MLP (7->64->32->1); temperature by merged five-sequence calib NLL; head/raw thresholds by five-sequence macro-F1 on merged calib; holdout untouched. Only seen-sequence per-example BCE weight differs from adapt350: replay2 uses seen weight 2.0, replay4 seen weight 4.0, target 05 weight 1.0 in both; per-example BCEWithLogits loss is divided by the minibatch sum of weights, and pos_weight is the same global train_neg/train_pos as adapt350. Proposal matching is per-frame IoU>=0.5 class==1/mark==1 confidence-greedy one-to-one; raw MOT17 det/gt files remain private/untracked; advisory/effect-free only.

| target 05 holdout [501,837] | F1 | AUROC | head threshold per seed / range | temperature mean / range |
| --- | ---: | ---: | --- | --- |
| new raw detector (threshold .62) | 0.957956 | 0.939973 | - | - |
| quoted adapt150 (05 train [1,150], historical) | 0.977572 | 0.789344 | mean 0.205 / range 0.01 | mean 2.1125 / range 0.425 |
| quoted adapt350 (unweighted, protocol-aligned) | 0.977067 | 0.891809 | mean 0.220 / range 0.08 | mean 1.8750 / range 0.050 |
| replay2 (seen weight 2.0, target 1.0) | 0.975408 | 0.884406 | 0.22/0.25 / range 0.03 | mean 2.2000 / range 0.150 |
| replay4 (seen weight 4.0, target 1.0) | 0.972234 | 0.858522 | 0.14/0.24 / range 0.10 | mean 2.1500 / range 0.150 |

| seen holdout | raw F1 / AUROC | quoted adapt350 F1 / AUROC | replay2 mean F1 / AUROC | replay4 mean F1 / AUROC |
| --- | ---: | ---: | ---: | ---: |
| MOT17-02-FRCNN | 0.9088 / 0.6051 | 0.9736 / 0.9789 | 0.9751 / 0.9734 | 0.9716 / 0.9776 |
| MOT17-04-FRCNN | 0.9576 / 0.4764 | 0.9966 / 0.9988 | 0.9955 / 0.9994 | 0.9892 / 0.9994 |
| MOT17-09-FRCNN | 0.9783 / 0.9830 | 0.9946 / 0.9973 | 0.9942 / 0.9854 | 0.9958 / 0.9888 |
| MOT17-10-FRCNN | 0.8838 / 0.6504 | 0.8806 / 0.8266 | 0.8797 / 0.8395 | 0.8679 / 0.7433 |

Findings: replay2 target 05 F1/AUROC are 0.975408/0.884406 (-.001659/-.007403 vs quoted adapt350), while its head threshold range narrows to .03 and seen10 F1 is 0.879660 (raw 0.883756). replay4 is worse: 05 0.972234/0.858522 and seen10 0.867936 (range .10). Gate: replay2 fails (b) 05 AUROC >= raw and (c) seen MOT17-10 seed-mean F1 >= raw, passing a/d/e; replay4 also fails (e) threshold range .10 > .05. Both variants diagnostic_only. Predeclared hypothesis adapt350_forgetting_mitigated is not supported for either variant (replay2 fails checks i, ii, iv; replay4 fails i, ii, iii, iv; both pass v). The new raw baseline (threshold .62; 05 [501,837] F1 0.957956/AUROC 0.939973) exactly matches the adapt wave. Higher seen weight does not mitigate forgetting: it reduces target 05 AUROC and seen10 F1 in this protocol.

Direct comparison caveats: adapt350 is protocol-aligned (same splits, architecture, optimizer, epochs, batch, global pos_weight definition, seed reset; only seen sample weight differs) and its metrics are quoted from the SHA-verified prior aggregate (SHA-256 ce3aa64a3f985baa774cc4370b0025a1b997aec7167e5a90196cb815e21976b5). adapt150 used a different 05 train budget [1,150] and is historical context only. 05 is no longer completely unseen; old four-seed completely held-out all-837 values are not directly comparable (frame scope and protocol differ). Single fixed split, two seeds per variant; no tracking/association claim; no holdout selection; front/back segment descriptive results are included for information only. All four 15,977-byte checkpoints are diagnostic.

Aggregation correction: an earlier local aggregate draft copied MOT17-10 raw/quoted rows into every seen sequence; it was rebuilt locally from the two saved result.json files with per-sequence consistency assertions (no GPU rerun, no integrity check loosened; rebuild and seen_holdout_changes_consistency are in the evidence JSON). The target 05 and replay2/replay4 metrics above are unchanged by that correction.

Checkpoints

- `mot17-proposal-adapt-replay-seed439-replay2-20270102.pt` (15977 bytes, SHA-256 `0c6cbe34ed1ec509bd3dbaa8bd22e4629ca2d30ca33ff7578350a1d5fdf74479`, diagnostic)
- `mot17-proposal-adapt-replay-seed439-replay4-20270102.pt` (15977 bytes, SHA-256 `429d9ec70fe875757db89294f116437acaeb3d5f1cb07bc568a516e4c28d97c1`, diagnostic)
- `mot17-proposal-adapt-replay-seed440-replay2-20270102.pt` (15977 bytes, SHA-256 `447450a54b0d1a554519bc7766abd003a86a0a3e7b9e60f6470c249e5fda348e`, diagnostic)
- `mot17-proposal-adapt-replay-seed440-replay4-20270102.pt` (15977 bytes, SHA-256 `3499dcb47c1834e02091aa928bfa28712d20bd02c30323336140fad0bbdb3d1e`, diagnostic)

Full per-seed target 05 and seen-holdout metrics, sample-weighting formula/weights, five-sequence threshold rule, front/back segments, gate and hypothesis checks, quoted adapt baseline, queue and limitations are in [evidence/mot17-proposal-calibration-adapt-replay-20270102.json](mot17-proposal-calibration-adapt-replay-20270102.json). Reproduction scripts: `mot17_proposal_calibration_multiseq_adapt_replay.py` and `run_mot17_proposal_calibration_multiseq_adapt_replay_seeds439.py`.
