# Motion and sound through a Trigger

For a short typed turn or a final transcript during another task, start with [local intent suggestions](intent/README.md). The motion and sound experiment below tests a separate audiovisual policy.

Use a moving marker to check that the decision path actually needs both inputs. Each step has a 32 × 16 grayscale screen and 20 ms of 16 kHz mono PCM. A bright square moves horizontally. A dimmer one is a distractor. The first frame and a stationary marker require no action.

| Cue | Rule for this step and later silent steps |
| --- | --- |
| 500 Hz | Follow the marker |
| 1,000 Hz | Move in the opposite direction |
| 1,500 Hz | Stop |
| Silence | Keep the last command, initially stop |

The marker may turn while the sound is silent. The learned policy estimates horizontal position from pixels, measures displacement, and combines it with a recurrent state updated from the spectrum. A separate control extracts the bright region and classifies the strongest frequency explicitly. Both receive only screens and samples. The scorer retains the commands and labels.

## Start with the Host

Run from the repository root with the existing Rust dependencies. The example tests also run in `npm run test:infra`.

```sh
cargo test --locked --manifest-path kernel/Cargo.toml --example av_decision
cargo run --locked --manifest-path kernel/Cargo.toml --example av_decision -- --scripted
```

The [Rust judge](../../kernel/examples/av_decision/main.rs) builds its own cases. It stages one to six PNGs and a WAV on a specific Trigger, collects the media from the assembled `ModelRequest`, and turns an accepted decision into either no tool call or a single `move` on a recording device. Scripted mode supplies expected answers for lifecycle testing. A missing view grant must keep staged pictures out of the transport.

Expect 11 windows, five applied moves, one expired action and one interruption. The remaining four windows require holding still. A late answer arrives just beyond 160 ms from the start of the audio, while the 250 ms frame window is still valid. A separate case stops the Host before accepting a pending answer. Verify device coordinates and receipts as well as action counts.

