# Speech Commands compact64/48 footprint wave (2027-01-02)

Status: advisory-candidate (compact_footprint_advisory_candidate) for both compact64 and compact48. Same speaker-disjoint ten-label derived data and frozen Whisper-small encoder/MLP-head recipe as compact96: 3,089 train / 614 validation rows, data hashes 9393ac11... / cf05afd5... / fe3315a7..., speaker overlap 0; labels 0-9 stay separate from HyperReactor policy labels. Head: LayerNorm(768)->Linear(768,hidden)->GELU->Dropout(0.10)->Linear(hidden,10); seeds345/346 (compact96 reference seeds181/182). Training ran on dragonrange RTX4060 Laptop 8GB fallback during a GPUHub SSH outage; feature batch was 8 instead of compact96 16 (training minibatch split 64, epochs 25, AdamW lr .002 wd .02, label smoothing .01 unchanged). No raw parquet/audio or weights are published.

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

Dragonrange cross-hardware note: the training-wave dragonrange mean p95 values (.19085 ms compact64, .19075 ms compact48) are retained in the training aggregate and exceed the compact96 published-GPUHub threshold .145018 ms; that cross-hardware comparison was diagnostic and is not used as the hardware-matched criterion. The follow-up remeasurement on the same GPUHub hardware family as the compact96 reference passes the predeclared <=1.05x latency condition for both variants, while accuracy, macro-F1 and bytes already pass. Therefore the combined final status is advisory-candidate (compact_footprint_advisory_candidate) for compact64 and compact48; the cross-hardware dragonrange failure remains a disclosed limitation, not hidden.

Integrity: checkpoints match training result.json/variants and are 208,713 B (compact64 seeds345/346) or 158,857 B (compact48 seeds345/346); compact96 reference checkpoints and training data hashes match; latency nodes each returned returncode=0 with identical validation feature hashes at the same node-eval protocol, no new checkpoint from the latency eval, no manifest change there; training queue rev1682 and latency queue rev1700 both ended leases empty, tasks done, remote temp removed. No GPUHub/hardware state hidden; latency eval aggregate records GPU telemetry and per-round p95 (first round elevated, 2-5 stable).

Caveats: head-only latency excludes audio capture, feature extraction, Whisper encoder, streaming and end-to-end timing; single feature row/batch=1; Dropout-active post-training primary measurement and eval-mode diagnostic only; two seeds and two nodes; frozen encoder; source keyword labels remain separate from HyperReactor policy labels; cross-hardware dragonrange fallback measurement failed and is disclosed; advisory/effect-free only, not a production default.

Checkpoints

- `speech-commands-compact64-seed345-dragonrange-20270102.pt` (208713 bytes, SHA-256 `fcdcb918e44ec61b28f341a2c0e8a1f6c072ebf7a1c3492e7265235264cb88ad`, advisory-candidate)
- `speech-commands-compact64-seed346-dragonrange-20270102.pt` (208713 bytes, SHA-256 `7cda87550dd7cb179e018bcf7c296d565ba9ca3c951c5e8fa1355df26dfc8d75`, advisory-candidate)
- `speech-commands-compact48-seed345-dragonrange-20270102.pt` (158857 bytes, SHA-256 `4d77b6f4b57eb9653a212c3953e45690c7e8ecd0cae4cb2041723d6bc68533ed`, advisory-candidate)
- `speech-commands-compact48-seed346-dragonrange-20270102.pt` (158857 bytes, SHA-256 `93ab3b98a282f61927fc87045b17bb443e525e9f9955c6e58c122e0977c9042a`, advisory-candidate)

Full training-wave and latency-remeasurement aggregates (including every per-head/per-node/per-round value, predeclared rules, data provenance, hardware telemetry, queue evidence and limitations) are embedded in [evidence/speech-commands-compact64-48-20270102.json](speech-commands-compact64-48-20270102.json). Reproduction scripts: `speech_commands_compact64_48_head.py`, `run_speech_commands_compact64_48_wave.py`, `speech_commands_latency_remeasure_eval.py`, `run_speech_commands_latency_remeasure_eval.py`.
