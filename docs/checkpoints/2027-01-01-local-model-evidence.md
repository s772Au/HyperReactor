# 2027-01-01 · Local speech and specialist Trigger evidence

This checkpoint records two effect-free GPUHub experiments and one bounded deployment smoke. The public record contains metrics and limitations plus a selected small checkpoint bundle for Harness. Raw audio, base-model snapshots, heavy detector weights, credentials and local paths remain private.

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

## Dragonrange Whisper and multilingual text base-model smoke

A Dragonrange RTX 4060 Laptop GPU with CUDA enabled loaded the pinned `openai/whisper-tiny` and `distilbert-base-multilingual-cased` snapshots. Random-input output shapes were `[1, 1500, 384]` for Whisper and `[1, 10, 768]` for DistilBERT. Elapsed time was 1.334314 s and peak allocation was 694.957520 MiB.

The smoke preserved strict receipt order, `execution_authorized=false` and `effect_invoked=false`. It validates base-checkpoint loading and tensor-shape compatibility on Dragonrange. Random tensors were used, so this does not measure microphone capture, AEC, natural speech, ASR quality, text quality, or device effects. The first setup attempt failed before model load and is excluded from metrics.

## Mixed duplex and specialist sustained load

Both GPUHub RTX 4090D servers loaded Whisper-tiny, multilingual DistilBERT, a four-class control head and target/motion heads, then completed 64 serialized mixed iterations per server through the same effect-free adapter contract.

| metric | GPUHub-A | GPUHub-B | mean |
| --- | ---: | ---: | ---: |
| audio p50 / p95 (ms) | 2.821280 / 2.841937 | 2.727131 / 2.755178 | 2.774205 / 2.798557 |
| text + control p50 / p95 (ms) | 2.438338 / 2.469498 | 2.011034 / 2.125290 | 2.224686 / 2.297394 |
| target + motion heads p50 / p95 (ms) | 0.160848 / 0.171120 | 0.129974 / 0.141645 | 0.145411 / 0.156382 |
| mixed total p50 / p95 (ms) | 5.417204 / 5.460120 | 4.864847 / 4.992902 | 5.141025 / 5.226511 |

Output shapes were Whisper `[1,1500,384]`, text `[4,10,768]`, control `[4,4]`, target `[32,3]` and motion `[32,2]`. Mean peak allocation was 697.652344 MiB. Both runs kept strict receipt order, `execution_authorized=false` and `effect_invoked=false`.

This is a compatibility and latency run with random tensors and authored text. It does not measure natural multimodal quality, microphone capture, AEC, camera input, network transport or device effects. Two earlier submissions were excluded after an empty remote result and a GPUHub Torch monitoring-API incompatibility. Retry2 used the compatible no-argument memory API and completed on both servers.

## Mixed duplex and specialist long sustained load

The same two GPUHub RTX 4090D servers completed 2,048 mixed iterations each. Mean audio p50/p95 was 2.598086/2.649454 ms, text plus control was 2.233647/2.402930 ms, target plus motion heads were 0.145493/0.159017 ms and total mixed p50/p95 was 4.984962/5.167169 ms. Mean peak allocation stayed 697.652344 MiB. Output shapes and effect-free receipt invariants matched the shorter run.

This is a synthetic compatibility and stability check with random tensors and authored text. It does not measure natural multimodal quality, microphone capture, AEC, camera input, network transport or device effects.

## Roadmap performance gate: 10,000 observations × five runs

Both GPUHub RTX 4090D servers completed five independent runs of 10,000 observations for the `mixed_audio_text_target_motion_v1` configuration. Each server completed 50,000 observations, 100,000 total, with zero failures and zero rejected observations.

| metric | mean across 10 runs | maximum across 10 runs |
| --- | ---: | ---: |
| p50 (ms) | 4.543020 | 4.559788 |
| p95 (ms) | 4.681744 | 5.111985 |
| p99 (ms) | 4.773013 | 5.152401 |
| p99.9 (ms) | 6.183415 | 7.335278 |
| maximum sample (ms) | 9.434097 | 11.598132 |

Mean GPU peak allocation was 697.769531 MiB and mean process RSS peak was 1,350.726562 MiB. Lifecycle probes counted 99,600 final advisories, 100 partial defers, 100 stale abstentions, 100 conflict abstentions and 100 low-confidence abstentions. No cancellation traffic was injected, queue wait was not measured inside the remote process, input frame age was zero by construction, and every run retained strict receipt order with `execution_authorized=false` and `effect_invoked=false`.

This satisfies the roadmap observation-count protocol for one synthetic configuration. It is not a natural speech, camera, network, device-effect or production performance claim.

## MOT17 fine-tuned detector epoch-5 comparison

A second independent two-server wave extended the same detector fine-tune from two to five epochs. Mean precision/recall/F1 at score threshold 0.5 were 0.508863/0.248540/0.333855, below the two-epoch F1 0.341056 and threshold-sweep best F1 0.369711. The longer run is retained as a negative training-duration comparison. The two-epoch checkpoint with threshold 0.2 remains the stronger diagnostic result and is still rejected for promotion.

## MOT17 fine-tuned full-frame detector

A COCO-pretrained torchvision Faster R-CNN MobileNetV3 320 FPN was fine-tuned for two epochs on frames 1--400 with ground-truth person boxes, then evaluated on frames 401--600 on both GPUHub RTX 4090D servers.

