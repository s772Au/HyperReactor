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
