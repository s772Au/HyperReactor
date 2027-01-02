# MINDs14 Whisper-small rank-48 weight-only int8 fusion wave (seeds 805/806, 2027-01-03)

Status: advisory-candidate — rank48_int8_footprint_advisory_candidate (all four predeclared conditions passed); two new packed checkpoints are advisory-candidate. Existing MINDs14 checkpoints/statuses are unchanged.

Dataset/recipe: PolyAI/minds14 zh-CN paired audio/transcription, 502 rows (401 train/101 dev), 14 generic banking intents unchanged and not mapped to HyperReactor policy labels; source data SHA cea0246e...; frozen Whisper-small audio + multilingual DistilBERT text encoders; trainable hidden-128 rank-48 low-rank head LayerNorm(1536)->Linear(1536,48,bias=False)->GELU->Linear(48,128)->GELU->Dropout(0.10)->Linear(128,14); AdamW lr .002, wd .02, 100 epochs, embedding batch 8, train batch 64, label smoothing .01, deterministic seed-shuffle 80/20 split matching the R64 lowrank int8 reference. Weight-only per-tensor symmetric int8 for ndim>=2 weights with explicit float32 scales; 1-D parameters (LayerNorm/bias) kept float32; primary metrics are computed after strict reload and dequantization of the packed state on dev101. Audited unused seeds805 (gpuhub-a)/806 (gpuhub-b) were used; rank48 and seeds were fixed before running.

## Predeclared four-condition rule

| condition | threshold | observed | pass |
| --- | --- | --- | --- |
| a 2-seed mean packed accuracy | >= 0.900990099009901 (R64 int8 baseline) | 0.9059406 | pass |
| b 2-seed mean packed macro-F1 | >= 0.8992690092151181 (R64 int8 baseline) | 0.9001854 | pass |
| c each packed checkpoint bytes | strictly < 124,917 (R64 int8 baseline) | 98,485 and 98,485 | pass |
| d strict reload/dequantize/evaluate non-empty | both checkpoints | [True, True] | pass |

All four pass -> `rank48_int8_footprint_advisory_candidate`; suggested checkpoint status `advisory-candidate`. Latency is not a gate.

## Per-seed results (packed primary; float reference)

| seed / node | packed accuracy | packed macro-F1 | float accuracy | float macro-F1 | packed head p95 ms | float head p95 ms | packed bytes | float bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 805 / gpuhub-a | 0.9009901 | 0.8935536 | 0.8712871 | 0.8642709 | 0.120977 | 0.122556 | 98,485 | 343,122 |
| 806 / gpuhub-b | 0.9108911 | 0.9068173 | 0.9207921 | 0.9190695 | 0.152402 | 0.192089 | 98,485 | 343,122 |
| mean | 0.9059406 | 0.9001854 | 0.8960396 | 0.8916702 | 0.1366895 | 0.1573225 | 98,485 | 343,122 |

Packed mean quality is above float mean on this 101-row dev split, but seed805 packed quality is higher than its float reference and seed806 is lower; this is a split observation only and not a general quantization-improvement claim. Packed checkpoint 98,485 B vs float 343,122 B (removed after recording bytes/SHA): raw packed tensors 94,532 B; head parameters 84,878 (81,664 int8 weight elements + 3,214 float32 1-D parameters) plus 3 float32 scale buffers.

## Frontier context

| variant | bytes | mean accuracy | mean macro-F1 | status/role |
| --- | ---: | ---: | ---: | --- |
| hidden-96 float (seeds 401/402, diagnostic baseline) | 610,761 | 0.920792 | 0.915226 | diagnostic baseline reference |
| rank-64 hidden-128 weight-only int8 (seeds 701/702) | 124,917 | 0.900990 | 0.899269 | advisory-candidate with diagnostic caveat; thresholds a/b/c source |
| hidden-96 weight-only int8 (seeds 803/804) | 164,991 | 0.925743 | 0.920278 | advisory-candidate frontier comparison |
| rank-32 float negative control (seeds 601/602) | 236,164 | 0.905941 | 0.873059 | negative-control frontier reference |
| rank-64 float (seeds 401/402) | 449,156 | 0.925743 | 0.924742 | advisory-candidate frontier reference |
| hidden-128 retry (seeds 301/302) | 809,289 | 0.925743 | 0.923183 | advisory-candidate frontier reference |
| Whisper-tiny fusion (seeds 91/92) | 1,207,113 | 0.905941 | 0.899704 | advisory-candidate reference |
| Whisper-small 256-unit fusion (seeds 91/92) | 1,603,401 | 0.915842 | 0.916665 | advisory-candidate reference |
| this wave: rank-48 hidden-128 weight-only int8 (seeds 805/806) | 98,485 | 0.905941 | 0.900185 | rank48_int8_footprint_advisory_candidate (suggested checkpoint status: advisory-candidate) |

