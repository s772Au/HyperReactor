# Robust target and motion specialist follow-up — 2027-01-01

Two independent seeds per specialist ran on both GPUHub servers. Target scenes include distractors, blur, noise, partial occlusion and absent targets. Motion tracks include irregular intervals, missing runs and outlier fixes.

## Target observer

| seed | clean MAE | partial MAE | occluded recall | absent precision | absent recall |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 81 | 0.026820 | 0.031448 | 0.928540 | 0.959199 | 0.987992 |
| 84 | 0.024377 | 0.029224 | 0.938620 | 0.957040 | 0.989179 |

## Motion forecast

| seed | clean model | clean CV | missing/outlier model | missing/outlier CV | heavy model | heavy CV |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 83 | 0.9537 | 2.1089 | 2.4807 | 4.7759 | 3.6582 | 6.5360 |
| 85 | 0.9327 | 2.0898 | 2.6231 | 4.8176 | 3.6078 | 6.4580 |

Seed 82 is excluded because the initial metric used torch.norm(1), which collapsed the whole batch. The implementation was corrected to norm(dim=1) before seeds 83 and 85. Both corrected seeds beat constant velocity in mean and p95 error on all slices.

Queue revision 298 ended with zero leases. Remote temporary files were removed. Results remain synthetic robustness evidence.

