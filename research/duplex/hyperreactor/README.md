# HyperReactor local model adaptation

This directory records the 2026-12-31 GPUHUB training wave and keeps the small
model adapters that can be reviewed with the rest of the duplex research. Selected small trained checkpoints are published under checkpoints/20270101/ for Harness replay and comparison. Base-model snapshots, raw data and heavy detector weights remain outside this repository. The public tree contains source, fixtures, hashes, metrics and this explicitly listed checkpoint bundle, so a checkout never silently downloads or executes a model.

## What is included

- `text_intent_transformer.py` and `audio_intent_head.py` train frozen
  multilingual DistilBERT and Whisper-small encoders with small intent heads.
- `minds14_audio_head.py`, `minds14_text_head.py` and `minds14_fusion_head.py`
  train reusable speech, text and paired specialists on a local licensed
  MINDs14 zh-CN parquet file.
- `speech_commands_head.py` trains a frozen Whisper-small keyword specialist
  on a speaker-disjoint Google Speech Commands subset. Source labels stay
  unchanged and the result remains advisory.
- `speech_massive_audio_head.py` runs a bounded Speech-MASSIVE loader smoke with
  explicit 48 kHz to 16 kHz resampling. It preserves source intents and keeps
  the CC-BY-NC-SA dataset research-only.
- `speech_massive_trigger_mapping_probe.py` records a conservative review of
  all 60 Speech-MASSIVE source intents. It accepts zero mappings to the four
  HyperReactor policy labels and prevents a pseudo-labeled policy head.
- `speech_commands_split.py` creates a deterministic speaker-disjoint split
  when a bounded source shard needs a documented holdout.
- `hyperreactor_fixture_fusion.py` trains the four HyperReactor labels
  `stop`, `redirect`, `query` and `none` on the checked-in fixture. Audio is a
  controlled tone/noise proxy and is an architecture smoke only.
- `target_recognition.py` returns read-only target observations. It never emits
  a device coordinate or an effect.
- `motion_predictor.py` returns an advisory forecast. The Host still owns
  freshness, rights, cancellation and receipts.
- `target_recognition_robust.py` and `motion_predictor_robust.py` exercise
  synthetic distractors, blur, noise, partial occlusion, missing runs and
  irregular intervals. Their outputs stay read-only or advisory.
- `trigger_adapter_contract.py` and `trigger_model_adapter.py` expose the
  effect-free `hyperreactor.trigger.model-advice/1` envelope. A suggestion is
  never an authorization.
- `paired_duplex_replay.py` feeds one paired audio/transcript event stream to
  rule, ASR-to-text, direct-audio and fusion adapters. It exercises revisions,
  interruption candidates, overlap, echo and stale input while preserving
  receipt order and effect-free execution.
- `hvb_partial_revision_hidden48_weighted.py` and its runner record a dual-GPUHub
  hidden48 lower-bound experiment. It keeps final-revision weighting and the
  partial-defer/overlap-abstain contract. The published result is diagnostic only
  because heldout quality regresses against the hidden64 candidate.

`training_plan.json` describes the resource slots and seeds. `coverage.json`
contains the collected metrics and checkpoint hashes. The `evidence/` directory
contains compact integration summaries from the Host suites.

## Re-run the local checks

The adapter checks use only the Python standard library.

```sh
python -m unittest discover -s research/duplex/hyperreactor -p 'test_*.py'
python research/duplex/hyperreactor/trigger_adapter_contract.py
python research/duplex/hyperreactor/paired_duplex_replay.py
```

The neural training scripts need the optional research environment, a suitable
PyTorch build, `transformers`, and the local model cache. Example commands are
shown below. They write weights outside the repository.

```sh
python research/duplex/hyperreactor/hyperreactor_fixture_fusion.py \
  --audio-model /path/to/whisper-small \
  --text-model /path/to/distilbert-multilingual \
  --seed-file research/duplex/hyperreactor/demo.tsv \
  --device cuda:0 --seed 61 --repeats 30 --epochs 60 --batch 16 \
  --out /tmp/hr-fixture-fusion/result.json
python research/duplex/hyperreactor/target_recognition.py \
  --device cuda:0 --seed 31 --steps 1000 --out /tmp/hr-target.json
python research/duplex/hyperreactor/motion_predictor.py \
  --device cuda:0 --seed 37 --steps 1400 --out /tmp/hr-motion.json
python research/duplex/hyperreactor/target_recognition_robust.py \
  --device cuda:0 --seed 81 --steps 1400 \
  --out /tmp/hr-target-robust/seed81.json
python research/duplex/hyperreactor/target_recognition_robust.py \
  --device cuda:0 --seed 84 --steps 1400 \
  --out /tmp/hr-target-robust/seed84.json
python research/duplex/hyperreactor/motion_predictor_robust.py \
  --device cuda:0 --seed 83 --steps 1800 \
  --out /tmp/hr-motion-robust/seed83.json
python research/duplex/hyperreactor/motion_predictor_robust.py \
  --device cuda:0 --seed 85 --steps 1800 \
  --out /tmp/hr-motion-robust/seed85.json

python research/duplex/hyperreactor/speech_commands_split.py \
  --source /path/to/speech-validation.parquet \
  --train-out /tmp/speech-trigger-train.parquet \
  --validation-out /tmp/speech-trigger-validation.parquet \
  --labels 0,1,2,3,4,5,6,7,8,9 --holdout-mod 0
python research/duplex/hyperreactor/speech_commands_head.py \
  --model /path/to/whisper-small \
  --train-parquet /tmp/speech-trigger-train.parquet \
  --validation-parquet /tmp/speech-trigger-validation.parquet \
  --device cuda:0 --seed 61 --epochs 25 --batch 16 --max-per-class 500 \
  --labels 0,1,2,3,4,5,6,7,8,9 --out /tmp/hr-speech-trigger/result.json
```

## Environment and checkpoint handling

The captured GPUHUB environment records Python 3.12.3, PyTorch 2.7.1+cu126 and CUDA runtime 12.6 on both servers. GPUHUB-A reports driver 595.84 and GPUHUB-B reports driver 595.91.07. The complete hardware and command snapshot is in `environment.json`.

Each robust command writes a JSON result and a sibling .pt checkpoint below the --out path. The selected small outputs are mirrored in checkpoints/20270101/ with SHA-256 entries in its manifest. Private base snapshots, raw training artifacts and heavy detector checkpoints remain outside the checkout.

## GPUHub local audio replay

The independent local-audio prototype from branch `dsh/local-audio-stream` was replayed on GPUHub-A and GPUHub-B with `faster-whisper` 1.2.1, CTranslate2 4.9.5, the `Systran/faster-whisper-tiny` snapshot at revision `d90ca5fe260221311c53c58e660288d3deb8d356`, CUDA float16 and the public-domain `jfk.wav` sample from whisper.cpp. The source hash was `59dfb9a4acb36fe2a2affc14bacbee2920ff435cb13cc314a08c13f66ba7860e`.

The clean replay used closed admission and no barge-in. Each server completed five utterance rounds and submitted 26 partial or final events with zero Host rejections. GPUHub-A recorded partial/final p95 latencies of 18.906/28.708 ms. GPUHub-B recorded 31.184/31.848 ms. Peak whole-GPU allocation delta was 500 MiB on each server. A separate stop-mode replay emitted one `voice_stop` and rejected later events after estop. Every replay kept `execution_authorized=false`.

This is a bounded GPU streaming and VoiceGate mirror observation. The tiny model split the long sample into five finals and produced errors such as `S` and `Knock!`, so the run does not establish ASR accuracy. It does not cover microphone capture, AEC, production Host integration, network transport, raw audio retention or model promotion. No weights or audio binaries are committed.

## GPUHub local detector smoke

The independent `dsh/local-detector-prototype` worker was replayed on GPUHub-A and GPUHub-B with the pinned torchvision SSDLite320 COCO checkpoint, a 512 MiB per-process budget and a procedural Pillow icon scene. Both servers completed 6/6 protocol runs with two objects per run. The procedural phone icon was detected in all six runs with IoU 0.9099. Warm worker p95 latency was 25.362 ms on GPUHub-A and 60.723 ms on GPUHub-B. Peak allocated memory was 32.09 MiB with 80 MiB reserved.

Each server also passed eight typed refusal probes for hidden CUDA, insufficient VRAM, tiny allocator budgets, missing weights and checksum tampering. The fixture basketball was classified as `clock`, so this evidence covers CUDA loading, bounded protocol behavior and read-only target observations. It does not establish real UI or camera accuracy, calibration, DPI mapping or device effects. Every result kept `execution_authorized=false`. No weights or rendered frames are committed.


## GPUHub ASR and detector co-residency replay

Both GPUHub servers loaded the local `faster-whisper-tiny` CUDA model and the CUDA-only SSDLite320 detector on the same RTX 4090 D. Three detector requests ran serially, followed by three detector requests while an ASR transcription overlapped in a separate thread. The replay used a public-domain 16 kHz WAV decoded into in-memory PCM and a procedural detector fixture. It remained read-only with `execution_authorized=false`.

| server | ASR load (ms) | ASR transcription (ms) | detector serial p95 (ms) | detector concurrent p95 (ms) | free VRAM before / after ASR / after replay (MiB) |
| --- | ---: | ---: | ---: | ---: | --- |
| GPUHub-A | 197.707 | 73.911 | 72.513 | 132.074 | 23725.69 / 23629.69 / 23579.69 |
| GPUHub-B | 146.765 | 81.179 | 57.998 | 115.713 | 23725.75 / 23629.75 / 23579.75 |

Both servers completed the combined replay and produced the exact fixture sentence. Concurrent detector p95 increased relative to serial, which is a scheduler signal rather than a production latency guarantee. The test does not cover real microphone acoustics, camera accuracy, AEC, Host integration, network transport or device effects. No weights, raw audio or rendered frames are committed.


## GPUHub local OCR smoke

The independent CUDA-only EasyOCR 1.7.2 worker from branch `dsh/local-vision-operator` was replayed on GPUHub-A and GPUHub-B with craft detection, English and simplified-Chinese recognizers, a 1024 MiB process budget and a deterministic Pillow UI fixture. Each server completed six repeated requests. Model load was 2634.52 ms on GPUHub-A and 2179.67 ms on GPUHub-B. Warm wall p95 was 211.64 ms and 234.11 ms, with peak torch allocation 500.94 MiB on both servers.

The Linux GPUHub image lacked the CJK font at the fixture path, so the Chinese line rendered as a placeholder. Four of five fixture lines matched on every run. This is a CUDA loading and repeated-inference smoke, not multilingual or real screenshot accuracy. The first stale detector URL was rejected as a typed `model_missing` response before the rerun used the public EasyOCR detector release. No weights, screenshots or raw frames are committed, and every result kept `execution_authorized=false`.


## Specialist observation Trigger envelope

`specialist_observation_adapter.py` carries local OCR, detector and motion observations through `hyperreactor.trigger.specialist-observation/1`. The record includes source, kind, model revision, input revision, observation timestamp, payload SHA-256 and an explicit status. Incomplete results defer. Stale revisions, expired observations, revoked grants, cancellations and low confidence abstain. Every record keeps `execution_authorized=false`.

The unit tests cover the envelope rules. The private GPUHub replay wrapped the actual detector, EasyOCR and motion artifacts, producing three current suggestions and three abstentions for stale, revoked and cancelled cases. This is a provenance and lifecycle boundary. It does not grant a device effect or replace Host receipts, rights checks or emergency stop handling.



## MINDs14 Whisper-tiny fusion comparison

The two-server Whisper-tiny plus multilingual text fusion comparison is summarized in [evidence/MINDS14-WHISPER-TINY-FUSION-WAVE-20270101.md](evidence/MINDS14-WHISPER-TINY-FUSION-WAVE-20270101.md) and [evidence/minds14-whisper-tiny-fusion-wave-20270101.json](evidence/minds14-whisper-tiny-fusion-wave-20270101.json). It remains a lightweight negative comparison against the Whisper-small paired baseline.

## Speech Commands Whisper-tiny comparison

The two-server frozen Whisper-tiny comparison is summarized in [evidence/SPEECH-COMMANDS-WHISPER-TINY-WAVE-20270101.md](evidence/SPEECH-COMMANDS-WHISPER-TINY-WAVE-20270101.md) and [evidence/speech-commands-whisper-tiny-wave-20270101.json](evidence/speech-commands-whisper-tiny-wave-20270101.json). It remains a ten-keyword advisory specialist and does not map source labels to HyperReactor policy labels.

## MINDs14 real paired replay

The private GPUHub paired replay is summarized in
[evidence/MINDS14-REAL-PAIRED-REPLAY-20270101.md](evidence/MINDS14-REAL-PAIRED-REPLAY-20270101.md)
and the machine-readable
[evidence/minds14-real-paired-replay-20270101.json](evidence/minds14-real-paired-replay-20270101.json).
Both servers used the same 101-row holdout. Fusion accuracy was 0.910891 on
the generic 14-class banking labels, with 0.960396 agreement against the text
head. The Trigger wrapper returned `defer` for partial input, `suggestion` for
current final candidates, and `abstain` for stale, overlap, echo and
low-confidence cases. These policy cases use `intent=none` only as an
effect-free placeholder. They do not establish HyperReactor policy accuracy or
production voice latency.

