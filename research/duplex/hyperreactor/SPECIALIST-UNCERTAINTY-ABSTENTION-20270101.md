# Specialist uncertainty and abstention calibration

This public summary reports a bounded synthetic calibration wave for HyperReactor local detector and motion specialists. Two GPUHub servers trained independent three-member ensembles using the existing bright-square target scenes and kinematic motion generators. Observations were routed through the effect-free specialist Trigger contract.

| slice | target center MAE | target confidence | target low-confidence abstain | motion MAE (px) | motion confidence | motion low-confidence abstain |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| clean | 0.025119 | 0.941158 | 0.022217 | 0.982987 | 0.653961 | 0.490967 |
| partial/missing | 0.032774 | 0.908069 | 0.072754 | 2.526051 | 0.533678 | 0.617188 |
| absent/heavy | 0.025384 | 0.714071 | 0.317627 | 3.724539 | 0.456748 | 0.683105 |

The combined event stream contained 774 observations. It produced 277 low-confidence abstentions, 2 stale-revision abstentions, 2 cancelled-motion abstentions and 2 revoked-observation abstentions. No event authorized execution.

The results are synthetic calibration evidence. They do not measure real camera calibration, trajectory data, microphone input, actuator effects or production policy accuracy. Ensemble variance is used as an abstention signal and should not be interpreted as a calibrated production probability.
