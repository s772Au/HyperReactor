# MOT17 target-presence cross-seed wave (2027-01-01)

This wave reran the existing crop-level target-presence CNN on both GPUHub servers with independent seeds 341 and 342. It compares the baseline, lower-learning-rate (`low_lr`) and focal-loss variants on the fixed MOT17-02-FRCNN train/dev crop split. The source adapter is `mot17_target_presence_pareto_head.py`.

## Result

`low_lr` was selected on both servers by dev F1. Mean F1 was **0.931727**, versus **0.887287** for the baseline, a +0.044440 absolute gain. Mean AUROC was **0.990187**, versus **0.981486** for the baseline, a +0.008701 gain. Mean accuracy was **0.954815**, versus **0.929577**, a +0.025238 gain. Head-only p95 latency averaged 0.230 ms. The selected threshold was 0.3 on both runs.

| GPUHub | seed | baseline F1 | low_lr F1 | delta | baseline AUROC | low_lr AUROC |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| A | 341 | 0.916701 | 0.923800 | +0.007099 | 0.987479 | 0.988462 |
| B | 342 | 0.857873 | 0.939654 | +0.081781 | 0.975492 | 0.991912 |

The result is a **cross-seed advisory comparison candidate**. It is not an independent sequence holdout and remains conditioned on oracle track crops, so it must not be treated as a production detector or Trigger authorization.

## Contract and exclusions

- `execution_authorized=false` and Trigger remains advisory-only.
- Partial input defers. Stale, cancelled and low-confidence observations abstain.
- No raw frames, crops, private datasets or base-model snapshots are published.
- Full-frame proposal, association, camera calibration and cross-sequence generalization remain open validation work.

Machine-readable details are in [mot17-target-presence-crossseed-20270101.json](mot17-target-presence-crossseed-20270101.json). The two small checkpoints are listed in `checkpoints/20270101/manifest.json`.
