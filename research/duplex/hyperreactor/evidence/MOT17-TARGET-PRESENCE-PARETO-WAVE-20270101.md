# MOT17 target-presence head Pareto wave - 2027-01-01

Two GPUHub RTX 4090D runs compared baseline, lower-learning-rate and focal-loss target-presence heads on the same track-ID-separated MOT17-02-FRCNN crop split. Ground-truth crops are used, so the result is a recognition-head comparison rather than a full-frame detector evaluation.

| server | selected variant | threshold | accuracy | precision | recall | F1 | AUROC | visible recall | partial recall | low-visibility recall | head p95 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | focal | 0.30 | 0.942055 | 0.924751 | 0.899347 | 0.911872 | 0.985490 | 0.894340 | 0.872856 | 0.925419 | 0.227163 ms |
| GPUHub-B | low learning rate | 0.60 | 0.960820 | 0.937877 | 0.945057 | 0.941454 | 0.992010 | 0.959520 | 0.952275 | 0.926332 | 0.258096 ms |

The selected mean F1 is 0.926663, above the earlier target-presence wave mean F1 0.911338. The improvement is still conditioned on oracle/ground-truth crops and threshold selection on the dev split. The public checkpoints are advisory comparison candidates, not a detector or Trigger policy promotion.

Source code is mot17_target_presence_pareto_head.py. Lifecycle probes remain complete suggestion, partial defer, stale/cancelled/low-confidence abstention, strict receipt order and execution_authorized=false.
