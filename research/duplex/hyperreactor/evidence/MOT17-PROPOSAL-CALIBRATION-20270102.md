# MOT17 detector-proposal calibration head seeds 421/422 (2027-01-02)

Status: **advisory-candidate**. A 7→16→8→1 MLP calibrator is trained on MOT17-02-FRCNN detector proposals from frames 1–300 (4,163 proposals; 8,668 GT boxes; 3,278 matched), with temperature and decision threshold selected only on calibration frames 301–400 (1,365 proposals; 3,407 GT; 1,043 matched), then evaluated on untouched holdout frames 401–600 (2,658 proposals; 6,506 GT; 2,245 matched).

| seed | temperature | threshold | precision | recall | F1 | accuracy | AUROC | p95 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 421 | 1.575 | 0.26 | 0.944919 | 0.985746 | 0.964901 | 0.939428 | 0.935198 | 0.149132 |
| 422 | 1.825 | 0.29 | 0.944421 | 0.983964 | 0.963787 | 0.937547 | 0.932696 | 0.112330 |
| mean | — | 0.275 | 0.944670 | 0.984855 | 0.964344 | 0.938488 | 0.933947 | 0.130731 |

On the same holdout proposals, raw detector confidence at its calib-selected threshold 0.19 reaches precision/recall/F1/AUROC 0.861744/0.977283/0.915884/0.605053 (mean TP/FP/FN 2194/352/51 versus calibrator 2211/129.5/34). The calibration head improves F1 by 0.048460, precision by 0.082926, recall by 0.007572 and AUROC by 0.328894 while adding mean head-only p95 latency 0.130731 ms; each checkpoint is 3,977 bytes.

Holdout proposal matching uses per-frame IoU>=0.5 with class==1, mark==1 GT pedestrians and confidence-greedy one-to-one assignment (each GT matched at most once; duplicate/unmatched detections are FP). Detector proposals cover 2,245 of 6,506 holdout GT boxes (frame_gt_recall 0.345066) independent of ranking, so overall target recall remains bounded by detector coverage; the calibrator cannot recover GT boxes absent from det.txt. Both checkpoints are advisory-candidate, effect-free artifacts. This is a true proposal-level measure, unlike oracle-box crop proxies, but covers only one sequence's temporal holdout and does not establish cross-sequence generalization or tracking/association.

Checkpoints

- `mot17-proposal-calibration-gpuhub-a-20270102.pt` (3977 bytes, SHA-256 `c411f20397b2ca96ef847bd76c8a797a6e354074690070e2312c5fb0a0f072e3`)
- `mot17-proposal-calibration-gpuhub-b-20270102.pt` (3977 bytes, SHA-256 `5580d1f1b400ffa32fecda32b155735c34d6f4ae8b8e8d04417bf89176331f23`)

Reproduction uses `mot17_proposal_calibration_head.py` with `--epochs 80 --train-end 300 --calib-start 301 --calib-end 400 --holdout-start 401 --holdout-end 600` and `run_mot17_proposal_calibration.py`. Contract: advisory-only, `execution_authorized=false`, `effect_free=true`, `effect_invoked=false`, `receipt_order_strict=true`. Raw frames, GT and proposal files remain private and are not committed.