At score threshold 0.5, mean precision/recall/F1 were 0.556205/0.246234/0.341056. A post-training threshold sweep found the best fixed threshold 0.2 with mean precision/recall/F1 0.455549/0.311328/0.369711 and visible recall 0.644809. The trained detector remains below a promotion gate and is retained as a real full-frame diagnostic candidate.

Lifecycle probes stayed effect-free with strict receipt order and `execution_authorized=false`. The first threshold-sweep submission failed on a duplicated `img1` path and is excluded. Retry1 used the completed checkpoints and is authoritative.

## MOT17 full-frame target heatmap negative control

A full-frame 2D center-heatmap CNN used 400 frames for training and 200 later frames for validation on both GPUHub RTX 4090D servers. At a fixed 0.5 peak threshold, retry1 mean precision/recall/F1 were 0.320383/0.397249/0.353948. Visible recall was 0.571949, partial recall 0.359211 and low-visibility recall 0.327410. The head is rejected as a detector candidate despite sub-0.25 ms head-only p95 latency.

The first submission failed during peak extraction because batch/channel dimensions were not removed. No model result was accepted from that submission. Corrected retry1 is authoritative. This is a negative control with strict receipt order and `execution_authorized=false`, not a promoted Trigger model.

## MOT17 real-frame target-presence CNN

