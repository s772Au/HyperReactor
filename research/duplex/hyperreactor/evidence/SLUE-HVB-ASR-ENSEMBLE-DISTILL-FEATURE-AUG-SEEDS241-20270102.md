# SLUE-HVB top6-ensemble distillation with training-time feature augmentation seeds 241/242 (diagnostic)

Status: diagnostic (mixed_diagnostic; no candidate variant). Fixed 192-hidden top6-distilled single-head protocol (variants=3; same seed-reset, architecture, optimizer, 35 epochs, batch 32, loss weights and quoted four-seed baseline 233-236), with one training-only change: stochastic augmentation of the 1536-d fused audio+text feature input before LayerNorm/head, applied to the clean and three corrupt training views and resampled each minibatch. Variant feat_noise_005 adds zero-mean Gaussian noise std 0.05; feat_dropout_010 applies elementwise inverted dropout p 0.10 (mask/(1-p), not F.dropout). Evaluation uses no augmentation and asserts eval mode; teacher top6 weights/soft labels and features are unchanged; no validation/early stopping/threshold tuning; advisory/effect-free only.

| variant | seed | clean acc / macro-F1 | corrupt acc / macro-F1 | bytes |
| --- | ---: | ---: | ---: | ---: |
| feat_noise_005 (std .05) | 241 | 0.950000 / 0.949986 | 0.912500 / 0.912486 | 1,197,565 |
| feat_noise_005 (std .05) | 242 | 0.950000 / 0.949997 | 0.908333 / 0.908327 | 1,197,565 |
| feat_noise_005 (std .05) | mean | 0.950000 / 0.949991 | 0.910417 / 0.910407 | 1,197,565 |
| feat_dropout_010 (p .10) | 241 | 0.937500 / 0.937499 | 0.916667 / 0.916644 | 1,197,653 |
| feat_dropout_010 (p .10) | 242 | 0.950000 / 0.949986 | 0.912500 / 0.912462 | 1,197,653 |
| feat_dropout_010 (p .10) | mean | 0.943750 / 0.943743 | 0.914583 / 0.914553 | 1,197,653 |
| teacher top6 same-run | 241/242 | 0.958333 / 0.958330 | 0.929167 / 0.929147 | 7,182,774 |
| quoted four-seed 192 (233-236) | mean | 0.955208 / 0.955200 | 0.918750 / 0.918678 | 4,787,748 |

Gap and hypothesis assessment (predeclared descriptive rule): teacher-top6 minus student corrupt accuracy is 0.018750 for feat_noise_005 versus quoted four-seed gap 0.010417 (delta +0.008333; not shrunk), and 0.014583 for feat_dropout_010 (delta +0.004167; not shrunk). Clean gaps vs teacher are 0.008333 (noise) and 0.014583 (dropout). feat_noise_005 fails candidate_standard because seed241/242 corrupt gaps 0.012500/0.025000 exceed .01 and mean clean/corrupt gaps exceed .005; feat_dropout_010 fails because seed241 clean gap 0.020833 and seed242 corrupt gap 0.020833 exceed .01 and mean clean/corrupt gaps exceed .005. Both classification=mixed_diagnostic; candidate_variants=[]; diagnostic_variants=[feat_noise_005, feat_dropout_010]. Mean clean accuracy is also below quoted four-seed mean .955208 for both variants (.950000 noise, .943750 dropout); neither the corrupt gap nor the absolute corrupt accuracy improves. The per-seed and mean failed conditions are listed in evidence JSON.

Selective and latency (head-only): feat_noise_005 clean@.70 accuracy/coverage 0.975748/0.956186, clean@.85 0.977335/0.909794, corrupt@.70 0.949851/0.925258, corrupt@.85 0.966805/0.853093; feat_dropout_010 clean@.70 0.978318/0.951031, clean@.85 0.977401/0.912371, corrupt@.70 0.952497/0.922680, corrupt@.85 0.960801/0.855670 (accuracy/coverage, 2-seed means). Non-overlap clean/corrupt: noise 0.971649/0.922680; dropout 0.966495/0.930412. Mean head-only p95: noise 0.130057 ms, dropout 0.098578 ms, teacher top6 0.423046 ms. Same 240-row validation split (194 non-overlap, 46 overlap forced abstain) with synthetic transcript corruptions; all students share the same teacher and training data; only two seeds per variant; latency is single-run head-only and excludes encoders/decoding. First GPUHub attempt duplicated the task id in its remote cd path and failed before execution; after fixing the runner it was requeued on the same terminal task slots and rerun (final tasks done, leases empty, remote cleaned, final stderr empty); no data/metrics changed by the rerun. See evidence JSON for run/queue records and all caveats.

Checkpoints

- `hvb-asr-calibrated-ensemble-distill-feature-aug-seed241-feat_noise_005-gpuhub-a-20270102.pt` (1197565 bytes, SHA-256 `6a931d72401b7007da69c582581e3017e2d1b43ad39b374298bd4815d286661d`, diagnostic)
- `hvb-asr-calibrated-ensemble-distill-feature-aug-seed241-feat_dropout_010-gpuhub-a-20270102.pt` (1197653 bytes, SHA-256 `b6fe96b60422ca6812c681b64c18b7124b951378e55bb1739f090761d1098605`, diagnostic)
- `hvb-asr-calibrated-ensemble-distill-feature-aug-seed242-feat_noise_005-gpuhub-b-20270102.pt` (1197565 bytes, SHA-256 `fccb7a5404d04d6063eb665de7d436c8378a5eaaf4781dec4d7e34e8ed6a66ff`, diagnostic)
- `hvb-asr-calibrated-ensemble-distill-feature-aug-seed242-feat_dropout_010-gpuhub-b-20270102.pt` (1197653 bytes, SHA-256 `9b71da9e3625bbba99d813edc18d8b9c40ce26174b4a2158aa8b58a9121415b9`, diagnostic)

Full per-seed metrics, augmentation implementation/RNG details, teacher/quoted comparisons, failed-rule conditions, checkpoint/script/manifest hashes, queue evidence and limitations are in [evidence/slue-hvb-asr-ensemble-distill-feature-aug-seeds241-20270102.json](slue-hvb-asr-ensemble-distill-feature-aug-seeds241-20270102.json). Reproduction scripts: `hvb_asr_calibrated_ensemble_distill_feature_aug_head.py` and `run_hvb_asr_calibrated_ensemble_distill_feature_aug_seeds241.py`.
