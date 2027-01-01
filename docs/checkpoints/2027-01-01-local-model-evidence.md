# 2027-01-01 · Local speech and specialist Trigger evidence

This checkpoint records two effect-free GPUHub experiments and one bounded deployment smoke. The public record contains metrics and limitations only. Raw audio, checkpoints, credentials and local paths remain private.

## AMI partial, revision and overlap replay

A frozen Whisper-tiny encoder and multilingual DistilBERT encoder fed a small `query`/ `none` head. The source was three AMI Mix-Headset recordings with manual annotations under [CC BY 4.0](https://groups.inf.ed.ac.uk/ami/corpus/license.shtml). The bounded deterministic subset had 160 training rows and 60 validation rows per server. Each validation utterance was decoded at 35%, 70% and 100% WAV prefixes, followed by a stale-revision event.

| server | non-overlap accuracy | macro-F1 | selective coverage | prefix + head p50 / p95 (ms) | head p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.700000 | 0.693095 | 0.950000 | 37.837164 / 72.668129 | 0.083865 |
| GPUHub-B | 0.650000 | 0.646465 | 0.875000 | 31.356653 / 59.338635 | 0.062262 |
| mean | 0.675000 | 0.669780 | 0.912500 | 34.596909 / 66.003382 | 0.073064 |

Each server emitted 240 ordered events. Partial defer, stale-revision abstain and annotated-overlap abstain were all 1.0. Receipt order was strict and no event authorized execution. AMI has no native HyperReactor stop or redirect labels, so those policy classes remain unmapped.

Two additional independent seeds were run on the same bounded subset. Across four runs, mean non-overlap accuracy was 0.675000 with sample standard deviation 0.028868. Macro-F1 was 0.669780 with sample standard deviation 0.026922. Selective coverage was 0.931250 with sample standard deviation 0.042696. Prefix-plus-head p50/p95 was 34.849411/66.963374 ms, with sample standard deviations 3.629560/6.833207 ms. Head-only p95 was 0.074051 ms with sample standard deviation 0.009884 ms. Contract invariants held for all four runs.

The first attempt failed because Whisper requires a fixed 3000-mel-frame encoder input and the initial batch padding used the in-batch maximum. The retry used fixed-length `WhisperFeatureExtractor` padding. The failed attempt is excluded from the metrics. Decoder warnings about forced language IDs and attention masks were observed. This is file-backed audio evidence, not microphone, AEC, network, full ASR or device-effect validation.

## Target and motion specialist replay

GPUHub-A trained a target recognizer on synthetic bright-square scenes with distractors, blur, noise, partial occlusion and absent targets. GPUHub-B trained a short-horizon motion predictor on synthetic tracks with irregular intervals, missing runs and outlier fixes.

The target recognizer reported center MAE 0.024676 on clean scenes and 0.029777 under partial occlusion. Presence precision was 1.0 on clean and partial-occlusion slices, with occluded presence recall 0.953111. The absent-target slice reported presence precision 0.916520 and recall 0.991616.

The motion predictor reported model MAE 0.972672 px versus constant velocity 2.129161 px on clean tracks, 2.549927 versus 4.802047 on missing/outlier/irregular tracks and 3.766446 versus 6.810722 on heavy occlusion. The learned model beat constant velocity on 0.719238, 0.678223 and 0.717041 of samples.

The follow-up adapter replay produced 14 Trigger events with 2 suggestions, 2 defers and 10 abstentions. It covered stale, expired, revoked, cancelled and low-confidence cases with strict receipt order, and every event kept `execution_authorized=false`. These are synthetic observations only. There are no camera frames, calibration measurements, real trajectories or physical actuator effects. Coordinates and forecasts are never emitted as device commands.

## Dragonrange checkpoint deployment smoke

The GPUHub target and motion checkpoints loaded on a Dragonrange RTX 4060 Laptop GPU with CUDA enabled. The target output shape was `[1, 3]` and the motion output shape was `[1, 2]`. The smoke used random tensors, invoked no effect and kept `execution_authorized=false`.

This validates checkpoint compatibility and tensor shapes on Dragonrange. It does not validate real camera input, OCR, trajectories, task accuracy or actuator behavior.

## Promotion boundary

These results support adapter and lifecycle integration. They do not promote a policy model. Independent multilingual speech, real overlap and echo, live capture timing, real target trajectories and Host receipt tests remain required before any production decision.

## Authored four-class control head

A frozen multilingual DistilBERT head was trained on explicitly authored synthetic utterances for `stop`, `redirect`, `query` and `none` on both GPUHub servers. Each run used 240 training rows and 80 validation rows. Mean accuracy and macro-F1 were 1.000000 on this authored set, with mean head p95 of 0.180837 ms.

Lifecycle probes covered final, partial, stale, overlap, cancelled and low-confidence inputs. Partial defer, each abstention path and strict receipt ordering held on both runs, and no event authorized execution. This is a label and lifecycle integration artifact only. It does not measure natural speech, ASR, microphone capture, AEC, streaming timing, device effects or production policy quality.


## Control-head GPU stability probe

Each trained control-head checkpoint completed 5,000 head-only CUDA inferences on its RTX 4090D. Across the two runs, mean p50/p95/p99 latency was 0.070998/0.074769/0.082012 ms, with mean peak allocated memory of 9.898926 MiB. Both probes used no effect and kept `execution_authorized=false`.

This is a short head-only stability probe. It does not establish end-to-end ASR, microphone capture, AEC, network timing or device behavior.


## Complete-template control-head holdout

A harder two-server check held out complete base templates, so suffix variants from a phrase could not leak between training and validation. The frozen multilingual DistilBERT head used 240 training and 80 validation rows per run for `stop`, `redirect`, `query` and `none`. Mean accuracy was 0.812500, macro-F1 0.817023, selective coverage 0.693750, selective accuracy 0.890319 and head p95 0.208037 ms.

Partial defer, stale, overlap, cancelled and low-confidence abstention probes all held at 1.0 with strict receipt ordering and no execution authorization. This is an authored synthetic generalization check and does not measure natural speech or production policy quality.


## Dragonrange authored control-head deployment smoke

The complete-template-holdout control checkpoint loaded on the Dragonrange RTX 4060 Laptop GPU with CUDA enabled and produced output shape `[1, 4]` for `stop`, `redirect`, `query` and `none`. Peak allocation was 8.898926 MiB. The smoke used a random embedding, invoked no effect, preserved strict receipt order and kept `execution_authorized=false`.

This validates checkpoint compatibility and tensor shape on Dragonrange. It does not validate natural utterances, ASR, microphone capture, AEC, task accuracy or device behavior.


## Control-head long GPU stability probe

Each trained control-head checkpoint completed 100,000 head-only CUDA inferences on its RTX 4090D. Mean p50/p95/p99 latency was 0.070845/0.073701/0.081252 ms, with mean maximum sample latency 2.702516 ms and mean peak allocated memory of 9.898926 MiB. Both runs completed without effects and kept `execution_authorized=false`.

This is still head-only timing. It does not establish end-to-end ASR, microphone capture, AEC, transport or device timing.


## Duplex control and specialist fusion replay

An effect-free replay joined authored speech-control advice with detector, OCR and motion observations on a shared input revision. Eight ordered cases produced two suggestions, one partial defer and five abstentions. Stale revision, revoked observation, low confidence, expired evidence and cancellation all abstained before downstream action. Every envelope kept `execution_authorized=false` and `effect_invoked=false`.

This is an authored/synthetic architecture contract check. It is not a natural multimodal accuracy result.
