# MOT17 detector-only association negative control (2027-01-01)

This wave removes the per-frame ground-truth association used by the detector-proposal advisory comparison. A greedy track builder uses detector proposal boxes and confidence only. Ground truth is consulted only after the history is complete to assign an evaluation identity and score the future positions. The holdout is frames 401–600 of MOT17-02-FRCNN, with four observations and a two-frame forecast.

## Result

Both GPUHub servers produced 1,376 valid windows from 53 detector-only tracks. Mean identity consistency against ground truth was 75.65%. The association error dominates the comparison and alpha95t6 is retained only as a negative control.

| metric | constant velocity | alpha95t6 | delta |
| --- | ---: | ---: | ---: |
| ADE (px) | 51.494150 | 51.468874 | -0.025276 |
| FDE (px) | 66.722990 | 66.684868 | -0.038122 |
| p95 FDE (px) | 207.709666 | 207.709666 | 0.000000 |

Detector-only association deferred 164 windows without a last-observation match and had 3 windows without a future GT target. The unchanged p95 FDE and 75.65% identity consistency make this a negative control, not a Trigger candidate.

## Contract and exclusions

- `execution_authorized=false`, advisory-only output, no Trigger effect.
- Partial proposal history defers. Stale, cancelled and low-confidence observations abstain.
- Raw frames, private annotations and heavy detector weights are excluded.
- This is one sequence and one temporal holdout. Cross-sequence generalization and learned association remain open.

Machine-readable details are in [mot17-detector-only-association-20270101.json](mot17-detector-only-association-20270101.json). The source is [mot17_detector_only_association_validation.py](../mot17_detector_only_association_validation.py), with the two-server runner [run_mot17_detector_only_association_wave.py](../run_mot17_detector_only_association_wave.py).

