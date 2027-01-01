# AMI real duplex frozen-head replay

This note records a real-data baseline for the HyperReactor voice and text Trigger path. The experiment used AMI manual annotations v1.6.2 with three Mix-Headset recordings under [CC BY 4.0](https://groups.inf.ed.ac.uk/ami/corpus/license.shtml). The official AMI download page is [available here](https://groups.inf.ed.ac.uk/ami/download/).

The model keeps Whisper-tiny and multilingual DistilBERT frozen. A small head consumes the audio and transcript embeddings. ES2008a and IS1000a provide 311 training rows. ES2008b provides 195 validation rows. The source data hash is `cd2d7a767688a9439304a7b52e9a9d38263d8624efd099c9a53b28128e20f5b4`.

| server | seed | all accuracy | macro-F1 | non-overlap accuracy | selective coverage | selective accuracy | head p95 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 91 | 0.805128 | 0.786922 | 0.786667 | 0.926667 | 0.812950 | 0.111714 ms |
| GPUHub-B | 92 | 0.800000 | 0.788215 | 0.773333 | 0.866667 | 0.800000 | 0.180108 ms |
| mean |  | 0.802564 | 0.787568 | 0.780000 | 0.896667 | 0.806475 | 0.145911 ms |

## Trigger contract

- The trained head emits only `query` and `none`.
- The 45 annotated cross-speaker overlap rows are forced to `abstain`. Both servers reached an overlap abstain rate of 1.0.
- AMI has no native HyperReactor stop or redirect labels. Neither action is mapped from an AMI label.
- Every replay record keeps `execution_authorized=false`.
- The head is advisory evidence for Trigger routing. Host rights, receipts and emergency stop remain authoritative.

## Interpretation

The frozen encoder baseline reaches a mean accuracy of 0.802564 on the held-out meeting. Applying a 0.70 confidence threshold on non-overlap rows gives mean selective coverage of 0.896667 and mean selective accuracy of 0.806475. These values support further real-data calibration work. They do not establish a production conversational policy because the labels are derived research labels and the meeting split is small.

The earlier handcrafted AMI diagnostic wave stayed below 0.45 accuracy across cross-meeting splits. The frozen encoder replay is a stronger diagnostic baseline, while the gap also shows that meeting-domain shift and label construction remain active risks.

## Reproduction boundary

Raw audio, local model snapshots and checkpoints remain outside the public repository. The public record includes the split, source license, model family, metrics and safety contract. No actuator or device effect was invoked during training or replay.