The example requires one current frame and one current audio clip via [`params.min_media_items`](../../docs/HOST-LLM.md#要求当轮提供足够的媒体). A single frame is a valid warm-up window whose expected decision is hold. The producer calls `PreparedInputs::remove(feed)` on its Trigger when a sample is missing. This withdraws the old staged sample while leaving unrelated feeds, pre-roll deliveries and assembled requests intact. Tests withhold each input separately and verify that the Host sends no request, records the shortfall and accepts the next complete window. A repeated reference to one frame cannot satisfy a two-frame minimum.

## Check playback timing and per-round receipts

Run the offline [playback example](../../kernel/examples/duplex_playback/main.rs) from the repository root.

```sh
cargo test --locked --manifest-path kernel/Cargo.toml --example duplex_playback
cargo run --locked --manifest-path kernel/Cargo.toml --example duplex_playback
```

A producer receives aligned 40 ms blocks of speaker and microphone PCM (16 kHz, mono, signed 16-bit). It starts from the measured response to an isolated impulse and a quiet tail. The fixture supplies two exact reflections. The [tracker](../../kernel/examples/duplex_playback/align.rs) keeps a bounded playback history and can move the delay up to 128 samples (8 ms) either way. It sees only the current block and earlier samples. The judge compares raw, fixed-delay and tracked audio with the separate near source. In this noiseless example the tracked error stays below one PCM unit despite the delay jumps between blocks.

The first sample timestamps the whole 320 ms window. Two windows send the expected WAVE to one Trigger and receive a scripted text reply on the corresponding round. Two consecutive silent windows withdraw that feed. A window over 800 ms old also fails before model dispatch. Expect five rounds, two requests and zero device actions. The example grants no device or voice-control authority.

This is a timing and assembly check. A delay jump inside a block or beyond the search radius leaves residual audio even when the near source is silent. Exact silence is a fixture check. Residual energy cannot authorize speech interruption. Start over after a gap in either synchronized stream.

For an optional per-block measurement on another CPU, compile the two source files `probe.rs` and `align.rs` together through the entry point below. Use the platform's executable suffix on Windows.

```sh
rustc --edition 2024 --test -O kernel/examples/duplex_playback/probe.rs -o playback-probe
./playback-probe --include-ignored --nocapture --test-threads=1
```

Each of the three conditions warms up for 200 blocks, then measures 4,000 calls. The printed nanoseconds include history updates, delay search when needed and subtraction. Device capture, waiting for the next block, calibration, WAVE encoding, scheduling and inference are outside the timer.

## Train and compare locally

Use an isolated Python 3.12 environment. The [reference packages](requirements.txt) are optional and installed separately. Select a PyTorch build appropriate for the machine. The tested Linux environment used PyTorch 2.9.1 (BSD-3-Clause), NumPy 2.2.6 (BSD with bundled third-party notices) and Pillow 12.1.1 (MIT-CMU). No weights, recordings or Python packages ship with HyperReactor.

```sh
python -m pip install -r research/duplex/requirements.txt
python -m unittest discover -s research/duplex
cargo build --locked --manifest-path kernel/Cargo.toml --example av_decision
python research/duplex/serve.py --host kernel/target/debug/examples/av_decision
python research/duplex/train.py --device cuda:0 --seed 17 --steps 750 --batch 96 --bright-start --vary-noise --out runs/av/seed17
python research/duplex/serve.py --host kernel/target/debug/examples/av_decision --device cuda:0 --weights runs/av/seed17/policy.pt
```

Append `.exe` to the example path on Windows. For CPU runs replace `cuda:0` with `cpu`. The first `serve.py` call uses the explicit control. Load only weights and binaries you trust. Use a new output directory for each training run.

Without `--host`, the runner exchanges one JSON object per line with the example's `--stdio` mode. Input fields are `id`, `frames` (ordered inline PNGs), and `audio` (one inline WAV with 320 samples per frame). Return the same `id` and an `action` of `hold`, `left` or `right`. The judge checks the decision against its answer before allowing a synthetic effect. It uses a manual clock. Neither scripted nor external runs measure wall-clock control latency.

## Keep the comparison honest

Train the same seed and batch size without either flag, then with only `--bright-start`, then with both. Repeat with seed 31. The first flag initializes one trainable convolution path to prefer bright pixels. The second varies the background noise independently, including clean silence. Keep the original failures. A model can recognize stop tones while getting the direction wrong almost as often with the screen present as with a blank screen. In the fixed-noise control we also observed missed moves after a tone ended.

Use the training report for tuning. It separates false motion, missed motion, wrong direction, failure to retain a cue, and continued motion after an explicit stop. Its small timing sample covers a warmed model with resident tensors through the final class readback. It excludes decoding, transport, queueing and device confirmation. Seeds alone do not guarantee identical samples across devices and libraries.

Choose the candidate before generating a separate confirmation set. Keep the fixture and checkpoint together when repeating a comparison on another machine.

```sh
python research/duplex/judge.py runs/av/confirmation.npz --generate
python research/duplex/judge.py runs/av/confirmation.npz --weights runs/av/seed17/policy.pt --device cuda:0
```

Compare both SHA-256 values and all five result groups. A fixed run of 4,096 sequences produced 24,576 prefix decisions including 1,269 interruptions. The 24,524-parameter candidate and the explicit control each made zero errors. Blanking either modality caused the learned policy to miss all 9,845 moves. The same input and weight files produced matching counts on three GPUs. These numbers describe one synthetic fixture. Report new numbers when the fixture changes.

The reference run used seed 17 with both flags. Independently generated artifacts can have different digests. The following SHA-256 values identify the files used in that run.

| File | SHA-256 |
| --- | --- |
| `confirmation.npz` | `62cd661b6d96007e394569a3553f7f3ab77dee03b83539f64688420d82d5b27d` |
| `policy.pt` | `4dee219ba0f7fa14948f9c038afd3d6dc4567abe58ebca3a553d1117b1cdc516` |

This is a short-window causal task. It tests cue memory within each window. It cannot establish speech recognition quality, continuous full-duplex operation, performance on real screens or the value of a larger model. Use separate trials for each.

## HyperReactor local model adaptation

The GPUHUB training wave and the effect-free Trigger bridge live in [`hyperreactor/`](hyperreactor/). It contains the text, speech, paired-fusion, target-observation and motion-forecast source, a checked-in four-label fixture, sanitized metrics and the adapter contract. The collected weights remain in the local training workspace.

---

## GPUHub local model adaptation


This directory records the 2026-12-31 GPUHUB training wave and keeps the small
model adapters that can be reviewed with the rest of the duplex research. The
trained checkpoints remain in an external local training workspace
outside this repository. This public tree contains source, fixtures, hashes and summarized
metrics, so a checkout never silently downloads or executes a model.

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
- `speech_commands_split.py` creates a deterministic speaker-disjoint split
  when a bounded source shard needs a documented holdout.
- `hyperreactor_fixture_fusion.py` trains the four HyperReactor labels
  `stop`, `redirect`, `query` and `none` on the checked-in fixture. Audio is a
  controlled tone/noise proxy and is an architecture smoke only.
- `target_recognition.py` returns read-only target observations. It never emits
  a device coordinate or an effect.
- `motion_predictor.py` returns an advisory forecast. The Host still owns
  freshness, rights, cancellation and receipts.
- `trigger_adapter_contract.py` and `trigger_model_adapter.py` expose the
  effect-free `hyperreactor.trigger.model-advice/1` envelope. A suggestion is
  never an authorization.
- `paired_duplex_replay.py` feeds one paired audio/transcript event stream to
  rule, ASR-to-text, direct-audio and fusion adapters. It exercises revisions,
  interruption candidates, overlap, echo and stale input while preserving
  receipt order and effect-free execution.
- `minds14_real_paired_replay.py` replays real paired MINDs14 audio and
  transcription through frozen audio, text and fusion heads. It preserves the
  generic 14-class labels and tests the Trigger safety envelope separately.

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
there. A geometry or optical-flow baseline for real target trajectories is still
missing and remains a promotion requirement.

## MINDs14 source and reproduction

The paired replay uses the public [PolyAI/MINDs14 dataset card](https://huggingface.co/datasets/PolyAI/minds14). The card identifies the dataset as CC-BY-4.0. Follow the upstream attribution and license terms when obtaining data. This repository stores only the pinned split/data hashes and aggregate metrics, never the audio parquet or model weights.

To reproduce the replay, obtain the permitted zh-CN parquet locally, prepare the frozen audio, text and fusion checkpoints described above, then run:

```sh
python research/duplex/hyperreactor/minds14_real_paired_replay.py \
  --audio-model /path/to/whisper-small \
  --text-model /path/to/distilbert \
  --parquet /path/to/minds14-zh-CN.parquet \
  --audio-checkpoint /path/to/audio-head.pt \
  --text-checkpoint /path/to/text-head.pt \
  --fusion-checkpoint /path/to/fusion-head.pt \
  --out /tmp/minds14-replay.json \
  --seed 45 --device cuda:0
```

The command is an offline research replay. It does not authorize Trigger effects or promote the source labels to HyperReactor policy labels.


## Whisper-small partial-revision Pareto wave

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




## MOT17 alpha=.95 threshold=6px velocity-smoothing advisory candidate (2027-01-01)

Evidence index entry: [MOT17-VELOCITY-SMOOTHING-ALPHA95T6-20270101.md](hyperreactor/evidence/MOT17-VELOCITY-SMOOTHING-ALPHA95T6-20270101.md) and [machine-readable JSON](hyperreactor/evidence/mot17-velocity-smoothing-alpha95t6-20270101.json). The corrected two-GPUHub replay improves ADE, FDE and p95 FDE on both servers, with mean deltas -0.028526, -0.049602 and -0.009175 px. It remains an advisory comparison candidate on the fixed MOT17-02-FRCNN track-ID split.