Versus R64 int8 baseline (124,917 B / .900990/.899269, mean p95 .196223 ms rounded): bytes 124,917->98,485 (-26,432 B, 21.16% lower), mean accuracy +0.0049505, mean macro-F1 +0.0009164 (small margin), mean p95 delta -0.0595335 ms (descriptive). Versus hidden96 int8 (164,991 B / .9257426/.9202778): bytes 98,485 (-66,506 B, 40.31% lower), accuracy -0.0198020, macro-F1 -0.0200924, p95 +0.032608 ms. Versus hidden96 float (610,761 B / .920792/.915226): bytes 83.88% lower, accuracy -0.0148515, macro-F1 -0.0150409. This strictly improves the R64-int8 footprint point on bytes and mean quality but is lower quality than the hidden96-int8/float points; it is an advisory footprint/quality candidate, not a universal quality or latency default.

## Latency protocol and Trigger replay

Head-only p95 after frozen encoders: warmup 20 + 200 timed calls (95th percentile), CUDA synchronization, train mode with Dropout active, first dev feature row, batch 1, excluding audio capture/feature extraction/encoder inference/streaming/device I/O; single-round latency is noisy and not a decision gate. Packed vs float p95 differences are descriptive only.

Effect-free Trigger replay statuses (strict receipt order 1..7, execution_authorized=false, effect_invoked=false, no real actions): partial_transcript -> defer; current_final -> suggestion; stale_revision, overlap_conflict, echo_conflict, low_confidence, expired_age -> abstain. Intent placeholder is none only as an effect-free safety placeholder; original MINDs14 labels remain unchanged.

## Integrity, queue, normalization and cleanup

Attempt 1 completed cleanly with no retry; a 618-file existing MINDs14 seed audit found zero prior use of seeds805/806. Final aggregate disk SHA cd9c6199... (112,513 B); embedded public copy removes private workspace path prefixes and replaces the remote scratch constant only, preserving metrics/hashes/statuses (public copy serialization SHA 87818a35...); private aggregate.md SHA d77e22d4... (10,249 B). Queue before rev1796 (digest 15052a59...), claimed rev1800 (digest c4cebd41...), after rev1802 (digest 94b658a0...) with leases empty and both slots done; remote scratch independently ABSENT on gpuhub-a/gpuhub-b, residual training processes 0, remote stderr 0 bytes. Two new checkpoint bytes/SHA match result.json/result.pt/aggregate/manifest/disk (98,485 B each; SHA 2f70bb62... and 53e9c334...).

Post-run normalization disclosure: after training, the private artifact files probe_gpuhub.json and seed805/seed806 runner_result.json were normalized from CRLF to LF with content otherwise unchanged, and aggregate.raw_file_sha256 and SHA256SUMS were updated. The private wave log retains the pre-normalization aggregate SHA a77ba03c...; the final aggregate SHA is cd9c6199... and the final SHA256SUMS verifies 15/15 entries. No metrics, checkpoints, thresholds, decision or statuses changed. Published scripts are byte-identical to executed scripts (head 5907b19d..., 31,376 B; runner a1b11901..., 103,213 B).

Limitations: only two fixed seeds/two nodes and a 101-row dev split; mean macro-F1 margin over R64 int8 is small (+.0009164) and accuracy margin is +.0049505, with no statistical-significance claim. Packed/float differences are split observations only; latency is noisy single-round head-only and not a gate; raw parquet/audio and encoder weights are not published; checkpoints contain head weights/scales and generic metadata only; source labels remain generic banking intents separate from policy labels; Trigger replay is effect-free contract only; advisory/effect-free only.

## Checkpoints (two new advisory-candidate entries)

- `minds14-small-fusion-lowrank-r48-int8-gpuhub-a-20270103.pt` (98485 bytes, SHA-256 `2f70bb623e0ae8e6251ddc328d970b29712c42addb7ea1487b7a94f44136d9eb`, advisory-candidate, new)
- `minds14-small-fusion-lowrank-r48-int8-gpuhub-b-20270103.pt` (98485 bytes, SHA-256 `53e9c334586acad643a47c96a0810d3ae1ecb2b1c5fd822b1afe659790aa05e2`, advisory-candidate, new)

Full per-seed metrics, confusion matrices, strict reload/dequantization verification, baseline/frontier rows, seed-audit scan, replay, queue/cleanup, normalization disclosure and retry provenance are embedded in [minds14-whisper-small-lowrank48-int8-wave-20270103.json](minds14-whisper-small-lowrank48-int8-wave-20270103.json). Reproduction scripts: `minds14_fusion_head_lowrank48_int8.py` and `run_minds14_lowrank48_int8_wave.py`.
