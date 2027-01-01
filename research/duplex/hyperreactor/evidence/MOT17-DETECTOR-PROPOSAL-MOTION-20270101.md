# MOT17 detector-proposal alpha95t6 validation (2027-01-01)

This wave evaluates the alpha95t6 motion smoother under public MOT17 detector proposals instead of oracle-only history. Ground-truth boxes are matched to detector boxes per frame at IoU >= 0.5 to identify proposal-conditioned observations. The temporal holdout is frames 401–600 of MOT17-02-FRCNN. The replay uses four observed frames and a two-frame forecast because the detector has substantial misses.

## Result

Both GPUHub servers produced 2,020 valid windows. Detector proposal recall was 35.34% of GT boxes at IoU >= 0.5, and 4,478 candidate histories deferred because proposal history was missing. Alpha95t6 improved all three metrics over constant velocity.

| metric | constant velocity | alpha95t6 | delta |
| --- | ---: | ---: | ---: |
| ADE (px) | 4.862300 | 4.798634 | -0.063666 |
| FDE (px) | 6.010650 | 5.922815 | -0.087835 |
| p95 FDE (px) | 17.942468 | 17.937922 | -0.004547 |

This is a detector-proposal advisory comparison that strengthens the alpha95t6 candidate. Association is still an oracle condition because proposal boxes are matched to GT per frame. It is a temporal holdout on one sequence, not cross-sequence validation or a production detector result.

## Contract and exclusions

- `execution_authorized=false`, advisory-only output, no device effect.
- Partial proposal history defers. Stale, cancelled and low-confidence observations abstain.
- Raw frames, private annotations and heavy detector weights are excluded.
- Cross-sequence generalization, learned association, calibration and camera variation remain open.

Machine-readable details are in [mot17-detector-proposal-motion-20270101.json](mot17-detector-proposal-motion-20270101.json). The source is [mot17_detector_proposal_motion_validation.py](../mot17_detector_proposal_motion_validation.py), with the two-server runner [run_mot17_detector_proposal_motion_short_wave.py](../run_mot17_detector_proposal_motion_short_wave.py).

