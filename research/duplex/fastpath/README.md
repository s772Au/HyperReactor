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

The default text/voice replay is the checked-in
`research/duplex/fastpath/fixtures/basic.json` manifest. It uses schema
`hyperreactor.ring2.fastpath.fixture/1`. Every event has a positive monotonic
`seq`, bounded text, an `audio` marker, and an `at_ms` timestamp. Receipt and
interruption expectations are part of the manifest. The loader rejects unknown
keys, duplicate JSON keys, non-monotonic events, invalid types, and files over
1 MiB before a report is produced. To reproduce an approved fixture, pass it
explicitly and compare the emitted `gate_sha256`.

```sh
python research/duplex/fastpath/run.py --no-model --fixture path/to/fixture.json \
  --out-dir runs/ring2-fastpath/fixture-name
```

The fixture is an input and assertion contract. It does not grant a Trigger
right, invoke `VoiceGate`, or authorize a device effect. `utterance_id`, `seq`,
and `final` correspond to the trusted voice indication identity and revision
semantics. `audio` identifies the synthetic capture condition used by the
runner. A production integration must separately prove the bridge from a
trusted Program through `stage_audio` and `voice_indication` into one formal
Host model request. The fixture validator deliberately cannot stand in for
that proof.

Run the optional tiny model on one GPU. Use a new output directory for every seed or machine.

```sh
python research/duplex/fastpath/run.py \
  --device cuda:0 --seed 20261231 --epochs 40 \
  --out-dir runs/ring2-fastpath/seed20261231
```

The output contains the exact command, Python/PyTorch/CUDA environment, seed, fixture data and SHA-256, held-out and all-row metrics, p50/p95/p99 classifier latency, gate receipt correctness, queue replay status, checkpoint SHA-256 and a `determinism_digest`. The source path is retained for provenance and excluded from the digest along with host timing and environment fields, so identical fixtures and predictions can be compared across ARM64, x86 and GPUHub.

The public fixture is synthetic. Its numbers are pipeline evidence only. In particular, this runner does not measure microphone capture, ASR transcription quality, echo cancellation, model-provider latency or a real Host session. A larger model or training run is blocked until a real or explicitly approved replay fixture exists and a candidate improves interruption/correction errors under the rule-path latency budget.

## GPUHub evidence on 2026-12-31

Two independent dual RTX 4090 D slots ran the same command on `cuda:0`, PyTorch `2.7.1+cu126`, seed `20261231`, 40 full-batch epochs and the same source files. The synthetic rule path scored 33/48 overall with 5 false interruptions and p95 about 2.8–3.5 µs. The tiny model scored 3/12 on the fixed held-out split with 5 false interruptions and p95 about 111–141 µs. It is therefore a failed/non-improving candidate and is not promoted to a deployment path. Both slots produced the same model checkpoint hash and the same deterministic fixture result after the digest fix. GPU memory returned to ~1 MiB used after each short run.
