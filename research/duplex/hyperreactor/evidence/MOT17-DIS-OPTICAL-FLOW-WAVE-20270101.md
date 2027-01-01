# MOT17 DIS optical-flow comparison · 2027-01-01

This two-server comparison uses the authoritative 299-frame MOT17-02-FRCNN
sequence and the same frames 8--200 training / 201--299 evaluation split as the
Farneback wave. It uses OpenCV DIS medium flow inside oracle boxes and
IoU-matched public detector regions.

| server | path | DIS ADE/FDE/p95 FDE (px) | calibrated ADE/FDE/p95 FDE (px) | constant velocity ADE/FDE/p95 FDE (px) | head p95 (ms) |
| --- | --- | ---: | ---: | ---: | ---: |
| GPUHub-A | oracle | 3.561 / 5.634 / 22.373 | 3.495 / 4.810 / 18.891 | 1.289 / 2.128 / 7.566 | 0.160 |
| GPUHub-B | oracle | 3.561 / 5.634 / 22.373 | 3.238 / 4.593 / 18.056 | 1.289 / 2.128 / 7.566 | 0.199 |
| GPUHub-A | detector region | 9.666 / 9.838 / 27.092 | 12.355 / 12.869 / 25.713 | 10.728 / 11.831 / 27.126 | 0.212 |
| GPUHub-B | detector region | 9.666 / 9.838 / 27.092 | 14.707 / 15.242 / 26.746 | 10.728 / 11.831 / 27.126 | 0.284 |

DIS is slightly better than Farneback on this sequence, but both classical
flow methods remain worse than constant velocity on oracle tracks. The
detector-region evaluation history-box missing rate remains 0.536479, and the
learned calibration head is not promoted. Trigger statuses, strict receipt
ordering and effect-free permissions match the Farneback wave.

This is a negative method comparison on one camera and one sequence. It does
not establish calibration, 3D motion, multi-camera transfer or physical capture.
Raw frames, detector rows and checkpoints remain private.