A crop-level target-presence CNN was trained on real MOT17 image crops with track-ID separation. The private dataset contained 29,097 train rows and 26,646 dev rows, including 9,699 and 8,882 positive crops. The source is [Lekim89/MOT17](https://huggingface.co/datasets/Lekim89/MOT17), whose metadata is marked `other`; the private workflow follows the original MOTChallenge terms and citation requirements.

Across GPUHub-A/B seeds 321/322, mean accuracy was 0.938058, precision 0.881826, recall 0.948604, F1 0.911338 and AUROC 0.991438. Mean positive recall was 0.964837 for visible, 0.937919 for partial and 0.942922 for low-visibility crops. Mean head-only p95 was 0.265175 ms.

Complete, partial, stale, cancelled, low-visibility and low-confidence lifecycle probes retained strict receipt order, `execution_authorized=false` and no effects. This is a crop-level recognition head, not a full-frame detector or box regressor. Ground-truth positive crops condition the examples, so detector proposals, box regression, association, calibration and device geometry remain open.

## MOT17 real-frame Trigger detector-motion replay

A 600-frame replay joined the public MOT17-02-FRCNN detector track with private ground-truth track-conditioned constant-velocity motion on both GPUHub RTX 4090D servers. Each run produced 18,055 ordered advisory envelopes from 62 tracks, with 116 partial-history defers, 9,538 complete suggestions and 8,401 abstentions. The abstention total includes explicit stale-scene, cancelled and low-confidence lifecycle probes.

Across 38,152 four-step distances, the constant-velocity forecast error was 1.547164 px mean with 5.590219 px p95. Visible-track mean error was 1.738256 px and partial-track mean error was 1.331326 px. Both servers retained strict receipt order, `execution_authorized=false` and `effect_invoked=false`.

The motion side uses oracle track IDs and boxes. Detector association, camera calibration, multi-camera transfer and physical camera capture remain outside this replay.

## MOT17 geometry-only motion head negative control

An eight-state geometry-only MLP was trained independently on GPUHub-A/B with seeds 301/302 using the oracle ground-truth box history, without image crops. Mean ADE/FDE/p95 FDE were 39.994102/41.869776/135.282860 px, versus constant-velocity 1.498015/2.506389/9.302923 px. The learned control failed badly and is rejected.

This negative control keeps the constant-velocity fallback explicit. It is a reproducible one-sequence diagnostic, not a Trigger candidate. Lifecycle probes remained effect-free with strict receipt order and `execution_authorized=false`.

## MOT17 real-frame detector adapter replay

The public MOT17-02-FRCNN detector track was matched to private ground-truth annotations on both GPUHub RTX 4090D servers with a CUDA IoU matcher at threshold 0.5. The 600-frame sequence contained 18,581 eligible ground-truth person boxes and 8,186 detector boxes.

| slice | precision | recall | F1 |
| --- | ---: | ---: | ---: |
| all eligible boxes | 0.802101 | 0.353372 | 0.490604 |
| visibility >= 0.8 | 0.599927 | 0.952298 | 0.736116 |
| visibility 0.2--0.8 | 0.198754 | 0.344412 | 0.252053 |
| visibility < 0.2 | 0.124115 | 0.116782 | 0.120336 |

Mean matched IoU was 0.878178. Adapter matching p50/p95 latency was 0.696910/0.928735 ms on GPUHub-A and 0.541380/0.785771 ms on GPUHub-B. Complete, partial, stale, cancelled and low-confidence lifecycle probes retained strict receipt order, `execution_authorized=false` and no effects.

This is a real-frame detector-output adapter diagnostic. The detector file is not a newly trained checkpoint. One sequence, public detector-track assumptions, missing calibration and no physical camera capture limit the result. Raw frames and local derived data remain private.

## MOT17 real-frame visual motion waves

A private download of [Lekim89/MOT17](https://huggingface.co/datasets/Lekim89/MOT17) supplied 600 frames from `MOT17-02-FRCNN`. Under an oracle ground-truth-box condition, track-conditioned grayscale 64x64 crops used 8 observation frames and 4 forecast frames. Track IDs were split into 436 train samples and 596 dev samples across 33 train tracks and 29 dev tracks. Raw frames and derived crops remain private. The dataset metadata is marked `other`, so the original MOTChallenge terms and citation requirements apply.

The direct visual head ran on GPUHub-A/B with seeds 271/272. Mean ADE/FDE/p95 FDE were 15.755105/16.475042/44.300733 px, versus constant-velocity 1.498015/2.506389/9.302923 px. The learned head was worse and is not promoted.

A residual head seeded 281/282 reduced the gap but still did not beat constant velocity. Mean ADE/FDE/p95 FDE were 2.029485/3.323044/10.633678 px, versus the same constant-velocity baseline. This is retained as a negative real-frame experiment and is not a Trigger policy candidate.

Both waves covered complete suggestion, partial defer, stale/cancelled/low-visibility abstention, strict receipt order and effect-free execution. Every event retained `execution_authorized=false`.

This is an oracle-box, single-camera, 2D, one-sequence diagnostic. It does not measure detector errors, association, calibration, 3D motion, multi-camera transfer or physical device effects.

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


## Reproducibility and provenance

The public metrics above were produced by the following bounded runs. Raw audio, private fixtures and checkpoint files remain local, while hashes and commands are recorded here.

| workload | base models and environment | run IDs and seeds | command family |
| --- | --- | --- | --- |
| AMI partial/revision | `openai/whisper-tiny` plus `distilbert-base-multilingual-cased`, GPUHub-A/B Python 3.12.3, PyTorch 2.7.1+cu126, Transformers 4.48.3 | `ami-partial-revision-retry1-gpuhub-a/b-20270101` seeds 201/202, `retry2-gpuhub-a/b-20270101` seeds 203/204 | `ami_partial_revision_wave.py` with fixed 35/70/100% prefixes, `--epochs 25 --batch 8` |
| target and motion | synthetic specialist scripts, GPUHub-A/B same environment | `target-motion-trigger-gpuhub-a-20270101` seed 88, `...-b-20270101` seed 89 | `target_recognition_robust.py --steps 1600`, `motion_predictor_robust.py --steps 2000` |
| authored control holdout | `distilbert-base-multilingual-cased`, GPUHub-A/B same environment | `authored-control-head-holdout-retry1-gpuhub-a/b-20270101` seeds 301/302 | `hyperreactor_authored_control_head.py`, complete-template holdout, 240 train and 80 validation rows |
| control stability | same control checkpoints, GPUHub-A/B same environment | `authored-control-stability-long-gpuhub-a/b-20270101` | `authored_control_stability.py --iterations 100000` |
| Dragonrange deployment | control checkpoint, Python 3.14.4, PyTorch 2.14.0.dev20260613+cu126, Transformers 5.12.1, RTX 4060 Laptop GPU | `dragonrange-authored-control-smoke-20270101` | `dragonrange_authored_control_head_smoke.py` |
| Dragonrange base models | `openai/whisper-tiny` plus `distilbert-base-multilingual-cased`, Python 3.14.4, PyTorch 2.14.0.dev20260613+cu126, Transformers 5.12.1, RTX 4060 Laptop GPU | `dragonrange-base-models-smoke-retry1-20270101` | `dragonrange_base_models_smoke.py` |
| Mixed duplex and specialist load | Whisper-tiny, multilingual DistilBERT and synthetic target/motion heads on GPUHub-A/B RTX 4090D | `duplex-mixed-sustained-retry2-gpuhub-a/b-20270101` | `duplex_mixed_sustained_load.py --iterations 64` |
| Mixed duplex long load | Whisper-tiny, multilingual DistilBERT and synthetic target/motion heads on GPUHub-A/B RTX 4090D | `duplex-mixed-sustained-long-gpuhub-a/b-20270101` | `run_duplex_mixed_sustained_long.py` (core `duplex_mixed_sustained_load.py --iterations 2048`) |
| MOT17 fine-tuned detector epoch-5 comparison | same private MOT17 split and Faster R-CNN base, GPUHub-A/B RTX 4090D | `mot17-finetune-detector-retry2-gpuhub-a/b-20270101` seeds 351/352 | `run_mot17_finetune_detector_retry2_wave.py`, five epochs |
| MOT17 fine-tuned full-frame detector | private MOT17 frames 1-400 for training and 401-600 for evaluation, COCO-pretrained Faster R-CNN MobileNetV3 320 FPN, GPUHub-A/B RTX 4090D | `mot17-finetune-detector-gpuhub-a/b-20270101` seeds 351/352; threshold retry1 | `run_mot17_finetune_detector_wave.py`, `run_mot17_finetune_threshold_retry1_wave.py` |
| MOT17 full-frame target heatmap negative control | private MOT17 frames with 1-400 train / 401-600 dev temporal split, GPUHub-A/B RTX 4090D | `mot17-fullframe-target-retry1-gpuhub-a/b-20270101` seeds 331/332 | `run_mot17_fullframe_target_retry1_wave.py`, 2D center heatmap |
| MOT17 target-presence CNN | private real MOT17 crops with track-ID split, GPUHub-A/B RTX 4090D | `mot17-target-presence-gpuhub-a/b-20270101` seeds 321/322 | `run_mot17_target_presence_wave.py`, crop-level CNN with lifecycle probes |
| MOT17 Trigger detector-motion replay | private MOT17 ground-truth track condition plus public detector track, GPUHub-A/B RTX 4090D | `mot17-trigger-replay-gpuhub-a/b-20270101` seeds 311/312 | `run_mot17_trigger_replay_wave.py`, ordered advisory replay |
| MOT17 geometry-only negative control | private MOT17 oracle-box geometry history, GPUHub-A/B RTX 4090D | `mot17-geometry-motion-gpuhub-a/b-20270101` seeds 301/302 | `run_mot17_geometry_motion_wave.py`, eight-history-state MLP |
| MOT17 detector adapter | private `Lekim89/MOT17` `MOT17-02-FRCNN` ground truth plus public detector track, GPUHub-A/B RTX 4090D | `mot17-detector-adapter-gpuhub-a/b-20270101` seeds 291/292 | `run_mot17_detector_adapter_wave.py`, CUDA IoU matching at 0.5 |
| MOT17 real-frame visual motion | private `Lekim89/MOT17` `MOT17-02-FRCNN`, oracle gt-box crops, GPUHub-A/B RTX 4090D | `mot17-visual-motion-gpuhub-a/b-20270101` seeds 271/272; `mot17-visual-motion-residual-gpuhub-a/b-20270101` seeds 281/282 | `run_mot17_visual_motion_wave.py`, `run_mot17_visual_motion_residual_wave.py`; 8-frame history and 4-frame forecast |
| Roadmap performance gate | Whisper-tiny, multilingual DistilBERT and synthetic target/motion heads on GPUHub-A/B RTX 4090D | `duplex-mixed-performance-gpuhub-a/b-20270101` | `run_duplex_mixed_performance_benchmark.py` (10,000 observations × five runs) |

The pinned local model snapshot tree hashes are `openai/whisper-tiny = b25f88706d8be199912b8a18baae0efe9fbd0f87c5ead68b3a7bfa759eb0bb4c` and `distilbert-base-multilingual-cased = ed9b1d00896155293e1a8c202fb52989c7f2dbde95b60fce5b9b0f11a0b8e503`. The AMI metadata hash is `4a542004067f4b105c6c76a3a558bb4ae48a3ae7037132c65d1b6cd861fcc79d`.

Checkpoint hashes for the four AMI runs are 201 `9196c59d76a21e4b98db75dae270058d78d9b5c76fd02669c068d5179382460d`, 202 `4dc5d73565795a0a2a47eea1e2d3184ebb27e8420dc542083009369e15ecb318`, 203 `bc30b79ea442e9a063decfaa131082348271ec6091370f1a6e4e3fab86801ba5` and 204 `b298abcd1e0622fbbdcfcb2d1a9e87129ea8b558852a408014f2008479ce95c5`. Target seed 88 is `ba6108b2e6431f7be64717d1aa399caf1fbbe4d7f9c3dfa9ec1ed0fc9bb53c57`, motion seed 89 is `bdb96e9275de5f49d85690692ddfa033ec5621261756b881bb00f8c1ec22fad7`, and the two complete-template control checkpoints are `378ae627225ac42807fdd1f811399c48c911210eb324185826675b3d6e8e417e` and `cf2d745bf05149f86628a1d497640dcdb9168d660fc36d131834856024dee714`.

The aggregates remain operator-retrieved private evidence. Reproduction requires access to the licensed AMI files and the pinned local snapshots. No public claim here includes microphone quality, natural stop/redirect prevalence, physical camera trajectories or actuator behavior.


## Four-seed complete-template control-head holdout

Two additional independent seeds expanded the complete-template holdout to four GPUHub runs. Each run used 240 training and 80 validation rows for `stop`, `redirect`, `query` and `none`. Mean accuracy was 0.828125 with sample standard deviation 0.018750. Macro-F1 was 0.831225 with sample standard deviation 0.016975. Selective coverage was 0.715625 with sample standard deviation 0.048278, selective accuracy was 0.902738 with sample standard deviation 0.025013 and head p95 was 0.176722 ms with sample standard deviation 0.038366.

Partial defer, stale, overlap, cancelled and low-confidence abstention were all 1.0 in every run. Receipt order was strict, and no event authorized execution or invoked an effect. This remains authored synthetic evidence.

The additional checkpoint hashes are seed 303 `1580c2ad6a64f417dba6e799c38233cf59d5ec111c28c024ff86a5f57c6dc366` and seed 304 `e3a78fb07536d649bc07c9db2454b58540fb455d48ec459a2e5109ed6aa4ac56`.

## Speech Commands Whisper-tiny lightweight comparison

Two GPUHub RTX 4090D runs trained a small MLP on frozen Whisper-tiny features from a speaker-disjoint Google Speech Commands v0.02 ten-keyword split. GPUHub-A seed 81 reached accuracy 0.954397 and macro-F1 0.954097 with head-only p95 0.098235 ms. GPUHub-B seed 82 reached accuracy 0.951140 and macro-F1 0.952088 with head-only p95 0.074853 ms. Both runs used 3,089 training rows and 614 validation rows with zero speaker overlap.

The mean accuracy was 0.952769, about 2.1 percentage points below the existing Whisper-small ten-label mean. The smaller encoder is retained as a lightweight deployment comparison and is not promoted over Whisper-small.

The Trigger replay covered current suggestion, incomplete defer, stale revision, expired observation, revoked grant, cancellation and low-confidence abstention. Receipt order was strict, with `execution_authorized=false` and `effect_invoked=false` throughout.

Source keyword labels remain separate from HyperReactor policy labels. The wave does not establish streaming ASR, microphone capture, AEC, natural interruption quality, network transport or device effects. Raw audio and checkpoints remain private.


## MOT17 real-frame optical-flow baseline

A two-server Farneback optical-flow wave used the MOT17-02-FRCNN sequence's actual 299 frames, with frames 8--200 for training and 201--299 for evaluation. Oracle flow ADE/FDE/p95 FDE was 3.704676/5.867870/22.378424 px, versus constant velocity 1.288644/2.128255/7.566373 px. Detector-region flow used 838 train and 186 evaluation samples, with a 0.536479 missing-history rate on evaluation. It reached ADE/FDE 9.735310/9.961694 px versus constant velocity 10.728086/11.831056 px, while its learned calibration head was worse.

The replay exercised suggestions, partial defer, stale, revoked, cancelled and low-confidence abstentions with strict receipt order. Every record retained execution_authorized=false and effect_invoked=false. This is a classical geometry and adapter diagnostic, not a promoted motion model. Camera calibration, 3D motion, multi-camera transfer and physical capture remain open. The earlier 401--600 pairing attempt is excluded because the authoritative ground-truth file ends at frame 299.


## MOT17 DIS optical-flow comparison

A second two-server OpenCV DIS medium comparison used the authoritative 299-frame MOT17-02-FRCNN split. Oracle DIS ADE/FDE/p95 FDE was 3.561255/5.634242/22.372927 px, versus constant velocity 1.288644/2.128255/7.566373 px. Detector-region DIS ADE/FDE was 9.665991/9.838188 px versus constant velocity 10.728086/11.831056 px, with 0.536479 missing-history rate. Calibration degraded on both servers. This is a negative classical-method comparison with strict, effect-free Trigger replay.


## Selected checkpoint weights for Harness

The two GPUHub runs produced 106 non-empty small Torch checkpoints totaling 62,425,622 bytes. They are published with SHA-256 provenance in research/duplex/hyperreactor/checkpoints/20270101/manifest.json and a loading boundary in the bundle README at research/duplex/hyperreactor/checkpoints/20270101/README.md. Advisory candidates, diagnostics and negative controls are labeled separately. These weights support Harness replay and Pareto comparisons only. They do not grant Trigger authority.

The publication intentionally excludes Whisper and DistilBERT base snapshots, raw audio/video/frames, private parquet-derived data, zero-byte outputs and the four approximately 77 MB Faster R-CNN checkpoints. Those artifacts remain in the private GPUHub workspace.



## ASR head Pareto search wave

A two-server exploratory sweep compared baseline, low-dropout and class-balanced heads over frozen Whisper-tiny decoder transcripts. GPUHub-A selected the baseline variant with all accuracy 0.912500, non-overlap accuracy 0.922680, selective accuracy 0.940541 at 0.953608 coverage and head p95 0.202195 ms. GPUHub-B selected the balanced variant with all accuracy 0.925000, non-overlap accuracy 0.938144, selective accuracy 0.942408 at 0.984536 coverage and head p95 0.132612 ms. Threshold sweeps reached 0.954802 selective accuracy at 0.912371 coverage on GPUHub-A and 0.955801 at 0.932990 coverage for the GPUHub-B baseline. These are dev-set comparisons and do not promote a production model.

The source and machine-readable evidence are [hvb_asr_pareto_head.py](../research/duplex/hyperreactor/hvb_asr_pareto_head.py), [HVB-ASR-PARETO-HEAD-WAVE-20270101.md](../research/duplex/hyperreactor/evidence/HVB-ASR-PARETO-HEAD-WAVE-20270101.md) and [hvb-asr-pareto-head-wave-20270101.json](../research/duplex/hyperreactor/evidence/hvb-asr-pareto-head-wave-20270101.json). Both runs retained query/none-only semantics, overlap abstention, strict receipt order and execution_authorized=false.


## Transcript-consistency negative comparison

A frozen Whisper-tiny and multilingual DistilBERT head was trained with bounded transcript deletion, neutral-token substitution, prefix truncation and repetition plus a clean-to-corrupted KL consistency term. GPUHub-A clean/corrupted accuracy was 0.900000/0.912500 with corrupted selective accuracy 0.939560 at 0.938144 coverage and head p95 0.249382 ms. GPUHub-B was 0.908333/0.891667 with selective accuracy 0.923497 at 0.943299 coverage and p95 0.162449 ms. Mean corrupted selective accuracy was 0.931529, below the existing robust head. The wave is a negative comparison for Harness regression, with overlap abstention and execution_authorized=false.

Source and report are hvb_asr_consistency_head.py and evidence/HVB-ASR-CONSISTENCY-HEAD-20270101.md.

## MOT17 target-presence Pareto search wave

A two-server crop-level search compared baseline, lower-learning-rate and focal-loss target-presence heads on the same track-ID-separated MOT17-02-FRCNN split. GPUHub-A selected focal loss at threshold 0.30 with accuracy 0.942055, precision 0.924751, recall 0.899347, F1 0.911872, AUROC 0.985490 and head p95 0.227163 ms. GPUHub-B selected the lower-learning-rate variant at threshold 0.60 with accuracy 0.960820, precision 0.937877, recall 0.945057, F1 0.941454, AUROC 0.992010 and head p95 0.258096 ms. The mean selected F1 is 0.926663 versus 0.911338 in the earlier target-presence wave.

This remains an oracle-box, ground-truth-crop recognition comparison. It does not establish full-frame detector proposals, association, calibration or physical camera performance. Source and machine-readable evidence are mot17_target_presence_pareto_head.py and evidence/MOT17-TARGET-PRESENCE-PARETO-WAVE-20270101.md.

## MOT17 target-motion confidence gate negative control

A two-server gate learned when to substitute a visual residual forecast for constant velocity using oracle track-conditioned crops. GPUHub-A visual residual ADE/FDE/p95 FDE was 1.7750/2.9358/10.2630 px versus constant velocity 1.4980/2.5064/9.3029 px. GPUHub-B was 1.7400/2.9360/9.2527 px versus the same constant-velocity baseline. The gate returned to constant velocity for most thresholds, and the learned residual remained slightly worse. These checkpoints are published only as negative controls. Source and evidence are mot17_target_motion_confidence_gate.py and evidence/MOT17-TARGET-MOTION-CONFIDENCE-GATE-20270101.md.

## AMI partial/revision low-dropout comparison

A two-server AMI prefix/revision run compared a lower-dropout, lower-learning-rate head without label smoothing against the existing partial/revision head. GPUHub-A and GPUHub-B both reached 0.675000 non-overlap accuracy and 0.669841 macro-F1, with selective coverage 0.950000 and 0.925000. Decoder-plus-head p95 was 69.503479 ms and 72.717996 ms, while head-only p95 stayed below 0.084 ms. The configuration did not improve the earlier result and remains a negative control. Source and evidence are ami_partial_revision_pareto_lowdrop.py and evidence/AMI-PARTIAL-REVISION-PARETO-LOWDROP-20270101.md.


## Whisper-small ASR robust-head corrected wave

Both GPUHub servers reran the frozen Whisper-small plus multilingual DistilBERT head with explicit `models/whisper-small` staging. GPUHub-A/B all-row accuracy was 0.937500/0.945833, non-overlap accuracy 0.958763/0.969072, selective accuracy 0.978610/0.973545 at 0.963918/0.974227 coverage and head p95 0.241962/0.111753 ms. Mean all-row accuracy 0.941667 exceeded the Whisper-tiny robust-head mean of 0.912500. The two checkpoints are advisory candidates only. Overlap forced abstention, empty-transcript rejection, strict receipt order, `execution_authorized=false` and `effect_invoked=false` held.


## AMI Whisper-small real-head comparison

Both GPUHub servers completed the corrected AMI Whisper-small run on the fixed meeting-level split. GPUHub-A/B all-row accuracy was 0.769231/0.800000, non-overlap accuracy 0.746667/0.773333 and selective accuracy 0.787879/0.807692. The mean all-row accuracy 0.784615 was below the Whisper-tiny mean 0.802564, so both adapter checkpoints are retained as negative controls only. Overlap abstention, strict receipt order and effect-free execution held.


## AMI Whisper-small partial/revision wave

The corrected two-server prefix/revision wave improved mean non-overlap accuracy to 0.737500 from 0.675000 for the selected Whisper-tiny retry2 comparison. Decoder-plus-head p95 increased to 131.428586/153.438528 ms on GPUHub-A/B from a 67.9233655 ms mean tiny baseline. Partial defer, stale abstention, overlap abstention, strict receipt order and effect-free execution all held. The new heads remain advisory quality/latency Pareto candidates.


## MINDs14 Whisper-small paired fusion wave

Both GPUHub servers completed the Whisper-small plus multilingual text fusion head on the 502-row MINDs14 zh-CN paired split. GPUHub-A/B accuracy was 0.910891/0.920792, macro-F1 0.909557/0.923772 and head p95 0.171778/0.095676 ms. Mean accuracy 0.915842 exceeded the Whisper-tiny comparison mean 0.905941. Trigger replay remained effect-free and generic banking labels were not mapped to HyperReactor policy labels.


## Speech Commands Whisper-small keyword wave

Both GPUHub servers completed the speaker-disjoint ten-keyword Whisper-small head. GPUHub-A/B accuracy was 0.975570/0.973941, macro-F1 0.975889/0.974158 and head p95 0.172179/0.136108 ms. Mean accuracy 0.974756 exceeded the Whisper-tiny mean 0.952769. Trigger replay remained effect-free, and the source keyword labels remain unmapped to HyperReactor policy labels.


## Whisper-small partial-revision fusion head

# SLUE-HVB Whisper-small partial-revision wave (2027-01-01)

This dual-GPUHub wave trains a frozen Whisper-small plus DistilBERT fusion head on ASAPP SLUE-HVB. Each training utterance is augmented with 35%, 70% and 100% transcript prefixes. Partial inputs are always deferred, overlap is always abstained, and the model remains advisory with `execution_authorized=false`.

## Pareto result

Against the selected Whisper-tiny full-corrected-v2 baseline, the two-server mean final accuracy moved from **0.891667** to **0.918750** and macro-F1 from **0.891595** to **0.918729**. Mean non-overlap accuracy moved from **0.902062** to **0.943299**. Mean selective accuracy moved from **0.926019** to **0.954770**, while head-only p95 latency increased from **0.174920 ms** to **0.209268 ms**. This is an accuracy-oriented advisory candidate with a latency trade-off.

| GPUHub | final accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 | checkpoint SHA-256 |
|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | 0.904167 | 0.904125 | 0.927835 | 0.941799 | 0.974227 | 0.227241 ms | `84c94bccd16c27875b3ecc0056140698ebd8e2d7d014e9e07b4984767ab3ed80` |
| gpuhub-b | 0.933333 | 0.933333 | 0.958763 | 0.967742 | 0.958763 | 0.191296 ms | `be1f1088ddfacc1dd39119b1edd94a2ba9a8faf74fab335de5109f21c32b8693` |

## Reproduction and scope

The published checkpoints are small head-only files. The Whisper and DistilBERT base-model caches, raw audio and private manifests remain excluded. This wave does not grant Trigger execution authority and does not validate live microphone capture, AEC or transport timing.



## Whisper-small streaming-prefix lifecycle proxy

# SLUE-HVB Whisper-small streaming-prefix proxy (2027-01-01)

The dual-server file-backed proxy uses the Whisper-small partial-revision fusion head on 80 balanced validation rows and five prefix ratios. It is an offline lifecycle probe.

| GPUHub | p50 decoder+head | p95 decoder+head | head-only p95 | partial defer | stale abstain | overlap abstain | receipt order |
|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | 72.364143 ms | 131.518969 ms | 0.064759 ms | 1.0 | 1.0 | 1.0 | True |
| gpuhub-b | 78.116762 ms | 142.203072 ms | 0.065368 ms | 1.0 | 1.0 | 1.0 | True |

Both runs kept every output advisory with `execution_authorized=false`. The proxy does not claim microphone, AEC, transport or live endpoint coverage.




## Whisper-small compact latency-oriented wave

# SLUE-HVB Whisper-small compact partial-revision wave (2027-01-01)

This dual-GPUHub wave keeps the frozen Whisper-small and DistilBERT encoders but reduces the fusion head hidden layer from 192 to 96 units. The same 500/240 SLUE-HVB split and 35/70/100 percent prefix augmentation are used. Partial inputs defer, overlap abstains, and execution remains advisory.

## Latency-oriented Pareto result

Against the paired 192-unit Whisper-small head, mean final accuracy moved from **0.916667** to **0.914583**, macro-F1 from **0.916610** to **0.914491**, and head-only p95 from **0.184876 ms** to **0.160483 ms**. This is a latency-oriented candidate rather than a replacement for the accuracy-oriented head.

| GPUHub | final accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 | checkpoint SHA-256 |
|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | 0.929167 | 0.929156 | 0.963918 | 0.978261 | 0.948454 | 0.147343 ms | `fedcbfabbd538e2241893d2e6050b303bc9794ae56646c5f615cb9173b425b78` |
| gpuhub-b | 0.900000 | 0.899826 | 0.917526 | 0.945055 | 0.938144 | 0.173623 ms | `813397aab8bcfbb6c2b722d84aba8164939935244b66e1ea1fa71512ec396ce8` |

The two compact checkpoints are small head-only files. Base-model caches, raw audio and private manifests remain excluded.




## MOT17 wider target-presence wave

# MOT17 wider target-presence wave (2027-01-01)

This dual-GPUHub wave widens the grayscale crop CNN from 8/16/24 channels to 16/32/48 and uses a 32-unit head. It keeps the same track-ID separated MOT17-02-FRCNN crop split and advisory Trigger replay.

## Pareto result

Against the previous target-presence Pareto head, mean accuracy moved from **0.951437** to **0.957010**, macro-F1 from **0.926663** to **0.935146**, AUROC from **0.988750** to **0.990749**, and head-only p95 from **0.242629 ms** to **0.264271 ms**. The wider model is an accuracy-oriented candidate with a measured latency cost.

| GPUHub | variant | accuracy | precision | recall | F1 | AUROC | p95 | SHA-256 |
|---|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | low_lr | 0.952826 | 0.933584 | 0.924229 | 0.928883 | 0.988300 | 0.238100 ms | `665701294c14e36fab51fa1d4a23f8c0a8ee0822196f7ddca4a9216078cfacb6` |
| gpuhub-b | low_lr | 0.961195 | 0.947639 | 0.935262 | 0.941410 | 0.993199 | 0.290443 ms | `9ddba5d43c1031201c674f942c381a426ea31b5f96d01d179f31d77369424f58` |

This remains oracle-box crop evidence. It does not establish detector proposals, association, camera calibration or physical effects.




## MOT17 wider residual visual-motion negative control

# MOT17 wider residual visual-motion wave (2027-01-01)

The corrected dual-GPUHub run widened the residual visual-motion network to 16/32/48 CNN channels with a 256/128 residual MLP. The first attempt had a stale reshape width and produced no artifacts. The corrected v2 run completed on both servers.

## Result

Both corrected runs were worse than the constant-velocity baseline. Mean ADE was **2.036225 px** versus **1.498015 px**, mean FDE **3.294921 px** versus **2.506389 px**, and mean p95 FDE **11.084639 px** versus **9.302923 px**. Mean head-only p95 was **0.379118 ms**. The checkpoints are retained as negative controls for Harness regression and are not promoted.

| GPUHub | model ADE | model FDE | model p95 FDE | CV ADE | CV FDE | CV p95 FDE | head p95 | SHA-256 |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | 2.077775 | 3.331686 | 11.520023 | 1.498015 | 2.506389 | 9.302923 | 0.344286 ms | `df9f7d50d089d39fd7c5234344c9a49d073e703cc1d921246a2b684d73b0a0c9` |
| gpuhub-b | 1.994675 | 3.258155 | 10.649254 | 1.498015 | 2.506389 | 9.302923 | 0.413950 ms | `a86af4013cf798fb0dfe91d138c10ae2dc300274d780f4ae8c631348d79ce298` |

All outputs remained advisory and effect-free. Raw frames and derived crops remain private.




## MOT17 narrow target-presence wave

# MOT17 narrow target-presence wave (2027-01-01)

This dual-GPUHub wave narrows the grayscale crop CNN to 4/8/12 channels with an 8-unit head, keeping the same track-ID separated MOT17-02-FRCNN crop split and advisory replay.

## Pareto result

Against the previous target-presence Pareto head, mean accuracy moved from **0.951437** to **0.955791**, macro-F1 from **0.926663** to **0.934023**, AUROC from **0.988750** to **0.990292**, and head-only p95 from **0.242629 ms** to **0.230075 ms**. This narrow model improves the measured dev-set frontier and is a candidate for low-latency Harness experiments.

| GPUHub | variant | accuracy | precision | recall | F1 | AUROC | p95 | SHA-256 |
|---|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | baseline | 0.955753 | 0.925815 | 0.942806 | 0.934233 | 0.990944 | 0.203365 ms | `fe0edfbe6dc3373bb5be55c9134454a7171f925b2145df88e4aa62eb8d39700f` |
| gpuhub-b | baseline | 0.955828 | 0.932817 | 0.934812 | 0.933813 | 0.989639 | 0.256785 ms | `ee4d175d7c1826f002661cff150e71a810acc1738278de8444833d1f9530f3ae` |

This remains oracle-box crop evidence. It does not establish detector proposals, association, camera calibration or physical effects.




## AMI Whisper-small class weighting

The follow-up AMI wave compared inverse-frequency weighting with a fixed 1.5x query weight on the same ES2008a plus IS1000a train and ES2008b dev split. Inverse-frequency weighting is retained as a negative control because its two-server mean accuracy was 0.782051 and macro-F1 0.766679. The mild 1.5x query weight produced mean accuracy 0.794872, macro-F1 0.778510, non-overlap accuracy 0.773333 and head p95 0.134404 ms, so it is an advisory candidate for Harness comparison. Overlap remains forced to abstain, and no effect is authorized or invoked.

Artifacts and source adapters are listed in the public checkpoint manifest and under `research/duplex/hyperreactor/evidence/`.


## Continued dual-GPUHub Pareto waves

The 2.0x AMI query-weight wave trades a small head-latency increase for higher mean accuracy and macro-F1. The calibrated HVB Whisper-small wave selects thresholds on the fixed validation split and is retained as an advisory candidate pending held-out confirmation. Neither wave maps a source label to stop or redirect, and no effect is authorized or invoked.
\n\n## Gated fusion diagnostic\n\nThe gated audio-text fusion variant completed on both GPUHub servers but did not enter the default Pareto set. Its mean quality matched the robust baseline while head latency increased to 0.661214 ms. The artifacts remain available for Harness ablation and architecture comparison.\n\n\n## Low-rank HVB candidate\n\nThe low-rank head preserves the query-or-none and overlap-abstain contract while reducing weight footprint. It was evaluated as a head-only wave, so Trigger replay ordering remains unmeasured.\n

## MOT17 fixed-threshold velocity-smoothing negative control (2027-01-01)

The formal fixed-threshold replay ran on both GPUHub servers with alpha=0.7 and a 0.4-pixel acceleration threshold. The corrected vector-norm implementation matched constant velocity within numerical tolerance and left p95 unchanged, so this wave is a negative control for Harness regression rather than a Trigger candidate. The earlier offline analysis showed apparent ADE/FDE gains because acceleration components were incorrectly scaled by the mean image dimension. The formal evidence and source are published under esearch/duplex/hyperreactor/evidence/ and mot17_velocity_smoothing_fixed.py, with both tiny checkpoints listed in the manifest.



## MOT17 target-presence cross-seed confirmation (2027-01-01)

Seeds 341 and 342 both selected the low-learning-rate target-presence head on the fixed MOT17-02-FRCNN crop split. Mean F1 improved from 0.887287 to 0.931727 and mean AUROC from 0.981486 to 0.990187, with 0.230451 ms mean head-only p95. This is an advisory Harness comparison candidate with xecution_authorized=false. It is a cross-seed confirmation rather than an independent sequence holdout. Oracle crops, detector proposals, association and calibration remain unmeasured.



## MOT17 alpha=.95 velocity-smoothing mixed Pareto comparison (2027-01-01)

The corrected alpha=.95 replay improves ADE/FDE on both GPUHub servers. GPUHub-A improves p95, and GPUHub-B regresses p95 by 0.047823 px. Mean deltas are ADE -0.029438 px, FDE -0.051243 px and p95 +0.021903 px. This remains an advisory comparison with xecution_authorized=false, not a default Trigger policy. The acceleration unit is the pixel-space vector norm.



## MOT17 alpha=.95 threshold=6px velocity-smoothing Pareto candidate (2027-01-01)

The corrected alpha=.95, 6-pixel threshold replay improves ADE, FDE and p95 FDE on both GPUHub servers. Mean deltas are ADE -0.028526 px, FDE -0.049602 px and p95 -0.009175 px. This is an advisory comparison candidate with xecution_authorized=false, not a default Trigger policy. Independent sequence and detector-proposal validation remain required.



The corrected alpha=.95, 6-pixel threshold replay improves ADE, FDE and p95 FDE on both GPUHub servers. Mean deltas are ADE -0.028526 px, FDE -0.049602 px and p95 -0.009175 px. This is an advisory comparison candidate with xecution_authorized=false, not a default Trigger policy. Independent sequence and detector-proposal validation remain required.


