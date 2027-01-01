# MOT17 detector-only association gate comparison (2027-01-01)

This wave tunes the detector-only greedy association gate after the negative-control run. It uses only proposal boxes and confidence for history, with confidence at least 0.2, a 60 px maximum link distance and up to two missed frames. Ground truth is used only after the last observed frame to assign an evaluation identity and score future positions. The temporal holdout is frames 401–600 of MOT17-02-FRCNN with four observations and a two-frame forecast.

## Result

Both GPUHub servers produced 1,650 valid windows from 75 detector-only tracks. Mean identity consistency was 87.61%, up from 75.65% in the previous detector-only configuration. Because the track sets differ, that association change is advisory rather than a paired holdout.

| metric | constant velocity | alpha95t6 | delta |
| --- | ---: | ---: | ---: |
| ADE (px) | 23.345668 | 23.303703 | -0.041965 |
| FDE (px) | 29.241085 | 29.179115 | -0.061970 |
| p95 FDE (px) | 131.776543 | 131.776543 | 0.000000 |

The association gate substantially reduces error relative to the previous detector-only configuration, while alpha95t6 improves mean ADE/FDE and leaves p95 unchanged. This is an advisory comparison and is not a default Trigger policy.

## Contract and exclusions

- `execution_authorized=false`, advisory-only output, no Trigger effect.
- Partial proposal history defers. Stale, cancelled and low-confidence observations abstain.
- Raw frames, private annotations and heavy detector weights are excluded.
- One sequence and one temporal holdout remain. Cross-sequence generalization and learned association remain open.

Machine-readable details are in [mot17-detector-only-association-gate-20270101.json](mot17-detector-only-association-gate-20270101.json). The source is [mot17_detector_only_association_validation.py](../mot17_detector_only_association_validation.py), with the two-server runner [run_mot17_detector_only_association_gate_wave.py](../run_mot17_detector_only_association_gate_wave.py).

