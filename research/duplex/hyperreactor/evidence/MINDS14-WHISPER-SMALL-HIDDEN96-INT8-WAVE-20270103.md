# MINDs14 Whisper-small hidden-96 weight-only int8 fusion wave (seeds 803/804, 2027-01-03)

Status: advisory-candidate — int8_footprint_advisory_candidate (all four predeclared conditions passed); two new packed checkpoints are advisory-candidate. Existing MINDs14 checkpoints/statuses are unchanged.

Dataset/recipe: PolyAI/minds14 zh-CN paired audio/transcription, 502 rows (401 train/101 dev), 14 generic banking intents unchanged and not mapped to HyperReactor policy labels; source data SHA cea0246e...; frozen Whisper-small audio + multilingual DistilBERT text encoders; trainable hidden-96 head LayerNorm(1536)->Linear(1536,96)->GELU->Dropout(0.10)->Linear(96,14); AdamW lr .002, wd .02, 100 epochs, embedding batch 8, train batch 64, label smoothing .01; deterministic seed-shuffle 80/20 split identical to the hidden96 baseline. Weight-only per-tensor symmetric int8 for ndim>=2 weights with explicit float32 scales; 1-D parameters (LayerNorm/bias) kept float32; primary metrics are computed after strict reload and dequantization of the packed state on dev101.

Seed substitution: requested seeds801/802 already appeared in existing MINDs14 compare/per-channel scripts; predeclared unused adjacent seeds803 (gpuhub-a)/804 (gpuhub-b) were assigned after an audit scan. Thresholds, data split, training recipe and quantization are unchanged.

## Predeclared four-condition rule

| condition | threshold | observed | pass |
| --- | --- | --- | --- |
| a 2-seed mean packed accuracy | >= 0.920792 (hidden96 float baseline) | 0.9257426 | pass |
| b 2-seed mean packed macro-F1 | >= 0.915226 (hidden96 float baseline) | 0.9202778 | pass |
| c each packed checkpoint bytes | strictly < 236,164 (rank32 float negative-control) | 164,991 and 164,991 | pass |
| d strict reload/dequantize/evaluate non-empty | both checkpoints | [True, True] | pass |

All four pass -> `int8_footprint_advisory_candidate`; suggested checkpoint status `advisory-candidate`. Latency is not a gate.

## Per-seed results (packed primary; float reference)

| seed / node | packed accuracy | packed macro-F1 | float accuracy | float macro-F1 | packed head p95 ms | float head p95 ms | packed bytes | float bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 803 / gpuhub-a | 0.9207921 | 0.9055265 | 0.9108911 | 0.8983466 | 0.093870 | 0.096198 | 164,991 | 611,153 |
| 804 / gpuhub-b | 0.9306931 | 0.9350292 | 0.9207921 | 0.9213585 | 0.114293 | 0.149520 | 164,991 | 611,153 |
| mean | 0.9257426 | 0.9202778 | 0.9158416 | 0.9098526 | 0.1040815 | 0.1228590 | 164,991 | 611,153 |

Packed values are higher than float values for both seeds on this 101-row dev split; this is a split observation only and is not a claim of general quantization improvement. Packed checkpoint 164,991 B vs float checkpoint 611,153 B: raw packed tensor 161,536 B; head parameters 151,982 (148,800 int8 weight elements + 3,182 float32 1-D parameters) plus 2 float32 scale buffers. A reference float checkpoint was removed after recording its bytes/SHA; only the two packed checkpoints are published.

## Frontier context

| variant | bytes | mean accuracy | mean macro-F1 | status/role |
| --- | ---: | ---: | ---: | --- |
| hidden-96 float (seeds 401/402, diagnostic baseline) | 610,761 | 0.920792 | 0.915226 | diagnostic; thresholds a/b source |
| rank-64 weight-only int8 (seeds 701/702) | 124,917 | 0.900990 | 0.899269 | advisory-candidate with diagnostic caveat |
| rank-32 float negative control (seeds 601/602) | 236,164 | 0.905941 | 0.873059 | negative-control; strict byte bound for c |
| rank-64 float (seeds 401/402) | 449,156 | 0.925743 | 0.924742 | advisory-candidate |
| hidden-128 retry (seeds 301/302) | 809,289 | 0.925743 | 0.923183 | advisory-candidate |
| Whisper-tiny fusion (seeds 91/92) | 1,207,113 | 0.905941 | 0.899704 | advisory-candidate reference |
| Whisper-small 256-unit fusion (seeds 91/92) | 1,603,401 | 0.915842 | 0.916665 | advisory-candidate reference |
| this wave: hidden-96 weight-only int8 (seeds 803/804) | 164,991 | 0.925743 | 0.920278 | int8_footprint_advisory_candidate (suggested checkpoint status: advisory-candidate) |