## Promotion boundary

The results are advisory. The fixture fusion scores do not establish speech
recognition, microphone capture, echo handling, interruption quality or
full-duplex latency. MINDs14 is a generic banking-intent benchmark and does not
supply HyperReactor stop/redirect labels. Real multilingual, multi-speaker and
revision-heavy evaluation is required before promotion. The trusted Host voice
Stop path and the existing Trigger rights checks remain authoritative.

## Relationship to the existing mainline

This package is an incremental research adapter. It does not create a second
production Trigger path. The repository already contains the fast-path runner
and intent/AV replay work tracked by Issue #727 and PRs #748, #435, #411 and
#556, plus the public resource ledger in PR #757. This directory adds the
GPUHUB checkpointed heads, a four-label fixture bridge and machine-readable
evidence that can be reviewed against those existing paths.

`environment.json` records Python, PyTorch, CUDA, driver, GPU, command, queue,
stop and recovery metadata. The causal policy and motion baselines are included
there. A real-frame Farneback optical-flow baseline is now recorded in the evidence below.
It remains a diagnostic comparison, and promotion still requires stronger detector
association, calibration, more sequences and device validation.


## MOT17 real-frame optical-flow motion wave

The two-server Farneback optical-flow and detector-region comparison is summarized in [evidence/MOT17-OPTICAL-FLOW-RETRY1-WAVE-20270101.md](evidence/MOT17-OPTICAL-FLOW-RETRY1-WAVE-20270101.md) and [evidence/mot17-optical-flow-retry1-wave-20270101.json](evidence/mot17-optical-flow-retry1-wave-20270101.json). The sequence metadata reports 299 frames, so the authoritative split is frames 8--200 for training and 201--299 for evaluation. Oracle flow and its calibration head remain weaker than constant velocity. The detector-region path is retained as an advisory adapter diagnostic with explicit missing-history and lifecycle limits.


## Optical-flow Trigger adapter

[optical_flow_motion.py](optical_flow_motion.py) aggregates bounded per-region flow samples into a short-horizon advisory forecast and forwards provenance, freshness, revision, cancellation and confidence checks to the existing specialist observation envelope. It never emits a device coordinate or authorizes an effect. [test_optical_flow_motion.py](test_optical_flow_motion.py) covers suggestion, defer, stale and cancellation paths.


## MOT17 DIS optical-flow comparison

A second classical comparison is summarized in [evidence/MOT17-DIS-OPTICAL-FLOW-WAVE-20270101.md](evidence/MOT17-DIS-OPTICAL-FLOW-WAVE-20270101.md) and [evidence/mot17-dis-optical-flow-wave-20270101.json](evidence/mot17-dis-optical-flow-wave-20270101.json). OpenCV DIS is slightly better than Farneback on this sequence but remains weaker than constant velocity on oracle tracks. It is retained as a negative method comparison.


## Public checkpoint bundle for Harness

The selected small outputs from both GPUHub servers are now available in checkpoints/20270101/ with a machine-readable manifest and loading boundary. The bundle includes 182 non-empty Torch checkpoints under 5 MB each, totaling 90,365,118 bytes, including speech/text heads, target-presence and motion heads, optical-flow comparisons, velocity-smoothing gates and their negative controls. The files remain advisory. Harness must keep the existing Trigger lifecycle, provenance and effect-free execution contract. Base-model snapshots, raw audio/video/frames, private derived datasets and the four large Faster R-CNN checkpoints are intentionally excluded.



## ASR head Pareto search wave

The latest two-server search compared baseline, low-dropout and class-balanced fusion heads over frozen Whisper-tiny decoder transcripts. Results and limitations are in [evidence/HVB-ASR-PARETO-HEAD-WAVE-20270101.md](evidence/HVB-ASR-PARETO-HEAD-WAVE-20270101.md) and [evidence/hvb-asr-pareto-head-wave-20270101.json](evidence/hvb-asr-pareto-head-wave-20270101.json). The reusable head source is [hvb_asr_pareto_head.py](hvb_asr_pareto_head.py). It remains advisory and uses an exploratory dev-set Pareto search, so the selected weights are comparison candidates rather than a production default.



## Transcript-consistency negative comparison

The bounded transcript-consistency head applies deletion, neutral-token substitution, prefix truncation and repetition perturbations while keeping the Whisper-tiny and DistilBERT encoders frozen. Its source is [hvb_asr_consistency_head.py](hvb_asr_consistency_head.py), and the negative comparison is summarized in [evidence/HVB-ASR-CONSISTENCY-HEAD-20270101.md](evidence/HVB-ASR-CONSISTENCY-HEAD-20270101.md). It is included for Harness regression and remains below the existing robust head, so it is not a production default.



## MOT17 target-presence Pareto search wave

The latest two-server crop-level search compared baseline, lower-learning-rate and focal-loss target-presence heads. Results and limitations are in [evidence/MOT17-TARGET-PRESENCE-PARETO-WAVE-20270101.md](evidence/MOT17-TARGET-PRESENCE-PARETO-WAVE-20270101.md) and [evidence/mot17-target-presence-pareto-wave-20270101.json](evidence/mot17-target-presence-pareto-wave-20270101.json). The reusable source is [mot17_target_presence_pareto_head.py](mot17_target_presence_pareto_head.py). The selected weights improve the bounded crop-level F1 comparison, while oracle boxes and ground-truth crops remain explicit limitations.



## MOT17 target-motion confidence gate negative control

The two-server gate comparison is summarized in [evidence/MOT17-TARGET-MOTION-CONFIDENCE-GATE-20270101.md](evidence/MOT17-TARGET-MOTION-CONFIDENCE-GATE-20270101.md) and [evidence/mot17-target-motion-confidence-gate-20270101.json](evidence/mot17-target-motion-confidence-gate-20270101.json). Its source is [mot17_target_motion_confidence_gate.py](mot17_target_motion_confidence_gate.py). The learned visual residual remained slightly worse than constant velocity, so these checkpoints are published only as negative controls for Harness regression and are not Trigger candidates.



## AMI partial/revision low-dropout comparison

The independent low-dropout, lower-learning-rate AMI head is summarized in [evidence/AMI-PARTIAL-REVISION-PARETO-LOWDROP-20270101.md](evidence/AMI-PARTIAL-REVISION-PARETO-LOWDROP-20270101.md) and [evidence/ami-partial-revision-pareto-lowdrop-20270101.json](evidence/ami-partial-revision-pareto-lowdrop-20270101.json). Its source is [ami_partial_revision_pareto_lowdrop.py](ami_partial_revision_pareto_lowdrop.py). It matched the earlier bounded partial/revision accuracy and is retained as a negative control rather than a new default.



## Whisper-small ASR robust-head wave

The corrected two-server Whisper-small decoder-transcript fusion wave is summarized in [evidence/HVB-ASR-ROBUST-SMALL-WAVE-20270101.md](evidence/HVB-ASR-ROBUST-SMALL-WAVE-20270101.md) and [evidence/hvb-asr-robust-small-wave-20270101.json](evidence/hvb-asr-robust-small-wave-20270101.json). It improves the bounded Whisper-tiny robust-head comparison, while remaining an advisory query/none specialist pending an independent holdout and full policy-label mapping.


## AMI Whisper-small real-head comparison

The two-server AMI Whisper-small comparison is summarized in [evidence/AMI-REAL-HEAD-WHISPER-SMALL-WAVE-20270101.md](evidence/AMI-REAL-HEAD-WHISPER-SMALL-WAVE-20270101.md) and [evidence/ami-real-head-whisper-small-wave-20270101.json](evidence/ami-real-head-whisper-small-wave-20270101.json). It is published as a negative-control comparison because the fixed meeting-level split favored the existing Whisper-tiny real-head mean accuracy.


## AMI Whisper-small partial and revision wave

The two-server Whisper-small prefix/revision comparison is summarized in [evidence/AMI-PARTIAL-REVISION-WHISPER-SMALL-WAVE-20270101.md](evidence/AMI-PARTIAL-REVISION-WHISPER-SMALL-WAVE-20270101.md) and [evidence/ami-partial-revision-whisper-small-wave-20270101.json](evidence/ami-partial-revision-whisper-small-wave-20270101.json). It improves the bounded Whisper-tiny quality comparison with a substantial decoder-latency cost, so the checkpoints are advisory Pareto candidates rather than a universal default.


## MINDs14 Whisper-small paired fusion wave

The two-server Whisper-small plus text fusion comparison is summarized in [evidence/MINDS14-WHISPER-SMALL-FUSION-WAVE-20270101.md](evidence/MINDS14-WHISPER-SMALL-FUSION-WAVE-20270101.md) and [evidence/minds14-whisper-small-fusion-wave-20270101.json](evidence/minds14-whisper-small-fusion-wave-20270101.json). It improves the bounded Whisper-tiny comparison, while generic banking labels remain unmapped to HyperReactor policy labels.


## Speech Commands Whisper-small keyword wave

The two-server Whisper-small ten-keyword specialist is summarized in [evidence/SPEECH-COMMANDS-WHISPER-SMALL-WAVE-20270101.md](evidence/SPEECH-COMMANDS-WHISPER-SMALL-WAVE-20270101.md) and [evidence/speech-commands-whisper-small-wave-20270101.json](evidence/speech-commands-whisper-small-wave-20270101.json). It improves the bounded Whisper-tiny comparison and remains advisory because source keyword labels are not HyperReactor policy labels.

## AMI class-weight wave (2027-01-01)

`ami_duplex_real_head_small_balanced.py` evaluates inverse-frequency query weighting on the fixed AMI meeting split. It is published with both GPUHub checkpoints as a negative control because its mean metrics regress against the prior Whisper-small v4 head. `ami_duplex_real_head_small_mildbalanced.py` evaluates a fixed 1.5x query weight and is an advisory candidate, improving the two-server mean accuracy to 0.794872 and macro-F1 to 0.778510 while keeping head p95 at 0.134404 ms. Both variants preserve query-or-none semantics, forced overlap abstention and `execution_authorized=false`.

See `evidence/AMI-REAL-HEAD-SMALL-BALANCED-WAVE-20270101.md` and `evidence/AMI-REAL-HEAD-SMALL-MILDBALANCED-WAVE-20270101.md`.

## 2027-01-01 continued Pareto waves

The AMI aggressive 2.0x query-weight pair is an accuracy-oriented advisory candidate with two-server mean accuracy 0.797436, macro-F1 0.779861 and head p95 0.137870 ms. The HVB calibrated Whisper-small pair uses dev-set thresholds 0.75 and 0.80, improving mean all-row accuracy to 0.950000 and mean selected accuracy to 0.983696 at 0.948454 coverage. Both waves keep query-or-none semantics, forced overlap abstention and execution_authorized=false.
\n## Gated fusion diagnostic (2027-01-01)\n\nThe gated Whisper-small plus DistilBERT architecture uses separate 96-unit modality projections with a bounded sigmoid gate and fused/product/difference features. It is retained as a diagnostic because mean accuracy is 0.941667 and head p95 is 0.661214 ms, worse latency than the calibrated concatenation candidate. Outputs remain advisory and overlap is forced to abstain.\n\n## Low-rank HVB candidate (2027-01-01)\n\nThe rank-32 bottleneck and 64-unit head reduce checkpoint size by about 81.6 percent versus the calibrated 192-unit head. Mean head p95 is 0.186128 ms, with mean accuracy 0.945833. It is a footprint/latency Pareto candidate and remains advisory pending held-out confirmation.\n

## MOT17 fixed-threshold velocity-smoothing negative control (2027-01-01)

The formal two-GPUHub fixed-threshold replay is documented in [evidence/MOT17-VELOCITY-SMOOTHING-FIXED-WAVE-20270101.md](evidence/MOT17-VELOCITY-SMOOTHING-FIXED-WAVE-20270101.md) and [evidence/mot17-velocity-smoothing-fixed-wave-20270101.json](evidence/mot17-velocity-smoothing-fixed-wave-20270101.json). Its source is [mot17_velocity_smoothing_fixed.py](mot17_velocity_smoothing_fixed.py). With alpha=0.7 and a 0.4-pixel acceleration threshold, both servers matched constant velocity within numerical tolerance and did not improve p95. The checkpoints are published only as negative controls for Harness regression and are not Trigger candidates. Earlier offline gains came from an acceleration-unit error that scaled components by the mean image dimension instead of using the vector norm. The formal run uses corrected vector-norm units.



## MOT17 target-presence cross-seed confirmation (2027-01-01)

The two-server cross-seed confirmation is summarized in [evidence/MOT17-TARGET-PRESENCE-CROSSSEED-20270101.md](evidence/MOT17-TARGET-PRESENCE-CROSSSEED-20270101.md) and [evidence/mot17-target-presence-crossseed-20270101.json](evidence/mot17-target-presence-crossseed-20270101.json). The reusable runner is [run_mot17_target_presence_crossseed_wave.py](run_mot17_target_presence_crossseed_wave.py). Seeds 341 and 342 both selected the low-learning-rate head on the fixed crop split, improving mean F1 and AUROC over the baseline. It remains an advisory Harness comparison candidate, not an independent sequence holdout or a Trigger authorization. Ground-truth crops and oracle boxes remain explicit limitations.



