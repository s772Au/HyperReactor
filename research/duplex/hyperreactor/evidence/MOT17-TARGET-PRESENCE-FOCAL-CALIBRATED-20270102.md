# MOT17 target-presence focal calibration diagnostic

Two GPUHub runs with seeds 411 and 412 trained the crop-level target-presence head with class-balanced focal loss (gamma 2, positive alpha 2) and train-only temperature calibration. Both runs completed with return code 0 and released their leases.

Seed 411 at temperature 0.9 reached accuracy/F1 0.892254/0.813753 with crop-proxy precision/recall 0.960049/0.706147 and p95 0.216599 ms. Seed 412 at temperature 0.5 reached 0.958155/0.939517 with proxy precision/recall 0.906522/0.975006 and p95 0.259233 ms. Means are accuracy/F1 0.925205/0.876635, proxy precision/recall 0.933285/0.840576 and p95 0.237916 ms.

The cross-seed divergence makes both 36,237-byte checkpoints `diagnostic-negative-control`. Prepared crops do not contain detector proposal boxes, so these precision/recall values are crop-level proxies and this wave makes no claim about true proposal recall or AUROC. The head remains oracle-box, advisory-only and effect-free.
