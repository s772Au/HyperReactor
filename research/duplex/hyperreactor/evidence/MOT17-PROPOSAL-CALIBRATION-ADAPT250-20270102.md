# MOT17 proposal-calibration intermediate target-domain budget adapt250 (seeds 443/444, diagnostic)

Status: diagnostic. Seen splits for 02/04/09/10 are unchanged; MOT17-05 is no longer completely unseen: 05 train=[1,250] (frames 251-350 unused), common 05 calib=[351,500], common holdout=[501,837] (337 frames). Same fixed1920 large_macro MLP (7->64->32->1); unweighted BCE with the same global train_neg/train_pos; temperature by merged five-sequence calib NLL; head/raw thresholds by five-sequence macro-F1 on merged calib; holdout untouched. Proposal matching is per-frame IoU>=0.5 class==1/mark==1 confidence-greedy one-to-one; raw MOT17 det/gt files remain private/untracked; advisory/effect-free only.

| target 05 holdout [501,837] | F1 | AUROC | head threshold per seed / range | temperature mean / range |
| --- | ---: | ---: | --- | --- |
| new raw detector (threshold .62) | 0.957956 | 0.939973 | - | - |
| quoted adapt150 (05 train [1,150], historical) | 0.977572 | 0.789344 | mean 0.205 / range 0.01 | mean 2.1125 / range 0.425 |
| adapt250 seed443 | 0.977833 | 0.831297 | 0.18 | temp 2.075 |
| adapt250 seed444 | 0.976383 | 0.812538 | 0.24 | temp 2.425 |
| adapt250 seed mean | 0.977108 | 0.821917 | mean 0.210 / range 0.06 | mean 2.250 / range 0.350 |
| quoted adapt350 (05 train [1,350], historical) | 0.977067 | 0.891809 | mean 0.220 / range 0.08 | mean 1.8750 / range 0.050 |

| seen holdout | raw F1 / AUROC | quoted adapt350 F1 / AUROC | adapt250 mean F1 / AUROC |
| --- | ---: | ---: | ---: |
| MOT17-02-FRCNN | 0.9088 / 0.6051 | 0.9736 / 0.9789 | 0.9654 / 0.9662 |
| MOT17-04-FRCNN | 0.9576 / 0.4764 | 0.9966 / 0.9988 | 0.9974 / 0.9993 |
| MOT17-09-FRCNN | 0.9783 / 0.9830 | 0.9946 / 0.9973 | 0.9947 / 0.9947 |
| MOT17-10-FRCNN | 0.8838 / 0.6504 | 0.8806 / 0.8266 | 0.8766 / 0.7954 |

Findings: adapt250 target 05 F1/AUROC are 0.977108/0.821917; versus quoted adapt150 F1/AUROC 0.977572/0.789344 this is -0.000464/+0.032573, and versus quoted adapt350 0.977067/0.891809 it is +0.000041/-0.069892. Head thresholds are 0.18/0.24 (range 0.06), temperatures 2.075/2.425 (mean 2.250). Seen MOT17-10 seed-mean F1 is 0.876603 < raw 0.883756. Gate: (a) 05 F1>=raw passes; (b) 05 AUROC>=raw fails; (c) seen10 F1>=raw fails; (d) seen AUROC>raw passes; (e) threshold range <= .05 fails -> diagnostic_only. Predeclared hypothesis adapt250_pareto_bridge: (i) 05 AUROC > adapt150 .789344 passes; (ii) seen10 F1 >= raw fails; (iii) threshold range <= .05 fails -> hypothesis_not_supported. Thus the intermediate budget raises 05 AUROC over adapt150 by .032573 but remains below raw and below adapt350, while seen10 F1 and threshold range fail the predeclared bridge/gate criteria. The new raw baseline exactly matches the adapt wave. The raw baseline (threshold .62) was selected on merged five-sequence calib including 05 calib; old all-837 completely held-out 05 values are not directly comparable (frame scope/protocol differ). Single fixed split, two seeds; no tracking/association claim; no holdout selection; front/back segment descriptive results are included for information only. Both 14,773-byte checkpoints are diagnostic.

Checkpoints

- `mot17-proposal-adapt-seed443-adapt250-20270102.pt` (14773 bytes, SHA-256 `11de7a9fdf52c1b4a5904317e9cb79fc79c0633e35b9777de8990fdd059b92a8`, diagnostic)
- `mot17-proposal-adapt-seed444-adapt250-20270102.pt` (14773 bytes, SHA-256 `10fae9a01eb72e27b84726163a48fbe887765ab8146fd2fb7e333f3d645ba3d9`, diagnostic)

Full per-seed target 05 and seen-holdout metrics, five-sequence threshold rule, front/back segments, gate and hypothesis checks, quoted adapt baselines, queue and limitations are in [evidence/mot17-proposal-calibration-adapt250-20270102.json](mot17-proposal-calibration-adapt250-20270102.json). Reproduction scripts: `mot17_proposal_calibration_multiseq_adapt250.py` and `run_mot17_proposal_calibration_multiseq_adapt250_seeds443.py`.