## MOT17 alpha=.95 velocity-smoothing mixed Pareto comparison (2027-01-01)

The formal two-GPUHub replay is summarized in [evidence/MOT17-VELOCITY-SMOOTHING-ALPHA95-20270101.md](evidence/MOT17-VELOCITY-SMOOTHING-ALPHA95-20270101.md) and [evidence/mot17-velocity-smoothing-alpha95-20270101.json](evidence/mot17-velocity-smoothing-alpha95-20270101.json). It improves ADE/FDE on both servers. GPUHub-A also improves p95, while GPUHub-B p95 regresses by 0.047823 px, so the mean trade-off is retained only as a mixed-Pareto advisory comparison. It uses corrected pixel vector-norm units and is not a default Trigger policy.



## AMI hidden128 temperature-calibration held-out diagnostic (2027-01-01)

The repaired hidden128 temperature-calibration held-out wave is summarized in [evidence/AMI-REAL-DUPLEX-HIDDEN128-TEMPCAL-HELDOUT-WAVE-20270101.md](evidence/AMI-REAL-DUPLEX-HIDDEN128-TEMPCAL-HELDOUT-WAVE-20270101.md) and [evidence/AMI-REAL-DUPLEX-HIDDEN128-TEMPCAL-HELDOUT-WAVE-20270101.json](evidence/AMI-REAL-DUPLEX-HIDDEN128-TEMPCAL-HELDOUT-WAVE-20270101.json). Its held-out mean accuracy and F1 are below the 192-unit baseline, while selective accuracy rises only at much lower coverage. It is a high-precision/low-coverage diagnostic and is not an active or Trigger candidate. Outputs remain query/none-only, overlap-abstaining and execution-free.



## MOT17 alpha=.95 threshold=6px velocity-smoothing Pareto candidate (2027-01-01)

The formal two-GPUHub replay is summarized in [evidence/MOT17-VELOCITY-SMOOTHING-ALPHA95T6-20270101.md](evidence/MOT17-VELOCITY-SMOOTHING-ALPHA95T6-20270101.md) and [evidence/mot17-velocity-smoothing-alpha95t6-20270101.json](evidence/mot17-velocity-smoothing-alpha95t6-20270101.json). Both servers improve ADE, FDE and p95 FDE against constant velocity with corrected pixel vector-norm units. It remains an advisory comparison candidate pending independent-sequence and detector-proposal validation.



The formal two-GPUHub replay is summarized in [evidence/MOT17-VELOCITY-SMOOTHING-ALPHA95T6-20270101.md](evidence/MOT17-VELOCITY-SMOOTHING-ALPHA95T6-20270101.md) and [evidence/mot17-velocity-smoothing-alpha95t6-20270101.json](evidence/mot17-velocity-smoothing-alpha95t6-20270101.json). Both servers improve ADE, FDE and p95 FDE against constant velocity with corrected pixel vector-norm units. It remains an advisory comparison candidate pending independent-sequence and detector-proposal validation.

## AMI rank-32 temperature-calibrated held-out diagnostic (2027-01-02)

The compact rank-32 AMI fusion wave is summarized in [evidence/AMI-REAL-DUPLEX-RANK32-TEMPCAL-HELDOUT-WAVE-20270102.md](evidence/AMI-REAL-DUPLEX-RANK32-TEMPCAL-HELDOUT-WAVE-20270102.md) and [evidence/AMI-REAL-DUPLEX-RANK32-TEMPCAL-HELDOUT-WAVE-20270102.json](evidence/AMI-REAL-DUPLEX-RANK32-TEMPCAL-HELDOUT-WAVE-20270102.json). The source is [ami_duplex_real_head_rank32_tempcal_heldout.py](ami_duplex_real_head_rank32_tempcal_heldout.py). Training uses ES2008a, calibration uses IS1000a and evaluation uses the disjoint ES2008b meeting. The mean held-out accuracy is 0.797436, non-overlap accuracy is 0.773333 and selective accuracy is 0.881957 at 0.310000 coverage. Mean head p95 is 0.124051 ms and each checkpoint is 212,169 bytes. This is a diagnostic latency/footprint comparison, not an active candidate, because accuracy and coverage remain below the 192-unit baseline. Outputs remain query/none-only, overlap-abstaining and execution-free.


## AMI rank-16 temperature-calibrated held-out diagnostic (2027-01-02)

The compact rank-16 AMI fusion wave is summarized in [evidence/AMI-REAL-DUPLEX-RANK16-TEMPCAL-HELDOUT-WAVE-20270102.md](evidence/AMI-REAL-DUPLEX-RANK16-TEMPCAL-HELDOUT-WAVE-20270102.md) and [evidence/AMI-REAL-DUPLEX-RANK16-TEMPCAL-HELDOUT-WAVE-20270102.json](evidence/AMI-REAL-DUPLEX-RANK16-TEMPCAL-HELDOUT-WAVE-20270102.json). The source is [ami_duplex_real_head_rank16_tempcal_heldout.py](ami_duplex_real_head_rank16_tempcal_heldout.py). Training uses ES2008a, calibration uses IS1000a and evaluation uses disjoint ES2008b. Mean held-out accuracy is 0.774359, non-overlap accuracy is 0.743333 and selective accuracy is 0.881944 at 0.316667 coverage. Mean head p95 is 0.107726 ms and each checkpoint is 113,673 bytes. This lower-bound footprint/latency point is diagnostic only because quality regresses materially versus rank32 and the 192-unit baseline. Outputs remain query/none-only, overlap-abstaining and execution-free.



## AMI rank-32 int8 weight-only held-out diagnostic (2027-01-02)

The per-channel int8 weight-only AMI fusion wave is summarized in [evidence/AMI-REAL-DUPLEX-RANK32-INT8-TEMPCAL-HELDOUT-WAVE-20270102.md](evidence/AMI-REAL-DUPLEX-RANK32-INT8-TEMPCAL-HELDOUT-WAVE-20270102.md) and [evidence/AMI-REAL-DUPLEX-RANK32-INT8-TEMPCAL-HELDOUT-WAVE-20270102.json](evidence/AMI-REAL-DUPLEX-RANK32-INT8-TEMPCAL-HELDOUT-WAVE-20270102.json). The source is [ami_duplex_real_head_rank32_int8_tempcal_heldout.py](ami_duplex_real_head_rank32_int8_tempcal_heldout.py). Held-out quality matches floating rank32 (mean accuracy 0.797436, macro-F1 0.769840 and non-overlap accuracy 0.773333). Checkpoint size falls 69.3% to 65,151 bytes, while the reference dequantizing QuantLinear path raises mean head p95 to 0.171599 ms from 0.124051 ms. This is a memory-only diagnostic and is not a latency candidate. Outputs remain query/none-only, overlap-abstaining and execution-free.



## AMI rank-32 int8 eager-dequant held-out diagnostic (2027-01-02)

The eager-dequant int8 AMI fusion wave is summarized in [evidence/AMI-REAL-DUPLEX-RANK32-INT8-EAGER-TEMPCAL-HELDOUT-WAVE-20270102.md](evidence/AMI-REAL-DUPLEX-RANK32-INT8-EAGER-TEMPCAL-HELDOUT-WAVE-20270102.md) and [evidence/AMI-REAL-DUPLEX-RANK32-INT8-EAGER-TEMPCAL-HELDOUT-WAVE-20270102.json](evidence/AMI-REAL-DUPLEX-RANK32-INT8-EAGER-TEMPCAL-HELDOUT-WAVE-20270102.json). The source is [ami_duplex_real_head_rank32_int8_eager_tempcal_heldout.py](ami_duplex_real_head_rank32_int8_eager_tempcal_heldout.py). Held-out quality matches floating rank32 (mean accuracy 0.797436, macro-F1 0.769840 and non-overlap accuracy 0.773333). Compressed checkpoint size falls 69.4% to 64,959 bytes, while eager dequantization raises mean head p95 only 7.1% to 0.132894 ms. Runtime memory remains fp32, so this is a storage/latency diagnostic and not a quality or runtime-memory candidate. Outputs remain query/none-only, overlap-abstaining and execution-free.



## AMI rank-32 packed int8 torch._int_mm held-out diagnostic (2027-01-02)

The true packed int8 AMI fusion wave is summarized in [evidence/AMI-REAL-DUPLEX-RANK32-INT8-PACKED-TEMPCAL-HELDOUT-WAVE-20270102.md](evidence/AMI-REAL-DUPLEX-RANK32-INT8-PACKED-TEMPCAL-HELDOUT-WAVE-20270102.md) and [evidence/AMI-REAL-DUPLEX-RANK32-INT8-PACKED-TEMPCAL-HELDOUT-WAVE-20270102.json](evidence/AMI-REAL-DUPLEX-RANK32-INT8-PACKED-TEMPCAL-HELDOUT-WAVE-20270102.json). The source is [ami_duplex_real_head_rank32_int8_packed_tempcal_heldout.py](ami_duplex_real_head_rank32_int8_packed_tempcal_heldout.py). Both servers used 	orch._int_mm; singleton inputs are padded to M=17. Mean held-out accuracy is 0.787179 and non-overlap accuracy is 0.763333, slightly below floating rank32. Mean head p95 is 0.527244 ms, 325% above floating rank32, while compressed checkpoint size falls 69.3% to 65,151 bytes. This is a backend diagnostic and is not an active candidate. Outputs remain query/none-only, overlap-abstaining and execution-free.



## AMI rank-32 static BF16 held-out diagnostic (2027-01-02)

The static BF16 AMI fusion wave is summarized in [evidence/AMI-REAL-DUPLEX-RANK32-BF16-STATIC-TEMPCAL-HELDOUT-WAVE-20270102.md](evidence/AMI-REAL-DUPLEX-RANK32-BF16-STATIC-TEMPCAL-HELDOUT-WAVE-20270102.md) and [evidence/AMI-REAL-DUPLEX-RANK32-BF16-STATIC-TEMPCAL-HELDOUT-WAVE-20270102.json](evidence/AMI-REAL-DUPLEX-RANK32-BF16-STATIC-TEMPCAL-HELDOUT-WAVE-20270102.json). The source is [ami_duplex_real_head_rank32_bf16_static_tempcal_heldout.py](ami_duplex_real_head_rank32_bf16_static_tempcal_heldout.py). Both GPUHub runs use static BF16 weights for the two Linear layers, avoid `torch._int_mm` and avoid singleton row padding. Mean held-out accuracy is 0.797436, macro-F1 is 0.769840 and non-overlap accuracy is 0.773333, matching floating rank32. Mean head p95 is 0.180420 ms, 45.4% above floating rank32, while each checkpoint is 113,545 bytes, 46.5% below floating rank32. This is a memory-oriented diagnostic and is not an active latency candidate. Outputs remain query/none-only, overlap-abstaining and execution-free.


## MOT17 detector-proposal alpha95t6 holdout

The detector-proposal validation is summarized in [evidence/MOT17-DETECTOR-PROPOSAL-MOTION-20270101.md](evidence/MOT17-DETECTOR-PROPOSAL-MOTION-20270101.md) and [evidence/mot17-detector-proposal-motion-20270101.json](evidence/mot17-detector-proposal-motion-20270101.json). On frames 401-600, alpha95t6 improves ADE/FDE/p95 by 0.063666/0.087835/0.004547 px on 2,020 proposal-conditioned windows. Detector proposal recall is 35.34%, 4,478 histories defer, and per-frame proposal association is matched to GT for this advisory comparison. It remains an advisory candidate and is not a default Trigger policy.

## MOT17 detector-only association negative control

The detector-only association result is summarized in [evidence/MOT17-DETECTOR-ONLY-ASSOCIATION-20270101.md](evidence/MOT17-DETECTOR-ONLY-ASSOCIATION-20270101.md) and [evidence/mot17-detector-only-association-20270101.json](evidence/mot17-detector-only-association-20270101.json). A greedy proposal-only tracker yields 1,376 windows with 75.65% mean identity consistency. Alpha95t6 leaves p95 FDE unchanged and only slightly improves ADE/FDE, so this is retained as a negative control and is not a Trigger candidate. Outputs remain advisory-only with execution_authorized=false.


## AMI rank-32 coverage-constrained held-out diagnostic

The coverage-constrained AMI head is summarized in [../evidence/AMI-REAL-DUPLEX-RANK32-COVERAGE50-TEMPCAL-HELDOUT-WAVE-20270102.md](../evidence/AMI-REAL-DUPLEX-RANK32-COVERAGE50-TEMPCAL-HELDOUT-WAVE-20270102.md) and [../evidence/AMI-REAL-DUPLEX-RANK32-COVERAGE50-TEMPCAL-HELDOUT-WAVE-20270102.json](../evidence/AMI-REAL-DUPLEX-RANK32-COVERAGE50-TEMPCAL-HELDOUT-WAVE-20270102.json). Disjoint-meeting calibration raises mean non-overlap coverage from 0.31 to 0.683333 while preserving all-row accuracy 0.797436 and macro-F1 0.769840. Mean selective accuracy falls to 0.865441 and seed thresholds diverge to 0.87 and 0.71, so the pair remains diagnostic and is not the default active candidate. Outputs remain query/none-only, overlap-abstaining and execution-free.


