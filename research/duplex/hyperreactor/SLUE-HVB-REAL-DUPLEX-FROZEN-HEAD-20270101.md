# SLUE-HVB real duplex frozen-head replay

This note records a second real-data baseline for the HyperReactor voice and text Trigger path. The experiment uses the [ASAPP SLUE Phase 2 HVB subset](https://huggingface.co/datasets/asapp/slue-phase-2). The dataset card and source README identify the Harper Valley subset and dialog-act annotations as CC BY 4.0.

The model keeps Whisper-tiny and multilingual DistilBERT frozen. A small head consumes audio and transcript embeddings. The bounded slice contains 500 balanced training rows and 240 balanced validation rows. Question acts `question_general`, `question_check` and `question_repeat` are mapped to the research label `query`. Selected non-question acts are mapped to `none`. The data hash is `23ecadbd6a028709eb12aed61d68cdb7bfa089d71bd807df990448dcf677b917`.

The text branch receives the reference transcript for this wave. The score therefore does not measure ASR word errors, streaming partial transcripts or capture-to-decision latency.

| server | seed | all accuracy | macro-F1 | non-overlap accuracy | selective coverage | selective accuracy | head p95 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 91 | 0.929167 | 0.929018 | 0.932990 | 0.969072 | 0.936170 | 0.110018 ms |
| GPUHub-B | 92 | 0.950000 | 0.950000 | 0.969072 | 0.969072 | 0.978723 | 0.179955 ms |
| mean |  | 0.939583 | 0.939509 | 0.951031 | 0.969072 | 0.957447 | 0.144987 ms |

## Trigger contract

- The head emits only `query` and `none`.
- The 46 validation rows with cross-channel overlap are forced to `abstain`. Both servers reached an overlap abstain rate of 1.0.
- The source dialog-act taxonomy does not provide HyperReactor stop or redirect labels. Neither action is mapped.
- Every replay record keeps `execution_authorized=false`.
- Host rights, receipts and emergency stop remain authoritative.

## Interpretation

This bounded HVB slice gives a higher real-data calibration score than the AMI meeting wave. The conversations are simulated customer-service calls and the labels are research dialog acts. The slice size, reference-transcript input and label mapping prevent production policy promotion. The result supports threshold calibration and overlap abstention tests.

## Reproduction boundary

Raw audio, local model snapshots and checkpoints remain outside the public repository. The public record includes the source, license, split, model family, metrics and safety contract. No actuator or device effect was invoked during training or replay.
