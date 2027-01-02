# Speech Commands compact64/48 footprint wave (2027-01-02)

Status: advisory-candidate (compact_footprint_advisory_candidate) for both compact64 and compact48. Same speaker-disjoint ten-label derived data and frozen Whisper-small encoder/MLP-head recipe as compact96: 3,089 train / 614 validation rows, data hashes 9393ac11... / cf05afd5... / fe3315a7..., speaker overlap 0; labels 0-9 stay separate from HyperReactor policy labels. Head: LayerNorm(768)->Linear(768,hidden)->GELU->Dropout(0.10)->Linear(hidden,10); seeds345/346 (compact96 reference seeds181/182). Training ran on dragonrange RTX4060 Laptop 8GB fallback during a GPUHub SSH outage; feature batch was 8 instead of compact96 16 (training minibatch split 64, epochs 25, AdamW lr .002 wd .02, label smoothing .01 unchanged). Raw parquet/audio data and Whisper-small base-model weights are not published; only the four small trained MLP head checkpoints are published.

| variant | seed | accuracy | macro-F1 | checkpoint bytes | dragonrange head-only p95 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| compact64 | 345 | 0.975570 | 0.975663 | 208,713 | 0.1467 |
| compact64 | 346 | 0.977199 | 0.977307 | 208,713 | 0.2350 |
| compact48 | 345 | 0.977199 | 0.977511 | 158,857 | 0.2069 |
| compact48 | 346 | 0.973941 | 0.974221 | 158,857 | 0.1746 |
| compact64 | mean | 0.976384 | 0.976485 | 208,713 | 0.1908 |
| compact48 | mean | 0.975570 | 0.975866 | 158,857 | 0.1908 |
| compact96 reference | 181/182 | 0.969055 | 0.969777 | 308,361 | 0.1381125 (published GPUHub) |
| 256-unit reference | 2 seeds | 0.974756 | 0.975024 | 806,921 | 0.154144 (published GPUHub) |

Hardware-matched latency remeasurement on GPUHub a/b (RTX4090D; restored allocation):

| architecture | checkpoint bytes | GPUHub mean p95 ms (post-training mode) | same-run compact96 baseline ms | ratio | criterion <=1.05x | result |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| compact96 (reference) | 308,361 | 0.0953846 | 0.0953846 | 1.0000 | reference | baseline |
| compact64 | 208,713 | 0.0904328 | 0.0953846 | 0.9481 | <=1.05 | PASS |
| compact48 | 158,857 | 0.0798112 | 0.0953846 | 0.8367 | <=1.05 | PASS |

Protocol: two GPUHub nodes each measured all six heads in one interleaved sequence, five predeclared rounds of 20 warmup + 200 timed calls at batch=1 on the first validation feature row (dx[:1], float32 [1,768], cuda:0), post-training train mode (Dropout 0.10 active, matching the original scripts which never call .eval()); each head p95 is the mean of 5 round p95s, all rounds/nodes/seeds retained. Per-node ratios: compact64 .9428 (gpuhub-a) / .9533 (gpuhub-b); compact48 .8265 / .8468; both nodes pass. Bootstrap 95% CIs over rounds are descriptive (compact64 [.0736,.1144] ms, compact48 [.0721,.0912] ms, same-run compact96 [.0778,.1197] ms). Published compact96 .1381125 ms is a secondary reference only; same-run compact96 mean .0953846 ms is the primary baseline because GPU state/clock/noise differs from the original run.

Two-stage status derivation (no retroactive rule change): the original training-wave predeclared p95 rule referenced the compact96 published GPUHub mean .1381125 ms *1.05=.145018125 ms; the dragonrange fallback mean p95 values (.19085 ms compact64, .19075 ms compact48) exceeded it and the original rule remained diagnostic. Before the GPUHub remeasurement, a stage-2 rule was predeclared: variant same-run GPUHub mean p95 <= 1.05 * same-run compact96 mean p95, combined with the training-wave accuracy/macro-F1/bytes conditions. Both variants pass that stage-2 hardware-matched rule (compact64 .9481x, compact48 .8367x), so the final manifest status is advisory-candidate (compact_footprint_advisory_candidate). The embedded latency aggregate is a derived public copy annotated to replace ambiguous all-predeclared wording; its own SHA is recorded alongside the original disk SHA. The dragonrange cross-hardware failure remains disclosed, not hidden.

Integrity: checkpoints match training result.json/variants and are 208,713 B (compact64 seeds345/346) or 158,857 B (compact48 seeds345/346); compact96 reference checkpoints and training data hashes match; latency nodes each returned returncode=0 with identical validation feature hashes across the two GPUHub nodes (different from the dragonrange training-wave feature hash, so accuracy/macro-F1 are taken from training artifacts; see caveats), no new checkpoint from the latency eval, no manifest change there; training queue rev1682 and latency queue rev1700 both ended leases empty, tasks done, remote temp removed. No GPUHub/hardware state hidden; latency eval aggregate records GPU telemetry and per-round p95 (first round elevated, 2-5 stable).

Runner provenance: the private reconstructed executed runner matches the recorded executed SHA 345d43ea... (109,960 B, UTF-8 LF; initial CRLF reconstruction mismatch corrected), differs from published 1e938e50... only at three privacy-label lines, and raw runner output still emits legacy all_predeclared_conditions_passed wording that the public evidence copy annotates (see raw_runner_output_schema_note). Caveats: head-only latency excludes audio capture, feature extraction, Whisper encoder, streaming and end-to-end timing; single feature row/batch=1; Dropout-active post-training primary measurement and eval-mode diagnostic only; two seeds and two nodes; frozen encoder; source keyword labels remain separate from HyperReactor policy labels; cross-hardware dragonrange fallback measurement failed and is disclosed; accuracy/macro-F1 gate values are from training artifacts and are not exactly reproduced by GPUHub remeasurement (feature hashes differ; some recorded accuracies outside the 5 train-mode repeats); compact64 seed345 alone has ratio 1.0979x same-run compact96 (>1.05x) while the predeclared 2-seed mean .9481x passes with all seeds retained; advisory/effect-free only, not a production default.

Checkpoints

- `speech-commands-compact64-seed345-dragonrange-20270102.pt` (208713 bytes, SHA-256 `fcdcb918e44ec61b28f341a2c0e8a1f6c072ebf7a1c3492e7265235264cb88ad`, advisory-candidate)
- `speech-commands-compact64-seed346-dragonrange-20270102.pt` (208713 bytes, SHA-256 `7cda87550dd7cb179e018bcf7c296d565ba9ca3c951c5e8fa1355df26dfc8d75`, advisory-candidate)
- `speech-commands-compact48-seed345-dragonrange-20270102.pt` (158857 bytes, SHA-256 `4d77b6f4b57eb9653a212c3953e45690c7e8ecd0cae4cb2041723d6bc68533ed`, advisory-candidate)
- `speech-commands-compact48-seed346-dragonrange-20270102.pt` (158857 bytes, SHA-256 `93ab3b98a282f61927fc87045b17bb443e525e9f9955c6e58c122e0977c9042a`, advisory-candidate)

Full training-wave and latency-remeasurement aggregates (including every per-head/per-node/per-round value, predeclared rules, data provenance, hardware telemetry, queue evidence and limitations) are embedded in [evidence/speech-commands-compact64-48-20270102.json](speech-commands-compact64-48-20270102.json). Reproduction scripts: `speech_commands_compact64_48_head.py`, `run_speech_commands_compact64_48_wave.py`, `speech_commands_latency_remeasure_eval.py`, `run_speech_commands_latency_remeasure_eval.py`.