## MOT17 detector-only association gate comparison

The tuned detector-only association gate is summarized in [evidence/MOT17-DETECTOR-ONLY-ASSOCIATION-GATE-20270101.md](evidence/MOT17-DETECTOR-ONLY-ASSOCIATION-GATE-20270101.md) and [evidence/mot17-detector-only-association-gate-20270101.json](evidence/mot17-detector-only-association-gate-20270101.json). Proposal-only history with a 60 px link distance and two missed frames raises mean identity consistency to 87.61% on 1,650 windows. Alpha95t6 improves mean ADE/FDE but leaves p95 unchanged. Track sets differ from the previous configuration, so this is an advisory comparison and is not a default Trigger policy.


## MOT17 detector-only association EMA candidate

The proposal-only association EMA candidate is summarized in [evidence/MOT17-DETECTOR-ONLY-ASSOCIATION-EMA-20270101.md](evidence/MOT17-DETECTOR-ONLY-ASSOCIATION-EMA-20270101.md) and [evidence/mot17-detector-only-association-ema-20270101.json](evidence/mot17-detector-only-association-ema-20270101.json). With the tuned 60 px association gate and always-on velocity EMA alpha=.5, 1,650 holdout windows improve ADE/FDE/p95 by 12.695597/17.102975/84.159883 px against constant velocity. The result is advisory-only, one-sequence and one temporal holdout, and it is not a default Trigger policy.


## Transcript-consistency augmentation advisory candidate

The fresh two-server SLUE-HVB transcript-consistency augmentation wave is summarized in [evidence/SLUE-HVB-ASR-CONSISTENCY-AUG4-WAVE-20270101.md](evidence/SLUE-HVB-ASR-CONSISTENCY-AUG4-WAVE-20270101.md) and [evidence/SLUE-HVB-ASR-CONSISTENCY-AUG4-WAVE-20270101.json](evidence/SLUE-HVB-ASR-CONSISTENCY-AUG4-WAVE-20270101.json). Its source is [hvb_asr_consistency_head.py](hvb_asr_consistency_head.py). Three bounded deletion, substitution, truncation and repetition variants are trained per row. The fresh seeds 171 and 172 reach mean clean accuracy 0.943750 and corrupted accuracy 0.925000, with clean selective accuracy 0.973088 at mean coverage 0.956186 and mean head p95 0.188317 ms. Both checkpoints are advisory-candidate artifacts only. They preserve query-or-none semantics, forced overlap abstention and execution_authorized=false.


### SLUE-HVB consistency variants=4 diagnostic

The [variants=4 consistency wave](evidence/SLUE-HVB-ASR-CONSISTENCY-V4-WAVE-20270101.md) tests four bounded transcript corruptions per row at a 0.75 threshold. Mean clean accuracy is 0.943750, corrupted accuracy is 0.914583 and head p95 is 0.254188 ms. It is retained as a diagnostic negative control because the three-variant seed wave has better corrupted robustness and latency.


## SLUE-HVB threshold-0.85 consistency candidate

The seed-191/192 threshold-0.85 transcript-consistency wave is summarized in [evidence/SLUE-HVB-ASR-CONSISTENCY-T085-WAVE-20270101.md](evidence/SLUE-HVB-ASR-CONSISTENCY-T085-WAVE-20270101.md). It reaches mean clean accuracy 0.950000 and head p95 0.179074 ms. Corrupted accuracy is 0.922917 and clean selective coverage is 0.899485, so it remains an advisory candidate with explicit robustness and coverage caveats. Outputs stay query/none-only, overlap-abstaining and execution-free.



## Speech Commands compact96 head

The new speaker-disjoint Speech Commands compact96 wave is documented in [evidence/SPEECH-COMMANDS-COMPACT96-WAVE-20270101.md](evidence/SPEECH-COMMANDS-COMPACT96-WAVE-20270101.md). It trades 0.57 percentage points of mean accuracy for a 61.8% checkpoint reduction and a 10.4% lower head p95 than the 256-unit Whisper-small head. It remains advisory with source-label and frozen-encoder limitations.



## Hidden64 weighted partial-revision head

The public evidence [SLUE-HVB-PARTIAL-REVISION-HIDDEN64-WEIGHTED-WAVE-20270101](evidence/SLUE-HVB-PARTIAL-REVISION-HIDDEN64-WEIGHTED-WAVE-20270101.md) adds a 64-unit weighted-final head. Mean final accuracy is 0.918750, mean head p95 is 0.153554 ms and each checkpoint is 409,737 bytes. It remains advisory because this is an offline prefix approximation with query/none labels and no device replay.




## MINDs14 Whisper-small hidden-128 retry wave

The independent seeds-301/302 retry is documented in [evidence/MINDS14-WHISPER-SMALL-HIDDEN128-RETRY-WAVE-20270101.md](evidence/MINDS14-WHISPER-SMALL-HIDDEN128-RETRY-WAVE-20270101.md) and [evidence/minds14-whisper-small-hidden128-retry-wave-20270101.json](evidence/minds14-whisper-small-hidden128-retry-wave-20270101.json). It remains an advisory candidate because the benchmark uses generic labels and mean head latency is slightly above the 256-unit comparison.

## MINDs14 Whisper-small hidden-96 diagnostic wave

The hidden-96 lower-bound comparison is summarized in [evidence/MINDS14-WHISPER-SMALL-HIDDEN96-WAVE-20270101.md](evidence/MINDS14-WHISPER-SMALL-HIDDEN96-WAVE-20270101.md) and [evidence/minds14-whisper-small-hidden96-wave-20270101.json](evidence/minds14-whisper-small-hidden96-wave-20270101.json). It reduces the fusion head to 96 units and a 610,761-byte checkpoint, but quality and head p95 regress against hidden-128. The checkpoints are retained as diagnostic Harness footprint controls and are not a production default.

## MINDs14 Whisper-small low-rank rank-64 fusion wave

The rank-64 factorized hidden-128 head is summarized in [evidence/MINDS14-WHISPER-SMALL-LOWRANK-R64-WAVE-20270101.md](evidence/MINDS14-WHISPER-SMALL-LOWRANK-R64-WAVE-20270101.md) and [evidence/minds14-whisper-small-lowrank-r64-wave-20270101.json](evidence/minds14-whisper-small-lowrank-r64-wave-20270101.json). It reduces the trainable head by 44.695% and stores 449,156-byte checkpoints while keeping mean accuracy at 0.925743 and macro-F1 at 0.924742. Head p95 rises to 0.227020 ms, so this is an advisory Pareto candidate for footprint studies with an explicit latency caveat.

## MINDs14 Whisper-small low-rank rank-32 negative control

The rank-32 factorized hidden-128 lower-bound comparison is summarized in [evidence/MINDS14-WHISPER-SMALL-LOWRANK-R32-WAVE-20270101.md](evidence/MINDS14-WHISPER-SMALL-LOWRANK-R32-WAVE-20270101.md) and [evidence/minds14-whisper-small-lowrank-r32-wave-20270101.json](evidence/minds14-whisper-small-lowrank-r32-wave-20270101.json). It reduces the trainable head by 71.106% and stores 236,164-byte checkpoints, but mean accuracy falls to 0.905941 and macro-F1 to 0.873059. These files are retained as a negative-control diagnostic and are not a production default.


## SLUE-HVB consistency reseed negative control

The seeds-201/202 four-variant consistency reseed is documented in [evidence/SLUE-HVB-ASR-CONSISTENCY-RESEED-NEGATIVE-20270101.md](evidence/SLUE-HVB-ASR-CONSISTENCY-RESEED-NEGATIVE-20270101.md). It regresses the aug4 candidate and remains diagnostic only.


## SLUE-HVB Whisper-small robust-small reseed

The seeds-401/402 robust-small wave is documented in [evidence/HVB-ASR-ROBUST-SMALL-RESEED2-WAVE-20270101.md](evidence/HVB-ASR-ROBUST-SMALL-RESEED2-WAVE-20270101.md). It improves the prior robust-small comparison while preserving query/none, overlap abstention and execution-free Trigger replay.


## SLUE-HVB Whisper-small robust-small hidden-128 wave

The independent seeds-501/502 hidden-128 robust-small wave is documented in [evidence/HVB-ASR-ROBUST-SMALL-HIDDEN128-WAVE-20270101.md](evidence/HVB-ASR-ROBUST-SMALL-HIDDEN128-WAVE-20270101.md) and [evidence/hvb-asr-robust-small-hidden128-wave-20270101.json](evidence/hvb-asr-robust-small-hidden128-wave-20270101.json). Relative to the 192-unit reseed2 head, it keeps mean all-row and non-overlap accuracy at 0.950000 and 0.969072, lowers mean head p95 from 0.168180 to 0.153156 ms and shrinks each checkpoint from 1,197,065 to 803,145 bytes. Selective accuracy changes from 0.978780 to 0.978610. Both checkpoints remain advisory-candidate artifacts with query/none outputs, overlap abstention and `execution_authorized=false` / `effect_invoked=false`.


## MOT17 target-presence wide reseed

The independent seeds-351/352 target-presence wide reseed is documented in [evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED2-20270102.md](evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED2-20270102.md) and [evidence/mot17-target-presence-wide-reseed2-20270102.json](evidence/mot17-target-presence-wide-reseed2-20270102.json). Mean accuracy is 0.960876, F1 is 0.940722 and AUROC is 0.992110, improving the prior wide seeds331/332 by 0.003865, 0.005576 and 0.001361 respectively. Mean head p95 rises by 0.014771 ms to 0.279043 ms. The pair is an advisory-candidate accuracy/latency comparison under the oracle-box crop condition. Trigger replay remains effect-free.

## MINDs14 Whisper-small low-rank rank-64 weight-only int8 wave

The packed int8 export is summarized in [evidence/MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.md](evidence/MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.md) and [evidence/MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.json](evidence/MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.json). The source and runner are [minds14_fusion_head_lowrank_int8.py](minds14_fusion_head_lowrank_int8.py) and [run_minds14_lowrank_int8_wave.py](run_minds14_lowrank_int8_wave.py). Seeds 701/702 use frozen Whisper-small and multilingual DistilBERT encoders with a hidden-128, rank-64 head. Per-tensor symmetric int8 packing with explicit float32 scales reduces each checkpoint from 449,618 to 124,917 bytes, a 72.22% byte reduction, while retaining a 44.695% trainable-parameter reduction versus the dense reference. The observed mean quantized accuracy is 0.900990 and macro-F1 is 0.899269, with mean head-only p95 0.196223 ms. Quantized values are higher than the corresponding float retraining observations on this split, so this is an advisory footprint candidate with a diagnostic caveat rather than a general quantization-improvement claim. Outputs remain query/none-compatible, overlap-abstaining and execution-free.

## MOT17 visual-motion residual wide-v3 diagnostic

The independent seeds-301/302 visual residual wave is documented in [evidence/MOT17-VISUAL-MOTION-RESIDUAL-WIDE-V3-20270102.md](evidence/MOT17-VISUAL-MOTION-RESIDUAL-WIDE-V3-20270102.md) and [evidence/mot17-visual-motion-residual-wide-v3-20270102.json](evidence/mot17-visual-motion-residual-wide-v3-20270102.json). Mean ADE/FDE/p95 FDE are 1.952824/3.163167/10.899055 px versus constant velocity 1.498015/2.506389/9.302923 px. Both checkpoints are `negative-control` diagnostic artifacts, since the residual model remains worse than constant velocity.

## MOT17 optical-flow reseed2 diagnostic

The independent seeds-321/322 optical-flow wave is documented in [evidence/MOT17-OPTICAL-FLOW-RESEED2-20270102.md](evidence/MOT17-OPTICAL-FLOW-RESEED2-20270102.md) and [evidence/mot17-optical-flow-reseed2-20270102.json](evidence/mot17-optical-flow-reseed2-20270102.json). Mean calibrated-flow ADE/FDE/p95 FDE are 3.405669/5.317777/18.061096 px versus constant velocity 1.288644/2.128255/7.566373 px. Both checkpoints are `negative-control` diagnostic artifacts with strict effect-free replay.

## MOT17 velocity-smoothing alpha95t6 reseed

The independent seeds-241/242 alpha95t6 wave is documented in [evidence/MOT17-VELOCITY-SMOOTHING-ALPHA95T6-RESEED2-20270102.md](evidence/MOT17-VELOCITY-SMOOTHING-ALPHA95T6-RESEED2-20270102.md) and [evidence/mot17-velocity-smoothing-alpha95t6-reseed2-20270102.json](evidence/mot17-velocity-smoothing-alpha95t6-reseed2-20270102.json). Mean selected-gate ADE/FDE/p95 FDE are 1.285090/2.166622/8.608007 px versus constant velocity 1.313616/2.216224/8.617182 px. Both 1,383-byte checkpoints are `pareto-advisory-candidate` artifacts with annotation-only, oracle-track and effect-free limitations.


