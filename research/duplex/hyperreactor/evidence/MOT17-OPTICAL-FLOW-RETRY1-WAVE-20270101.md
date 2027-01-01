# MOT17 real-frame optical-flow motion wave · 2027-01-01

This record summarizes a private two-server experiment on the MOT17-02-FRCNN
sequence. The sequence metadata reports 299 frames, so the authoritative split
uses frames 8--200 for training and 201--299 for evaluation. A first pairing
attempt used an unrelated 401--600 image shard and is excluded from metrics.

Farneback flow was measured inside eight-frame histories. The oracle path used
ground-truth boxes. The detector-region path matched the public FRCNN detector
track to ground truth at IoU 0.5 before sampling flow. A small GPU MLP learned a
four-step residual. Constant velocity is the deterministic baseline.

| server | path | train/dev | flow ADE/FDE/p95 FDE (px) | calibrated ADE/FDE/p95 FDE (px) | constant velocity ADE/FDE/p95 FDE (px) | head p95 (ms) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | oracle | 6103 / 2642 | 3.705 / 5.868 / 22.378 | 3.590 / 5.048 / 18.339 | 1.289 / 2.128 / 7.566 | 0.173 |
| GPUHub-B | oracle | 6103 / 2642 | 3.705 / 5.868 / 22.378 | 3.339 / 4.789 / 18.251 | 1.289 / 2.128 / 7.566 | 0.168 |
| GPUHub-A | detector region | 838 / 186 | 9.735 / 9.962 / 27.186 | 11.334 / 11.617 / 25.406 | 10.728 / 11.831 / 27.126 | 0.284 |
| GPUHub-B | detector region | 838 / 186 | 9.735 / 9.962 / 27.186 | 13.116 / 13.283 / 25.850 | 10.728 / 11.831 / 27.126 | 0.280 |

Oracle flow remains worse than constant velocity. Detector-region flow improves
ADE over constant velocity, but the evaluation history-box missing rate is
0.536479 and the learned calibration head is worse. These are diagnostic
adapter results, not a promoted motion policy.

The Trigger replay exercised complete suggestions, partial-history defer, stale
revision, revoked grant, cancellation and low-confidence abstention. Receipt
order was strict, and all records kept `execution_authorized=false` and
`effect_invoked=false`. Raw frames, detector rows and checkpoints remain
private. One sequence and one camera do not establish calibration, 3D motion,
multi-camera transfer or physical capture.