Versus same-width hidden96 float baseline (610,761 B / .920792 / .915226): accuracy +0.0049505, macro-F1 +0.0050515, packed bytes 72.986% lower. Versus R64 int8 (124,917 B): this candidate is 40,074 B larger but accuracy/F1 are +.0247525/+.0210088 higher. Versus R64 float (449,156 B) and hidden128 retry (809,289 B): mean accuracy ties at about .925743, macro-F1 is lower (.920278 vs .924742/.923183), and bytes are 63.3%/79.6% lower. This is an advisory footprint/quality Pareto point, not a universal quality or latency default.

## Latency protocol and Trigger replay

Head-only p95 after frozen encoders: warmup 20 + 200 timed calls (95th percentile), CUDA synchronization, train mode with Dropout active, first dev feature row, batch 1, excluding audio capture/feature extraction/encoder inference/streaming/device I/O; single-round latency is noisy and not a decision gate. Packed vs float p95 differences are descriptive only.

Effect-free Trigger replay statuses (strict receipt order 1..7, execution_authorized=false, effect_invoked=false, no real actions): partial_transcript -> defer; current_final -> suggestion; stale_revision, overlap_conflict, echo_conflict, low_confidence, expired_age -> abstain. Intent placeholder is none only as an effect-free safety placeholder; original MINDs14 labels remain unchanged.

## Retry, integrity, queue and cleanup

Attempt 1 was invalidated before publication because the head result omitted top-level seed metadata (runner marked leases failed) and a sensitivity-scan label self-matched, preventing aggregate emission; its raw outputs were archived privately outside the final artifact directory. Attempt 2 rewrote the final artifact files with unchanged thresholds, rule, seeds, data, training recipe and quantization; aggregate `retry_provenance` records this. Deterministic training produced packed result.pt files byte-identical to attempt1 (SHA-256 b9ea1ac8...0614 for seed803 and 3a09a28f...4836 for seed804), while attempt1 result.json/runner_result/logs are not published. The archived attempt1 stderr records only `final aggregate sensitivity scan failed`; the execution agent operational report identifies the self-matching label as `ssh_identity_field`, renamed to `ssh_key_path_field` in attempt2. Published runner copy differs from the executed private runner only by removal of one trailing space at line 1063 (no semantic change): executed SHA 51d96872...2a65 (90,510 B), published SHA f921aa0f67c5b3a75a8b18ef42a74069c0685499d1095f8d01ee3bc743da1dfc (90509 B); aggregate embedded copy retains the executed SHA 51d96872...2a65. The final aggregate reports queue-before rev1784 slots failed, claim rev1788, after-release rev1790 leases empty and both slots done; remote scratch independently ABSENT with residual training processes 0 and remote stderr 0 bytes. Aggregate disk SHA a39ea4f4...90efa (104,888 B); public copy embedded in this evidence removes private workspace path prefixes and replaces remote scratch constants only, preserving metrics/hashes/statuses (public copy serialization SHA a78f04ff...f469); private aggregate.md SHA e26b87cd...b6f2 (9,528 B).

Limitations: only two seeds/two nodes and 101 dev rows; latency is noisy single-round head-only and excludes encoder/streaming/device I/O; packed/float differences are split observations only; no statistical-significance claim; raw parquet/audio and encoder weights are not published; checkpoints contain head weights/scales and generic metadata only; source labels remain generic banking intents separate from policy labels; advisory/effect-free only.

## Checkpoints (two new advisory-candidate entries)

- `minds14-small-fusion-hidden96-int8-gpuhub-a-20270103.pt` (164991 bytes, SHA-256 `b9ea1ac8c49195c9a78dbc46669cb790ccdc46d69f2631874fcac14e0eb10614`, advisory-candidate, new)
- `minds14-small-fusion-hidden96-int8-gpuhub-b-20270103.pt` (164991 bytes, SHA-256 `3a09a28ffea17538f8e2d2753aa01e8eaa649284c0d44f5cac0ef5cb82544836`, advisory-candidate, new)

Full per-seed metrics, confusion matrices, strict reload/dequantization verification, baseline/frontier rows, seed-audit scan, replay, queue/cleanup and retry provenance are embedded in [evidence/minds14-whisper-small-hidden96-int8-wave-20270103.json](minds14-whisper-small-hidden96-int8-wave-20270103.json). Reproduction scripts: `minds14_fusion_head_hidden96_int8.py` and `run_minds14_hidden96_int8_wave.py`.