## MOT17 target-motion confidence gate reseed3 diagnostic

The independent seeds-261/262 confidence-gate wave is documented in [evidence/MOT17-TARGET-MOTION-CONFIDENCE-GATE-RESEED3-20270102.md](evidence/MOT17-TARGET-MOTION-CONFIDENCE-GATE-RESEED3-20270102.md) and [evidence/mot17-target-motion-confidence-gate-reseed3-20270102.json](evidence/mot17-target-motion-confidence-gate-reseed3-20270102.json). The learned residual remains worse than constant velocity. At threshold >=0.50 the gate has zero model fraction and defers entirely to constant velocity, while thresholds 0.30 and 0.40 remain worse on aggregate. Both 175,677-byte checkpoints are `diagnostic-negative-control` artifacts. `target_presence_probe` is advisory-only and replay remains effect-free.


## MOT17 target-presence wide reseed3 advisory candidate

The independent seeds-361/362 target-presence wide wave is documented in [evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED3-20270102.md](evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED3-20270102.md) and [evidence/mot17-target-presence-wide-reseed3-20270102.json](evidence/mot17-target-presence-wide-reseed3-20270102.json). Mean focal accuracy is 0.963090, F1 0.944871 and AUROC 0.993796, with head-only p95 0.266479 ms. Relative to reseed2 seeds351/352, quality rises slightly and latency falls. The pair remains an oracle-box, effect-free advisory candidate.


## MOT17 target-presence wide reseed4 diagnostic

The independent seeds-371/372 wave is documented in [evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED4-20270102.md](evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED4-20270102.md) and [evidence/mot17-target-presence-wide-reseed4-20270102.json](evidence/mot17-target-presence-wide-reseed4-20270102.json). Mean focal accuracy is 0.952732, F1 0.927093 and AUROC 0.989228, with head-only p95 0.272687 ms. Seed variance is large and both means regress reseed3, so both 123,321-byte checkpoints are `diagnostic-negative-control` artifacts.


## MOT17 geometry-motion reseed3 diagnostic

The independent seeds-381/382 geometry-motion wave is documented in [evidence/MOT17-GEOMETRY-MOTION-RESEED3-20270102.md](evidence/MOT17-GEOMETRY-MOTION-RESEED3-20270102.md) and [evidence/mot17-geometry-motion-reseed3-20270102.json](evidence/mot17-geometry-motion-reseed3-20270102.json). Mean ADE/FDE/p95 FDE are 38.078167/39.089746/116.442818 px versus constant velocity 1.498015/2.506389/9.302923 px. Both 55,551-byte checkpoints are `diagnostic-negative-control` artifacts because quality regresses sharply despite sub-millisecond head latency. Oracle-box and effect-free limitations remain explicit.

## SLUE-HVB Whisper-small robust-small hidden-128 temperature-calibration negative control

The independent seeds-601/602 temperature-calibrated retry is documented in [evidence/SLUE-HVB-ASR-ROBUST-SMALL-HIDDEN128-TEMPCAL-RETRY2-EVIDENCE-20270102.md](evidence/SLUE-HVB-ASR-ROBUST-SMALL-HIDDEN128-TEMPCAL-RETRY2-EVIDENCE-20270102.md) and [evidence/SLUE-HVB-ASR-ROBUST-SMALL-HIDDEN128-TEMPCAL-RETRY2-EVIDENCE-20270102.json](evidence/SLUE-HVB-ASR-ROBUST-SMALL-HIDDEN128-TEMPCAL-RETRY2-EVIDENCE-20270102.json). A train-only scalar temperature of 0.5 lowers mean all-row accuracy from 0.950000 to 0.937500 and macro-F1 from 0.949986 to 0.937469 versus the hidden-128 candidate, while increasing selective coverage from 0.963918 to 0.979381 and lowering head p95 from 0.153156 to 0.093165 ms. Both 803,145-byte checkpoints are retained as `negative-control` diagnostics. Query/none outputs, overlap abstention, partial defer and effect-free execution remain explicit.


## SLUE-HVB calibrated-small retry3 seeds 213/214

The calibrated Whisper-small plus multilingual DistilBERT wave is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-SMALL-RETRY3-SEEDS213-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-SMALL-RETRY3-SEEDS213-20270102.md) and [evidence/slue-hvb-asr-calibrated-small-retry3-seeds213-20270102.json](evidence/slue-hvb-asr-calibrated-small-retry3-seeds213-20270102.json). Mean accuracy/F1 are 0.954167/0.954160, selective accuracy 0.983691 at 0.948454 coverage and head-only p95 0.165804 ms. It is an advisory quality/latency/footprint candidate with per-seed threshold divergence, overlap abstention and effect-free Trigger contract.


## SLUE-HVB calibrated-small reseed4 seeds 215/216 diagnostic

The reseed4 wave is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-SMALL-RESEED4-SEEDS215-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-SMALL-RESEED4-SEEDS215-20270102.md) and [evidence/slue-hvb-asr-calibrated-small-reseed4-seeds215-20270102.json](evidence/slue-hvb-asr-calibrated-small-reseed4-seeds215-20270102.json). Mean accuracy/F1 regress to 0.943750/0.943744 versus retry3 0.954167/0.954160, with p95 0.203151 ms. Both 1,197,129-byte checkpoints are diagnostic-negative-control artifacts with the same effect-free refusal contract.



## SLUE-HVB calibrated query-weight 1.0 seeds 217/218 diagnostic

The query-weight 1.0 wave is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-QUERYWEIGHT1-SEEDS217-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-QUERYWEIGHT1-SEEDS217-20270102.md) and [evidence/slue-hvb-asr-calibrated-queryweight1-seeds217-20270102.json](evidence/slue-hvb-asr-calibrated-queryweight1-seeds217-20270102.json). Mean accuracy/F1 are 0.937500/0.937495 with selective accuracy 0.981266 at 0.961340 coverage and p95 0.173696 ms. The pair is diagnostic-negative-control because quality regresses versus query-weight 1.25 retry3.



## SLUE-HVB calibrated query-weight 1.5 seeds 219/220 diagnostic

The query-weight 1.5 wave is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-QUERYWEIGHT15-SEEDS219-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-QUERYWEIGHT15-SEEDS219-20270102.md) and [evidence/slue-hvb-asr-calibrated-queryweight15-seeds219-20270102.json](evidence/slue-hvb-asr-calibrated-queryweight15-seeds219-20270102.json). Mean accuracy/F1 are 0.943750/0.943744 with selective accuracy 0.986336 at 0.940722 coverage and p95 0.183521 ms. Aggregate quality regresses versus retry3 query-weight 1.25, so both checkpoints are diagnostic-negative-control artifacts.


## SLUE-HVB consistency partial seeds 221/222 diagnostic

The partial-consistency wave is documented in [evidence/SLUE-HVB-ASR-CONSISTENCY-PARTIAL-SEEDS221-20270102.md](evidence/SLUE-HVB-ASR-CONSISTENCY-PARTIAL-SEEDS221-20270102.md) and [evidence/slue-hvb-asr-consistency-partial-seeds221-20270102.json](evidence/slue-hvb-asr-consistency-partial-seeds221-20270102.json). Frozen Whisper-tiny and multilingual DistilBERT heads score mean clean accuracy/F1 0.906250/0.906230 and corruption accuracy/F1 0.902083/0.901993, with clean/corrupt selective accuracy 0.936796/0.928046 and coverage 0.938144/0.932990. Mean head-only p95 is 0.250638 ms. Both 899,145-byte checkpoints are diagnostic-negative-control artifacts because quality trails calibrated-small candidates. Query/none, partial defer, overlap abstention, refusal statuses and effect-free execution remain explicit.


## SLUE-HVB calibrated-small transcript-consistency seeds 227/228 diagnostic

The calibrated-small consistency augmentation is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-SEEDS227-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-SEEDS227-20270102.md) and [evidence/slue-hvb-asr-calibrated-consistency-seeds227-20270102.json](evidence/slue-hvb-asr-calibrated-consistency-seeds227-20270102.json). Frozen Whisper-small and multilingual DistilBERT encoders feed a 192-unit query/none head trained with three bounded synthetic transcript corruptions per row and query weight 1.25. Mean clean accuracy/F1 are 0.952083/0.952078, while corrupt accuracy/F1 are 0.916667/0.916653. Clean selective accuracy/coverage are 0.975949/0.963918, corrupt selective accuracy/coverage are 0.946293/0.958763 and mean head-only p95 is 0.252416 ms. The pair is retained as a diagnostic tradeoff because corruption robustness regresses and latency is above the calibrated-small retry3 candidate. Query/none, partial defer, stale/cancelled/low-confidence/overlap abstention and effect-free execution remain explicit.


## SLUE-HVB calibrated-small transcript-consistency loss-weight 2.0 seeds 229/230 diagnostic

The corruption-loss weight 2.0 wave is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-WEIGHT2-SEEDS229-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-WEIGHT2-SEEDS229-20270102.md) and [evidence/slue-hvb-asr-calibrated-consistency-weight2-seeds229-20270102.json](evidence/slue-hvb-asr-calibrated-consistency-weight2-seeds229-20270102.json). The Whisper-small plus multilingual DistilBERT 192-unit query/none head uses three bounded synthetic corruptions per row, query weight 1.25 and corruption-loss weight 2.0. Mean clean accuracy/F1 are 0.941667/0.941618 and corrupt accuracy/F1 are 0.910417/0.910264. Clean selective accuracy/coverage are 0.970048/0.945876, corrupt selective accuracy/coverage are 0.946612/0.917526 and mean head-only p95 is 0.184069 ms. Quality regresses versus the weight-0.65 consistency wave, so both checkpoints are diagnostic-negative-control artifacts despite lower observed p95. Query/none, partial defer, stale/cancelled/low-confidence/overlap abstention and effect-free execution remain explicit.


## MOT17 detector-proposal calibration head seeds 421/422

The detector-proposal calibration wave is documented in [evidence/MOT17-PROPOSAL-CALIBRATION-20270102.md](evidence/MOT17-PROPOSAL-CALIBRATION-20270102.md) and [evidence/mot17-proposal-calibration-20270102.json](evidence/mot17-proposal-calibration-20270102.json). A 7-feature 7->16->8->1 MLP calibrator is trained on MOT17-02-FRCNN detector proposals from frames 1-300, with temperature and decision threshold selected only on frames 301-400 and evaluated on unseen frames 401-600. Mean holdout precision/recall/F1/AUROC are 0.944670/0.984855/0.964344/0.933947 with head-only p95 0.130731 ms, versus raw detector-confidence baseline 0.861744/0.977283/0.915884/0.605053 at threshold 0.19. Detector proposals cover 2245 of 6506 holdout GT boxes (frame_gt_recall 0.345066), which is a coverage ceiling independent of ranking. Both 3,977-byte checkpoints are advisory-candidate artifacts under the effect-free contract; these are true proposal-level metrics rather than oracle-box crop proxies, but only a same-sequence temporal holdout is measured. Cross-sequence transfer on MOT17-04/05/09/10-FRCNN is mixed (see evidence/MOT17-PROPOSAL-CALIBRATION-TRANSFER-20270102.md): F1 improves on 04/09 but regresses on 10 and fails under the 640x480 05 domain shift, so the advisory-candidate status remains limited to same-sequence reuse.


## SLUE-HVB calibrated-head ensemble evaluation (evaluation-only)

The evaluation-only calibrated-head ensemble wave is documented in [evidence/HVB-ASR-CALIBRATED-ENSEMBLE-20270102.md](evidence/HVB-ASR-CALIBRATED-ENSEMBLE-20270102.md) and [evidence/hvb-asr-calibrated-ensemble-20270102.json](evidence/hvb-asr-calibrated-ensemble-20270102.json). Fourteen published 192-unit query/none heads were evaluated on the 240-row SLUE-HVB validation slice under two corrupt seeds (701/702) with eval-mode, family-native batching; published single-head metrics had been produced without head.eval(), so observed clean accuracy differs by at most 2/240 rows (14/14 within tolerance). The predeclared top6 three-family mean (retry3 + consistency + weight2; average probabilities) reaches clean accuracy/F1 0.958333/0.958330 and corrupt accuracy 0.925000/0.933333 versus best single clean 0.954167 and best robust single (consistency_227) corruption 0.920833/0.933333, at 6x checkpoint bytes (7,182,774 B) and ~4x mean head-only p50 latency. Validation is reused and subset-selected diagnostics (including a 3-head diagnostic at clean 0.966667) are not deployable without fresh data. No new checkpoint is added; the manifest stays at 208 checkpoints / 109,968,064 bytes, advisory-only and effect-free.

## SLUE-HVB compact hidden-128 consistency seeds 231/232 diagnostic

