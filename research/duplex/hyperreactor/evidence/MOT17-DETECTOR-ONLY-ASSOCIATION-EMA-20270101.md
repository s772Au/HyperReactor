# MOT17 detector-only association EMA candidate (2027-01-01)

This wave combines the tuned detector-only proposal association gate with an always-on velocity EMA. History uses only detector proposals and confidence, with confidence at least 0.2, a 60 px maximum link distance and up to two missed frames. The EMA uses alpha=.5 for every window. Ground truth is used only after the last observed frame to assign an evaluation identity and score future positions. The holdout is frames 401–600 of MOT17-02-FRCNN with four observations and a two-frame forecast.

## Result

Both GPUHub servers produced 1,650 valid windows from 75 detector-only tracks with 87.61% mean identity consistency.

| metric | constant velocity | EMA alpha=.5 | delta |
| --- | ---: | ---: | ---: |
| ADE (px) | 23.345668 | 10.650071 | -12.695597 |
| FDE (px) | 29.241085 | 12.138110 | -17.102975 |
| p95 FDE (px) | 131.776543 | 47.616660 | -84.159883 |

Using the same detector-only association gate, EMA alpha=.5 improves all three metrics relative to the alpha95t6 setting. This is an advisory candidate comparison with no Trigger effect. Track associations are proposal-only for history, but only one sequence and one temporal holdout are available.

## Contract and exclusions

- `execution_authorized=false`, advisory-only output, no Trigger effect.
- Partial proposal history defers. Stale, cancelled and low-confidence observations abstain.
- Raw frames, private annotations and heavy detector weights are excluded.
- Cross-sequence validation, learned association and production detector evaluation remain open.

Machine-readable details are in [mot17-detector-only-association-ema-20270101.json](mot17-detector-only-association-ema-20270101.json). The source is [mot17_detector_only_association_validation.py](../mot17_detector_only_association_validation.py), with the two-server runner [run_mot17_detector_only_association_ema_wave.py](../run_mot17_detector_only_association_ema_wave.py).

