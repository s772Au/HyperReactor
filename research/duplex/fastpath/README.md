# Ring2 text and audio fast-path baseline

`run.py` is a reproducible experiment runner for the first Ring2 control path. It keeps four contracts separate so a fast classifier is not mistaken for a live ASR or Host integration.

- The rule classifier uses explicit stop, redirect and query keywords.
- The optional model is a small deterministic PyTorch linear classifier over the existing 16,384 hashed text features from `research/duplex/intent/fit.py`.
- The gate replay checks partial, final, correction and stale-revision receipts. A prediction is advisory and cannot call `VoiceGate`, cancel a Trigger or perform a device action.
- The audio section creates bounded in-memory 16 kHz PCM tone/silence blocks and reports VAD-like features. It does not recognize speech.
- The queue section reuses the deterministic timing fixture from `research/duplex/replay/example.json`.

Run the rule-only contract without third-party packages.

```sh
python research/duplex/fastpath/run.py --no-model --device cpu --out-dir runs/ring2-fastpath/rule
```

Run the optional tiny model on one GPU. Use a new output directory for every seed or machine.

```sh
python research/duplex/fastpath/run.py \
  --device cuda:0 --seed 20261231 --epochs 40 \
  --out-dir runs/ring2-fastpath/seed20261231
```

The output contains the exact command, Python/PyTorch/CUDA environment, seed, fixture data, held-out and all-row metrics, p50/p95/p99 classifier latency, gate receipt correctness, queue replay status, checkpoint SHA-256 and a `determinism_digest`. The digest intentionally excludes host timing and environment fields, so identical fixtures and predictions can be compared across ARM64, x86 and GPUHub.

The public fixture is synthetic. Its numbers are pipeline evidence only. In particular, this runner does not measure microphone capture, ASR transcription quality, echo cancellation, model-provider latency or a real Host session. A larger model or training run is blocked until a real or explicitly approved replay fixture exists and a candidate improves interruption/correction errors under the rule-path latency budget.

## GPUHub evidence on 2026-12-31

Two independent dual RTX 4090 D slots ran the same command on `cuda:0`, PyTorch `2.7.1+cu126`, seed `20261231`, 40 full-batch epochs and the same source files. The synthetic rule path scored 33/48 overall with 5 false interruptions and p95 about 2.8–3.5 µs. The tiny model scored 3/12 on the fixed held-out split with 5 false interruptions and p95 about 111–141 µs. It is therefore a failed/non-improving candidate and is not promoted to a deployment path. Both slots produced the same model checkpoint hash and the same deterministic fixture result after the digest fix. GPU memory returned to ~1 MiB used after each short run.