The compact consistency wave is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-COMPACT-SEEDS231-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-COMPACT-SEEDS231-20270102.md) and [evidence/slue-hvb-asr-consistency-compact-seeds231-20270102.json](evidence/slue-hvb-asr-consistency-compact-seeds231-20270102.json). A 128-unit query/none head trained with three bounded synthetic transcript corruptions per row (query weight 1.25, consistency loss 0.65) with eval-mode evaluation reaches mean clean accuracy/F1 0.941667/0.941653 and corrupt accuracy/F1 0.910417/0.910365, clean selective accuracy/coverage 0.964981/0.956186, corrupt selective 0.939711/0.940722 and mean head-only p95 0.181170 ms. Checkpoints shrink 32.9% to 803,145 bytes versus the 192-unit consistency candidate but regress clean accuracy by 1.04 points, corrupt accuracy by 0.63 points and clean selective by 1.10 points; the prior hidden-128 robust-small wave has higher clean accuracy (0.950000), lower p95 (0.153156 ms) and the same bytes, so both checkpoints are diagnostic-negative-control artifacts. Evaluation uses head.eval() unlike earlier historical scripts. Query/none, partial defer, stale/cancelled/low-confidence/overlap abstention and effect-free execution remain explicit.

## MOT17 proposal-calibration cross-sequence transfer evaluation (diagnostic)

The evaluation-only cross-sequence transfer wave is documented in [evidence/MOT17-PROPOSAL-CALIBRATION-TRANSFER-20270102.md](evidence/MOT17-PROPOSAL-CALIBRATION-TRANSFER-20270102.md) and [evidence/mot17-proposal-calibration-transfer-20270102.json](evidence/mot17-proposal-calibration-transfer-20270102.json). Existing seeds 421/422 heads were applied unchanged to MOT17-04/05/09/10-FRCNN proposals with 02-selected temperature/thresholds and fixed 1920x1080 normalization. Head vs raw-confidence F1/AUROC: 04 0.9711/0.8957 vs 0.9610/0.4688; 05 (640x480 domain shift) 0.8859/0.5243 vs 0.9723/0.9437; 09 0.9960/0.5345 vs 0.9900/0.9668 (near-random head AUROC with only 24 negatives); 10 0.8737/0.7769 vs 0.8968/0.7895. Same-resolution pooled F1/AUROC 0.9522/0.8697 vs 0.9492/0.6460 but macro F1 0.9469 vs 0.9493; all-sequence pooled F1 0.9467 vs 0.9512. Transfer is partial and sequence-dependent; no new checkpoint or manifest entry is added and advisory-candidate labels require explicit cross-sequence caution.


## SLUE-HVB top6-ensemble distillation to a single head seeds 233/234 diagnostic

The ensemble distillation wave is documented in [evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-SEEDS233-20270102.md](evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-SEEDS233-20270102.md) and [evidence/slue-hvb-asr-ensemble-distill-seeds233-20270102.json](evidence/slue-hvb-asr-ensemble-distill-seeds233-20270102.json). A single 192-unit query/none student head (clean/corrupt CE plus KL distillation to the predeclared top6 teacher and clean-corrupt consistency KL, seeds 233/234) reaches mean clean accuracy/F1 0.954167/0.954160 and corrupt 0.916667/0.916574, clean selective .70 0.978835 at 0.974227 coverage, corrupt selective .70 0.947514 at 0.932990 coverage, mean head-only p95 0.176589 ms and 1,196,937 bytes each. Seed 233 closely approaches the top6 teacher (clean 0.954167 vs 0.958333; corrupt 0.920833 vs 0.925000) and exceeds best-clean-tied single consistency_228 on corrupt accuracy (0.920833 vs 0.916667); seed 234 is a corrupt negative control (0.912500 vs teacher 0.933333). Measured student p95 is above the same-run single teacher p95, so no latency improvement is claimed. The mixed cross-seed result is retained as diagnostic, not promoted to a stable candidate; controlled latency re-measurement and more seeds are required. Query/none, partial defer, stale/cancelled/low-confidence/overlap abstention and effect-free execution remain explicit.


## SLUE-HVB top6-ensemble distillation seeds 235/236 and controlled latency re-measurement (diagnostic)

The follow-up distillation wave is documented in [evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-SEEDS235-20270102.md](evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-SEEDS235-20270102.md) and [evidence/slue-hvb-asr-ensemble-distill-seeds235-20270102.json](evidence/slue-hvb-asr-ensemble-distill-seeds235-20270102.json). Two further single 192-unit students (seeds 235/236) trained with the same fixed configuration reach seed235 clean .958333/.958322 (matching teacher top6 clean) and corrupt .920833/.920766 (1/240 row below teacher .925), and seed236 clean .954167/.954160 and corrupt .920833/.920799 (3/240 rows below teacher .933333). Four-seed (233-236) mean clean .955208 vs teacher .958333 and corrupt .918750 vs .929167; the post-hoc stability rule classifies the wave mixed_diagnostic (clean stable, corrupt not within gap limit). A controlled interleaved latency benchmark (5 shuffled rounds x 200 batch=1 head-only forwards per object, one process per GPU, CUDA sync) shows all four students and same-architecture single teacher heads approximately equal within round noise (median-round p95 .0630-.0789 ms vs .0681-.0797 ms), while the six-head teacher takes ~5.3-6x longer (.378-.464 ms p95); the earlier single-shot student p95 gap (.172/.181 ms) was a measurement-order/GPU-state artifact. Both new 1,196,937-byte checkpoints are diagnostic; no end-to-end latency or fresh-data generalization is claimed.


## MOT17 proposal-calibration multi-sequence training and normalization comparison

The multi-sequence calibration wave is documented in [evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQUENCE-20270102.md](evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQUENCE-20270102.md) and [evidence/mot17-proposal-calibration-multisequence-20270102.json](evidence/mot17-proposal-calibration-multisequence-20270102.json). Calibrators are trained on MOT17-02/04/09/10 train+calib splits with MOT17-05 (640x480) completely unseen, comparing native per-sequence resolution normalization with the original fixed 1920x1080 constants (seeds 431/432). Multi-sequence training repairs ranking generalization: AUROC improves over the quoted 02-only transfer on all four previously evaluated sequences, and unseen 05 F1 rises from .8859 to .9711 (native) / .9731 (fixed1920), with head AUROC .8286 / .8590. However seed431-fixed1920 is the only advisory-candidate (05 F1/AUROC .9753/.8809; 10 F1 .8480); seed431-native and both seed432 variants are diagnostic because seed432 is unstable on 10 (F1 .7239; seed mean .7859 vs raw .8770), native normalization gives no gain over fixed1920 (identical on 1920x1080 sequences; fixed slightly better on 05), and thresholded F1 remains sequence-dependent. Calibration thresholds are selected on combined calib only; holdout frames untouched; advisory/effect-free only.


## MOT17 proposal-calibration multi-sequence capacity and macro-F1 threshold comparison

The multi-sequence capacity wave is documented in [evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-20270102.md](evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-20270102.md) and [evidence/mot17-proposal-calibration-multiseq2-20270102.json](evidence/mot17-proposal-calibration-multiseq2-20270102.json). On the same train/calib/holdout splits with MOT17-05 unseen, seeds 433/434 compare a small MLP (7->16->8->1) and a large MLP (7->64->32->1) under fixed 1920x1080 normalization; temperature is chosen on combined calib by NLL and head/raw thresholds by macro-F1 across four calib sequences. Large_macro fixes MOT17-10 holdout F1 (.9014 vs raw .8838; seed433 .8931, seed434 .9096, both above raw; previous wave .7859) and cuts 10 F1 cross-seed range from .1241 to .0165; all-sequence pooled F1 .9718 vs raw .9389 and previous .9531, seen AUROC .9699 vs raw .6131. Head thresholds barely change vs pooled rule (.20/.22 vs .21/.23; raw macro threshold is .62 vs old .23, so raw baseline metrics shift), while 05 AUROC (.8445) remains below raw .9437 and small_macro fails the stability gate. Only large_macro seeds 433/434 (14,873B) are advisory-candidate; small_macro seeds 433/434 (5,401B) are diagnostic. Advisory/effect-free only.


## SLUE-HVB top6-ensemble distillation with corruption variants=5 seeds 237/238 diagnostic

The variants=5 hypothesis wave is documented in [evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-V5-SEEDS237-20270102.md](evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-V5-SEEDS237-20270102.md) and [evidence/slue-hvb-asr-ensemble-distill-v5-seeds237-20270102.json](evidence/slue-hvb-asr-ensemble-distill-v5-seeds237-20270102.json). Increasing training corruption variants per row from 3 to 5 (same fixed architecture/hyperparameters, seeds 237/238) brings clean accuracy to teacher parity (mean .958333/.958322 vs teacher .958333/.958330; +.003125 over quoted 4-seed .955208) but does not shrink the corrupt gap: mean corrupt .916667/.916588 vs teacher .929167 (gap .0125 vs previous 4-seed gap .010417; both seeds 3/240 rows below teacher corrupt). Hypothesis is rejected for corruption robustness and classified mixed_diagnostic; both 1,196,937-byte checkpoints are diagnostic. Query/none, partial defer, stale/cancelled/low-confidence/overlap abstention and effect-free remain explicit.


## SLUE-HVB top6-ensemble distillation with wider single heads hidden 256/384 seeds 239/240 diagnostic

The wide-head capacity wave is documented in [evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-WIDE-SEEDS239-20270102.md](evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-WIDE-SEEDS239-20270102.md) and [evidence/slue-hvb-asr-ensemble-distill-wide-seeds239-20270102.json](evidence/slue-hvb-asr-ensemble-distill-wide-seeds239-20270102.json). Keeping variants=3 and all other hyperparameters fixed, hidden256 reaches mean clean accuracy .954167 and corrupt .918750 (teacher .929167; corrupt gap .010417; seed239 corrupt gap .0125 > .01), hidden384 reaches clean .952083 and corrupt .916667 (gaps .00625/.0125); both width hypotheses are mixed_diagnostic and neither is promoted. Widening the 192-unit student to 256/384 does not shrink the corrupt gap; quoted 192 four-seed remains clean .955208/corrupt .918750 at 1,196,937B versus 1,591,361B (256) and 2,379,329B (384). Both width checkpoints are diagnostic; no controlled latency or fresh-data claim. Query/none, partial defer, stale/cancelled/low-confidence/overlap abstention and effect-free remain explicit.


## MOT17 proposal-calibration large_macro seed replication seeds 435/436 (diagnostic; prior candidacy downgraded)

The seed-replication wave is documented in [evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQ3-20270102.md](evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQ3-20270102.md) and [evidence/mot17-proposal-calibration-multiseq3-20270102.json](evidence/mot17-proposal-calibration-multiseq3-20270102.json). On the identical multi-sequence splits, fixed 1920x1080 normalization and macro-F1 threshold rule, retraining only large_macro (MLP 7->64->32->1) with seeds 435/436 fails admission: seed435 MOT17-10 holdout F1 .8720 < raw .8838 (seed436 .8855 > raw), seeds435/436 10 mean .8787 < raw, and head threshold range .07 (0.18/0.25) > .05. The combined four-seed 433-436 gate is also diagnostic_only (only 3/4 seeds exceed raw at MOT17-10, threshold range .07). Four-seed means remain above raw F1 on all five sequences (10 mean .8901, 05 .9765) but 10 F1 range widens from .0165 to .0377, 10 AUROC ranges .8683-.9077 to .7925-.7938, and 05 AUROC .8471 remains below raw .9437. Consequently both new 14,873-byte checkpoints are diagnostic, and the earlier seeds433/434 large_macro checkpoints are downgraded from advisory-candidate to diagnostic in manifest.json; the prior two-seed evidence files remain as historical record. This is a negative seed-replication result: all four seeds are reported and no seed is selected. Advisory/effect-free only.


## MOT17 proposal-calibration target-domain adaptation with partial MOT17-05 frames (diagnostic)

The target-domain adaptation wave is documented in [evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-20270102.md](evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-20270102.md) and [evidence/mot17-proposal-calibration-adapt-20270102.json](evidence/mot17-proposal-calibration-adapt-20270102.json). Seen splits and the fixed1920 large_macro MLP (7->64->32->1) are unchanged, but MOT17-05 is no longer completely unseen: common 05 calib [351,500] and common holdout [501,837] (337 frames), with adapt150 training on 05 [1,150] and adapt350 on [1,350], using five-sequence macro-F1/NLL selection on merged calib. New raw baseline (threshold .62) on 05 [501,837] is F1 .9580 / AUROC .9400. On the same holdout, adapt150 reaches mean F1 .9776 / AUROC .7893 and adapt350 mean F1 .9771 / AUROC .8918; 350 vs 150 target train frames lifts 05 AUROC by +.1025 while 05 F1 is flat (-.0005), but 05 AUROC still trails raw .9400, seen MOT17-10 mean F1 falls .8939 -> .8806 (below raw .8838), and head threshold range widens from .01 to .08. Both variants are diagnostic (adapt150 fails only 05 AUROC >= raw; adapt350 fails 05 AUROC, seen MOT17-10 F1 and threshold range); all four 14,773-byte checkpoints are diagnostic. Old completely held-out all-837 05 values are quoted only with a frame-scope/protocol caveat and are not directly comparable; single fixed split, two seeds, no tracking claim; advisory/effect-free only.


## SLUE-HVB distilled-student seed-ensemble evaluation (evaluation-only, diagnostic)

The evaluation-only student-ensemble wave is documented in [evidence/SLUE-HVB-ASR-STUDENT-SEED-ENSEMBLE-EVAL-20270102.md](evidence/SLUE-HVB-ASR-STUDENT-SEED-ENSEMBLE-EVAL-20270102.md) and [evidence/slue-hvb-asr-distilled-student-ensemble-eval-20270102.json](evidence/slue-hvb-asr-distilled-student-ensemble-eval-20270102.json). Reusing existing 192-hidden distilled students seeds233-238 and calibrated teacher top6 on identical shared features (corrupt seeds 701/702), the predeclared 4-student probability-mean ensemble seeds233-236 (4,787,748 B, 0.667x teacher bytes) matches teacher top6 clean accuracy (.958333 vs .958333) and exceeds the four-student single mean .955208, but corrupt accuracy is .916667 on both runs versus quoted four-student mean .91875 and same-run teacher .925 (701)/.933333 (702); half-gap targets .921875/.926042 are not reached (gap closed -33.3%/-14.3%), so the hypothesis fails and the result is diagnostic. The exploratory 6-student ensemble (7,181,622 B) reaches corrupt .920833/.916667, also below teacher and only 1,152 B cheaper than teacher (7,182,774 B); no cost/robustness domination. All 17 reproduction checks per run are exact at 1e-9; no training, no new checkpoint, manifest unchanged; same 240-row validation set reused, synthetic corruptions, head-only latency; advisory/effect-free only.


## MOT17 proposal-calibration adapt350 with seen-replay weighting seeds 439/440 (diagnostic)

The adapt-replay wave is documented in [evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-REPLAY-20270102.md](evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-REPLAY-20270102.md) and [evidence/mot17-proposal-calibration-adapt-replay-20270102.json](evidence/mot17-proposal-calibration-adapt-replay-20270102.json). Keeping the adapt350 splits/fixed1920 large_macro/five-sequence macro-F1 and NLL protocol fixed (05 train [1,350], calib [351,500], holdout [501,837], seen splits unchanged), only seen-sequence per-example BCE weights change versus target weight 1.0. replay2 (seen 2.0) gives 05 holdout F1 .975408/AUROC .884406 (quoted adapt350 .977067/.891809; raw .957956/.939973) while narrowing threshold range .08 -> .03, but seen MOT17-10 mean F1 falls to .879660 < raw .883756; replay4 (seen 4.0) degrades to 05 .972234/.858522, seen10 .867936 and threshold range .10. Gate: replay2 fails (b) 05 AUROC >= raw and (c) seen10 F1 >= raw; replay4 also fails threshold range .10 > .05; both diagnostic_only and the predeclared forgetting-mitigation hypothesis is not supported. All four 15,977-byte checkpoints are diagnostic. The recomputed raw baseline exactly matches the adapt wave (threshold .62; 05 F1 .957956/AUROC .939973); 05 is no longer unseen and old all-837 values are not directly comparable; single split, two seeds, no tracking claim; advisory/effect-free only.


## SLUE-HVB top6-ensemble distillation with training-time feature augmentation seeds 241/242 (diagnostic)

The feature-augmentation hypothesis wave is documented in [evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-FEATURE-AUG-SEEDS241-20270102.md](evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-FEATURE-AUG-SEEDS241-20270102.md) and [evidence/slue-hvb-asr-ensemble-distill-feature-aug-seeds241-20270102.json](evidence/slue-hvb-asr-ensemble-distill-feature-aug-seeds241-20270102.json). Keeping the fixed 192-hidden top6-distilled single-head protocol (variants=3, all hyperparameters fixed) unchanged, adding training-only stochastic augmentation to the 1536-d fused feature input (disabled at evaluation) does not shrink the corrupt gap: feat_noise_005 (Gaussian noise std .05) reaches 2-seed mean clean/corrupt accuracy .950000/.910417 and feat_dropout_010 (elementwise inverted dropout p .10) reaches .943750/.914583, versus teacher same-run top6 .958333/.929167 and quoted four-seed 192 .955208/.918750. Corrupt gaps vs teacher are .018750 (noise; quoted .010417, widened .008333) and .014583 (dropout; widened .004167); both variants are mixed_diagnostic and candidate_variants=[]. All four checkpoints (1,197,565 B noise, 1,197,653 B dropout per seed) are diagnostic. Queue audit records an initial failed release followed by requeue and a successful rerun on the same terminal slots (first-attempt raw logs were overwritten; a duplicated remote cd task-id path was the operator-observed cause at the time); final runs returncode=0 with 885-byte non-fatal training stderr warnings (runner-level stderr log empty), tasks done, leases empty and remote scratch cleaned; same 240-row validation set reused, synthetic corruptions, correlated students, advisory/effect-free only.


## MOT17 proposal-calibration intermediate target-domain budget adapt250 seeds 443/444 (diagnostic)

The intermediate-budget wave is documented in [evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT250-20270102.md](evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT250-20270102.md) and [evidence/mot17-proposal-calibration-adapt250-20270102.json](evidence/mot17-proposal-calibration-adapt250-20270102.json). Under the same seen splits/fixed1920 large_macro/five-sequence macro-F1 and NLL protocol, adapt250 uses 05 train [1,250] (frames 251-350 unused) with shared 05 calib [351,500] and holdout [501,837], unweighted BCE, seeds 443/444. 05 holdout seed mean F1/AUROC are .977108/.821917 (head thresholds 0.18/0.24, range .06; temperatures 2.075/2.425) versus new raw .957956/.939973 and quoted adapt150 .977572/.789344 / adapt350 .977067/.891809: AUROC is +.032573 over adapt150 but -.069892 under adapt350, while F1 is essentially flat (-.000464/+.000041). Seen MOT17-10 mean F1 .876603 is below raw .883756. Gate fails (b) 05 AUROC>=raw, (c) seen10 F1>=raw and (e) threshold range .06>.05; adapt250 is diagnostic and the predeclared adapt250_pareto_bridge hypothesis is not supported (i passes, ii/iii fail). Both 14,773-byte checkpoints are diagnostic. The raw baseline matches the adapt wave (threshold .62); 05 is no longer unseen and old all-837 values are not directly comparable; single split, two seeds, no tracking claim; advisory/effect-free only.


## MOT17 proposal-calibration adapt150+adapt350 probability-ensemble evaluation (evaluation-only, diagnostic)

The evaluation-only ensemble wave is documented in [evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-20270102.md](evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-20270102.md) and [evidence/mot17-proposal-calibration-adapt-ensemble-eval-20270102.json](evidence/mot17-proposal-calibration-adapt-ensemble-eval-20270102.json). Four already-published adapt checkpoints (seeds437/438 x adapt150/adapt350, 14,773 B each) are combined by equal-weight mean probability using their stored temperatures; the primary ensemble4_mean_prob threshold .28 is selected on merged five-sequence calib by macro-F1. It reaches 05 holdout F1/AUROC .977472/.891467 versus raw .957956/.939973 and quoted adapt150 .977572/.789344 / adapt350 .977067/.891809, while restoring seen MOT17-10 F1 to .895361 (raw .883756; quoted adapt150 .893941, adapt350 .880561); other seen F1/AUROC are 02 .976578/.980179, 04 .998872/.999942, 09 .993576/.995213. Gate passes a/c/d/e and fails only b (05 AUROC < raw), so each ensemble object is diagnostic_only and no advisory-comparison candidate is claimed. Predeclared adapt_ensemble_pareto_bridge hypothesis passes ii-v but fails only i: 05 AUROC .891467 is 0.000342 below quoted adapt350 .8918087121, so its strict verdict is hypothesis_not_supported (no rule changed). Secondary ensemble2 per-seed thresholds .19/.17 (range .02) give seed-mean 05 F1/AUROC .978363/.884364 and seen10 .886822 (all also fail gate b; seed437 additionally c). No training, no new checkpoint, manifest unchanged; four single members reproduce the published aggregate exactly, two GPUHub hosts have identical deterministic outputs, queue cleaned. 05 is target-adapted (not unseen) and old all-837 values are not directly comparable; single split, two seeds, fixed temperatures, four-head inference cost; advisory/effect-free only.


## MOT17 proposal-calibration low-resolution raw+head probability fusion evaluation (evaluation-only, diagnostic)

The evaluation-only fusion wave is documented in [evidence/MOT17-PROPOSAL-CALIBRATION-LOWRES-FUSION-EVAL-20270102.md](evidence/MOT17-PROPOSAL-CALIBRATION-LOWRES-FUSION-EVAL-20270102.md) and [evidence/mot17-proposal-calibration-lowres-fusion-eval-20270102.json](evidence/mot17-proposal-calibration-lowres-fusion-eval-20270102.json). Using four existing published adapt checkpoints (seeds437/438 x adapt150/adapt350, 14,773 B each) and raw detector confidence, the 1920x1080 branch uses ensemble4 head probability p_H at fixed threshold .28, while 640x480 MOT17-05 uses the predeclared primary fusion s_w=0.5*p_H+0.5*raw_conf with threshold .23 selected only on 05 calib [351,500] (holdout [501,837] frozen). On 05 holdout the primary reaches F1 .975671/AUROC .928850 versus raw .957956/.939973 and p_H@.28 .977472/.891467: F1 exceeds raw but AUROC stays .011123 below raw. Descriptive w=.25/.75 give F1/AUROC .977336/.933442 and .977542/.921499, all below raw AUROC, so raw confidence remains the strongest AUROC scorer on 05. Seen branch metrics are identical to ensemble4; gate passes a,c,d,e and fails only b (05 AUROC<raw) -> diagnostic_only; lowres_raw_head_fusion_bridge fails only b -> hypothesis_not_supported. Members, raw baseline and ensemble4 reproduce prior values within 1e-12; two-host deterministic parity; queue rev1637 leases empty and remote cleaned. No training, no new checkpoint, no manifest change; 05 is target-adapted (not unseen), old all-837 values are not directly comparable; advisory/effect-free only.


## Speech Commands Whisper-small compact64/48 footprint wave (advisory-candidate)

The compact64/48 footprint wave is documented in [evidence/SPEECH-COMMANDS-COMPACT64-48-20270102.md](evidence/SPEECH-COMMANDS-COMPACT64-48-20270102.md) and [evidence/speech-commands-compact64-48-20270102.json](evidence/speech-commands-compact64-48-20270102.json). On the same speaker-disjoint ten-label Speech Commands data (3,089 train / 614 validation; hashes 9393ac11.../cf05afd5.../fe3315a7...; speaker overlap 0) and frozen Whisper-small encoder recipe as compact96, compact64 (hidden 64) and compact48 (hidden 48) seeds345/346 achieve mean accuracy/macro-F1 .9763844/.9764846 and .9755700/.9758659, both above compact96 (.9690554/.9697769) while reducing checkpoints from 308,361 B to 208,713 B (32.3%) and 158,857 B (48.5%). Training ran on the dragonrange RTX4060 fallback during a GPUHub SSH outage: its dragonrange head-only p95 mean (.19085/.19075 ms) exceeded the compact96 published GPUHub reference 1.05x threshold (.145018 ms), so the cross-hardware result was diagnostic and is disclosed. A predeclared hardware-matched latency remeasurement on the restored GPUHub a/b (RTX4090D; same-run compact96 baseline, post-training train mode, five interleaved rounds) measured compact96 mean .0953846 ms, compact64 .09043275 ms (ratio .9481; per-node .9428/.9533) and compact48 .0798112 ms (ratio .8367; per-node .8265/.8468), both passing the <=1.05x condition; both also clear the published compact96 reference (.6548x/.5779x). Two predeclared stages are disclosed: the original training-wave cross-hardware dragonrange p95 rule remained diagnostic, while final manifest status is based on the stage-2 hardware-matched rule predeclared before remeasurement plus training-wave accuracy/macro-F1/bytes (no retroactive rule change). Both variants are compact_footprint_advisory_candidate; four checkpoints are advisory-candidate in the manifest (bundle 244->248, 131,730,276->132,465,416 B). Accuracy/macro-F1 gate values come from training artifacts and are not exactly reproduced by GPUHub remeasurement; compact64 seed345 alone is 1.0979x same-run compact96 while the predeclared 2-seed mean .9481x passes. Head-only latency excludes encoder/streaming/end-to-end timing, uses post-training Dropout-active mode as primary, and source keyword labels remain separate from HyperReactor policy labels; cross-hardware dragonrange p95 failure remains a limitation; advisory/effect-free only.


## Speech Commands compact32/16 footprint extension wave (compact32 advisory-candidate, compact16 diagnostic)

The compact32/16 extension wave is documented in [evidence/SPEECH-COMMANDS-COMPACT32-16-20270102.md](evidence/SPEECH-COMMANDS-COMPACT32-16-20270102.md) and [evidence/speech-commands-compact32-16-20270102.json](evidence/speech-commands-compact32-16-20270102.json). On restored GPUHub a/b (RTX4090D; seeds347/348; same speaker-disjoint ten-label data hashes 9393ac11.../cf05afd5.../fe3315a7..., 3089 train/614 validation, speaker overlap 0, and frozen Whisper-small encoder/MLP recipe as compact96), compact32 reaches 2-seed mean accuracy/macro-F1 .9649837/.9652179 and head-only p95 .1178865 ms at 109,001 B; it passes all four predeclared conditions (accuracy >= .9640554, macro-F1 >= .9647769, p95 <= .145018125 ms, bytes < 308,361; margins +.000928/+.000441/+.027132 ms/-199,360 B) and is compact_footprint_advisory_candidate (checkpoint status advisory-candidate). compact16 reaches .9495114/.9494825 and .1256465 ms at 59,145 B; p95/bytes pass but accuracy/macro-F1 fail by -.014544/-.015294, so both compact16 checkpoints are diagnostic lower-bound only. compact32 accuracy/F1 margins are small; all seeds/nodes/rounds retained, no rule tuning or seed selection; manifest 248->252, 132,465,416->132,801,708 B. Head-only latency excludes encoder/streaming/end-to-end timing and uses the post-training Dropout-active primary protocol; frozen encoder; source keyword labels remain separate from HyperReactor policy labels; raw parquet/audio and Whisper base weights not published; advisory/effect-free only, not a production default.


## Speech Commands compact16/32/48/64 new-seed replication (diagnostic; prior compact32/48/64 candidacy downgraded)

The new-seed replication wave is documented in [evidence/SPEECH-COMMANDS-COMPACT-SEEDREP-20270103.md](evidence/SPEECH-COMMANDS-COMPACT-SEEDREP-20270103.md) and [evidence/speech-commands-compact-seedrep-20270103.json](evidence/speech-commands-compact-seedrep-20270103.json). New seeds349/350 were trained on GPUHub a/b on the same speaker-disjoint ten-label data and frozen Whisper-small recipe as compact96. The predeclared A+B replication rule requires BOTH new-seed 2-seed Layer A and combined four-seed Layer B to pass accuracy >= .9640554, macro-F1 >= .9647769, head-only p95 <= .145018125 ms and bytes < 308361. New Layer A means: compact32 .9731270/.9734856/0.1605285 ms; compact48 .9739414/.9741026/0.1579880 ms; compact64 .9747557/.9748853/0.1690605 ms; compact16 .9495114/.9490679/0.1523865 ms. All fail Layer A on primary single-round p95 (compact16 additionally accuracy/F1); compact32/48/64 pass combined four-seed Layer B (.9690554/.9693517/.1392075; .9747557/.9749843/.1188996; .9755700/.9756850/.1297466 ms) but compact16 fails Layer B accuracy/F1. No variant is seed_replication_passed. Per predeclared status_change_policy and lead decision, prior advisory-candidate checkpoints for compact32 (seeds347/348) and compact48/64 (seeds345/346) are downgraded to diagnostic in manifest.json alongside eight new diagnostic checkpoints; compact96 seeds181/182 reference remains advisory-candidate. Manifest 252->260, 132,801,708->133,873,140 B. Accuracy/F1 enter the predeclared checks: new-seed compact32/48/64 means pass and are slightly above the compact96 reference, but relative to the legacy seeds only compact32 is higher (compact48/64 are slightly lower); compact16 fails accuracy/F1. The five-round sensitivity means .1045-.1099 ms are descriptive only; no rule, seed, or round was changed. Head-only latency excludes encoder/streaming/end-to-end; frozen encoder; source labels remain separate from policy labels; raw parquet/audio and base weights not published; advisory/effect-free only.


## Speech Commands compact16/32/48/64 prospective multi-round latency wave (new seeds351/352 diagnostic)

The prospective multi-round latency wave is documented in [evidence/SPEECH-COMMANDS-COMPACT-MULTIROUND-20270103.md](evidence/SPEECH-COMMANDS-COMPACT-MULTIROUND-20270103.md) and [evidence/speech-commands-compact-multiround-20270103.json](evidence/speech-commands-compact-multiround-20270103.json). New unused seeds351/352 were trained on GPUHub a/b on the same speaker-disjoint ten-label data and frozen Whisper-small/MLP-head recipe as compact96. This is a new prospective protocol motivated by single-round p95 noise, not a retroactive change to the prior A+B replication rule: primary latency per seed is the mean of 5 retained post-training train-mode head-only p95 rounds (20 warmup + 200 timed calls each), variant latency is the equal-weight 2-seed mean, and compact96 seeds181/182 were remeasured in the same wave on gpuhub-a/b by the same protocol (reference .0752101 ms; 1.05x threshold .078970605 ms). Accuracy/macro-F1 thresholds remain .9640554/.9647769 and every new checkpoint must be <308361 B. New 2-seed means: compact32 .9682410/.9684200/.0930686 ms (1.2374x; acc/F1/bytes pass, latency FAIL); compact48 .9698697/.9702062/.0993308 ms (1.3207x; acc/F1/bytes pass, latency FAIL); compact64 .9739414/.9740000/.1197290 ms (1.5919x; acc/F1/bytes pass, latency FAIL); compact16 .9446254/.9444579/.0981529 ms (1.3050x; accuracy/F1 FAIL, latency FAIL, bytes pass). All four are multi_round_footprint_diagnostic and all eight new checkpoints are diagnostic. Round1 single-round p95 means (compact16/compact32/compact48/compact64) .1415760/.1440190/.1509800/.1401920 ms are descriptive only; all five rounds are retained. The compact96 reference was remeasured first after feature extraction and before new-variant training, whereas new variants were measured immediately after sequential training; round1 p95 was often higher than later rounds, so measurement-order/thermal/clock confounding is disclosed and no pure architecture-latency conclusion is asserted. Old seeds349/350 remain failed/diagnostic, the six prior compact32/48/64 checkpoints remain diagnostic, and compact96 seeds181/182 remain advisory-candidate; no prior status is revised. Manifest 260->268, 133,873,140->134,944,572 B. The first attempt (lease epoch 6) was interrupted during input/model upload before training; leases were released/fenced failed and partial scratch cleaned, then the successful background rerun (lease epoch 7) produced the published artifacts (details in evidence JSON attempt_history). Queue rev1772 leases empty/slots done/remote scratch absent; head-only latency, frozen encoder, source labels separated; raw parquet/audio and base weights not published; advisory/effect-free only.


## MINDs14 Whisper-small hidden96 weight-only int8 fusion wave (advisory-candidate, 2027-01-03)

The hidden96 weight-only int8 fusion wave is documented in [evidence/MINDS14-WHISPER-SMALL-HIDDEN96-INT8-WAVE-20270103.md](evidence/MINDS14-WHISPER-SMALL-HIDDEN96-INT8-WAVE-20270103.md) and [evidence/minds14-whisper-small-hidden96-int8-wave-20270103.json](evidence/minds14-whisper-small-hidden96-int8-wave-20270103.json). It uses PolyAI/minds14 zh-CN paired audio/transcription (502 rows, 401 train/101 dev, 14 generic banking intents unchanged and unmapped to policy labels), frozen Whisper-small + multilingual DistilBERT encoders and a hidden96 dense fusion head with weight-only per-tensor symmetric int8 weights (explicit float32 scales; 1-D parameters kept float32). Requested seeds801/802 were already referenced by prior MINDs14 compare/per-channel scripts, so audited unused adjacent seeds803/804 were used on GPUHub a/b with unchanged rule/recipe/data. Predeclared four-condition rule: 2-seed mean dequantized packed accuracy >= .920792 and macro-F1 >= .915226 (hidden96 float baseline), each packed checkpoint < 236,164 bytes (rank32 float size), and both checkpoints strict reload/dequantize/evaluate non-empty. Observed: seed803 packed .9207921/.9055265, seed804 .9306931/.9350292; 2-seed mean packed .9257426/.9202778 (float reference .9158416/.9098526), each packed checkpoint 164,991 bytes, packed p95 .093870/.114293 ms (mean .1040815 ms). All four conditions pass, so the wave is int8_footprint_advisory_candidate and both new checkpoints are advisory-candidate. Packed quality exceeding float on this 101-row split is an observation only, not a general quantization-improvement claim. Frontier context: hidden96 float 610,761 B/.920792/.915226 is improved by +.0049505 acc/+.0050515 F1 at 72.986% fewer bytes; R64 int8 124,917 B/.900990/.899269 is 40,074 B smaller with lower quality; R64 float 449,156 B and hidden128 retry 809,289 B tie mean accuracy .925743 with higher F1 .924742/.923183 whereas this candidate uses 63.3%/79.6% fewer bytes than those, so this is an advisory footprint/quality candidate, not a universal default. Latency is single-round head-only p95 after frozen encoders (train mode Dropout active), noisy and not a gate; excludes capture/feature extraction/encoder/streaming/device I/O. Trigger replay is effect-free (defer/suggestion/abstain; execution_authorized=false, effect_invoked=false; no real actions). Attempt1 was invalidated before publication (missing seed metadata, sensitivity-scan self-match) and archived privately; attempt2 regenerated all published outputs with no rule/seed/data/recipe/quantization changes. Existing checkpoints/statuses are untouched; manifest 268->270, 134,944,572->135,274,554 B (advisory-candidate 79->81, diagnostic 97 unchanged). Queue rev1790 leases empty/both slots done/remote scratch ABSENT/residual 0/stderr 0; raw parquet/audio and encoder weights not published; source labels remain separate from policy labels; advisory/effect-free only.


## MINDs14 Whisper-small rank48 weight-only int8 fusion wave (advisory-candidate, 2027-01-03)

The rank48 weight-only int8 wave is documented in [evidence/MINDS14-WHISPER-SMALL-LOWRANK48-INT8-WAVE-20270103.md](evidence/MINDS14-WHISPER-SMALL-LOWRANK48-INT8-WAVE-20270103.md) and [evidence/minds14-whisper-small-lowrank48-int8-wave-20270103.json](evidence/minds14-whisper-small-lowrank48-int8-wave-20270103.json). On MINDs14 zh-CN paired audio/transcription (502 rows, 401 train/101 dev, 14 generic banking intents unchanged and unmapped to policy labels), frozen Whisper-small + multilingual DistilBERT encoders and a hidden-128 rank-48 low-rank head (LayerNorm(1536)->Linear(1536,48,bias=False)->GELU->Linear(48,128)->GELU->Dropout(0.10)->Linear(128,14)) were trained with weight-only per-tensor symmetric int8 weights (explicit float32 scales; 1-D parameters kept float32). Audited unused seeds805/806 on GPUHub a/b used the same data/recipe/evaluation as R64 int8. Predeclared four conditions: 2-seed mean dequantized packed accuracy >= .900990099 and macro-F1 >= .899269009 (R64 int8 baseline), each packed checkpoint < 124,917 bytes, and both strict reload/dequantize/evaluate non-empty. Observed: seed805 packed .9009901/.8935536 (float .8712871/.8642709), seed806 packed .9108911/.9068173 (float .9207921/.9190695); 2-seed mean packed .9059406/.9001854 (float .8960396/.8916702), packed p95 .120977/.152402 ms (mean .1366895 ms), each packed checkpoint 98,485 bytes. All four pass, so the wave is rank48_int8_footprint_advisory_candidate and both new checkpoints are advisory-candidate. Versus R64 int8 (124,917 B/.900990/.899269): bytes -26,432 B (-21.16%), mean accuracy +.0049505, mean macro-F1 +.0009164 (small margin), descriptive mean p95 -.0595335 ms -> strictly improves that footprint point; versus hidden96 int8 (164,991 B/.9257426/.9202778): bytes -66,506 B (-40.31%) but accuracy -.0198020 and macro-F1 -.0200924; versus hidden96 float (610,761 B/.920792/.915226): bytes -83.88%, accuracy -.0148515, macro-F1 -.0150409. Packed mean above float on this 101-row split (seed805 packed>float, seed806 packed<float) is an observation only, not a general quantization-improvement claim. Latency is single-round head-only p95 after frozen encoders (train mode Dropout active), noisy and not a gate; excludes capture/feature extraction/encoder/streaming/device I/O. Trigger replay is effect-free (defer/suggestion/abstain; execution_authorized=false, effect_invoked=false; no real actions). Only two new checkpoints added; existing statuses unchanged; manifest 270->272, 135,274,554->135,471,524 B (advisory-candidate 81->83, diagnostic 97 unchanged). Queue rev1802 leases empty/both slots done/remote scratch ABSENT/residual 0/stderr 0; attempt1 clean/no retry. Final aggregate SHA cd9c6199...; post-run private artifact CRLF->LF normalization (probe_gpuhub.json and seed runner_result.json, raw hashes/SHA256SUMS updated; wave log retains pre-normalization SHA a77ba03c...) is fully disclosed in evidence; no metrics/checkpoints/thresholds changed. Raw parquet/audio and encoder weights not published; source labels remain separate from policy labels; advisory/effect-free only.
