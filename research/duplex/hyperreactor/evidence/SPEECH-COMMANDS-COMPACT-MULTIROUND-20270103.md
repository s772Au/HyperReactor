# Speech Commands compact16/32/48/64 prospective multi-round latency wave (seeds 351/352, 2027-01-03)

Status: diagnostic — all four variants fail the new predeclared multi-round footprint rule on new seeds351/352, and all eight new checkpoints are diagnostic. Prior seeds349/350 (failed A+B replication), the six prior compact32/48/64 checkpoints and compact96 seeds181/182 keep their existing statuses unchanged.

Protocol: this is a new prospective test on previously unused seeds351/352, motivated by the noisy single-round head-only p95 observed in the prior wave; it is not a retroactive change to the old A+B rule. Seeds351/352 were trained on GPUHub a/b on the same speaker-disjoint ten-label data (hashes 9393ac11.../cf05afd5.../fe3315a7..., 3,089 train/614 validation, speaker overlap 0) and same frozen Whisper-small/MLP-head recipe as compact96. Predeclared primary latency per seed is the arithmetic mean of 5 retained post-training train-mode head-only p95 rounds, each 20 warmup + 200 timed calls with CUDA synchronization; the variant latency is the equal-weight 2-seed mean. Existing compact96 seeds181/182 were remeasured in this wave on gpuhub-a/gpuhub-b with the same 5-round protocol, yielding reference latency 0.0752101 ms and a 1.05x threshold of 0.078970605 ms; accuracy/F1 thresholds remain .9640553746/.9647768642 and every new checkpoint must be <308361 bytes.

| variant | new 2-seed acc / macro-F1 | 5-round mean p95 ms | ratio vs compact96 ref | round1 p95 ms (descriptive) | bytes | accuracy/F1 | latency | bytes | decision |
| --- | ---: | ---: | ---: | ---: | ---: | --- | --- | --- | --- |
| compact16 | 0.9446254 / 0.9444579 | 0.0981529 | 1.3050x | 0.1415760 | 59,145 | FAIL | FAIL | pass | multi_round_footprint_diagnostic |
| compact32 | 0.9682410 / 0.9684200 | 0.0930686 | 1.2374x | 0.1440190 | 109,001 | pass | FAIL | pass | multi_round_footprint_diagnostic |
| compact48 | 0.9698697 / 0.9702062 | 0.0993308 | 1.3207x | 0.1509800 | 158,857 | pass | FAIL | pass | multi_round_footprint_diagnostic |
| compact64 | 0.9739414 / 0.9740000 | 0.1197290 | 1.5919x | 0.1401920 | 208,713 | pass | FAIL | pass | multi_round_footprint_diagnostic |

compact32/48/64 pass accuracy, macro-F1 and byte conditions but fail the 5-round mean latency condition; compact16 fails accuracy, macro-F1 and latency but passes the byte condition. No seeds, rounds or nodes were excluded and no rule was tuned.

## Per-seed new results

| variant | seed / node | accuracy | macro-F1 | 5 retained round p95 ms | mean p95 ms | bytes |
| --- | --- | ---: | ---: | --- | ---: | ---: |
| compact16 | 351 / gpuhub-a | 0.9397394 | 0.9397004 | 0.130939, 0.102808, 0.090353, 0.070363, 0.070649 | 0.0930224 | 59,145 |
| compact16 | 352 / gpuhub-b | 0.9495114 | 0.9492154 | 0.152213, 0.113418, 0.091507, 0.086603, 0.072676 | 0.1032834 | 59,145 |
| compact32 | 351 / gpuhub-a | 0.9657980 | 0.9660813 | 0.108250, 0.070174, 0.070420, 0.070467, 0.070286 | 0.0779194 | 109,001 |
| compact32 | 352 / gpuhub-b | 0.9706840 | 0.9707587 | 0.179788, 0.119999, 0.096670, 0.072541, 0.072091 | 0.1082178 | 109,001 |
| compact48 | 351 / gpuhub-a | 0.9706840 | 0.9709727 | 0.139550, 0.113919, 0.091923, 0.072502, 0.069676 | 0.0975140 | 158,857 |
| compact48 | 352 / gpuhub-b | 0.9690554 | 0.9694396 | 0.162410, 0.107555, 0.091979, 0.072050, 0.071744 | 0.1011476 | 158,857 |
| compact64 | 351 / gpuhub-a | 0.9771987 | 0.9771919 | 0.165362, 0.121340, 0.101776, 0.089043, 0.088430 | 0.1131902 | 208,713 |
| compact64 | 352 / gpuhub-b | 0.9706840 | 0.9708081 | 0.115022, 0.154722, 0.128481, 0.114280, 0.118834 | 0.1262678 | 208,713 |

## compact96 this-wave same-protocol reference

| seed / node | accuracy (existing) | macro-F1 (existing) | 5 retained round p95 ms | mean p95 ms | sample std ms | checkpoint SHA-256 |
| --- | ---: | ---: | --- | ---: | ---: | --- |
| 181 / gpuhub-a | 0.9609121 | 0.9622069 | 0.074771, 0.073306, 0.073190, 0.073199, 0.072986 | 0.0734904 | 0.000725 | `e1f2767de671233ca155adddbbe93bfcb4901a3d3c7bce69453c9c3858bebc8f` |
| 182 / gpuhub-b | 0.9771987 | 0.9773468 | 0.075313, 0.074790, 0.076867, 0.083360, 0.074319 | 0.0769298 | 0.003720 | `6d7173c23e1ad4d2df4a7082ecbb6df68e08dec42cf47b5ffeaf0cc4b23f5908` |

Reference latency is the equal-weight mean of the two per-seed 5-round means (0.0734904 and 0.0769298 ms -> 0.0752101 ms); threshold 0.078970605 ms. Existing compact96 accuracy/macro-F1 and 308,361-byte checkpoint size were reused and reverified; historical single-round p95 .160412/.115813 ms (mean .1381125 ms) is disclosed for context only and not used for this wave threshold.

## Measurement order, limitations and prior-status preservation

On each node the compact96 reference was remeasured first after shared validation feature extraction and before new-variant training; each new variant was measured immediately after its sequential training (compact16 -> compact32 -> compact48 -> compact64). The wave did not interleave or randomize measurement order. Round1 p95 values were often higher than later rounds across all new variants; all five rounds are retained and the predeclared 5-round mean is used. Consequently, observed latency ratios may reflect GPU clock/thermal/allocator/order state in addition to checkpoint differences and are not a pure architecture-latency comparison. This limitation is disclosed in the evidence JSON; future work should prospectively predeclare an interleaved/order-balanced or clock-stabilized protocol before any further multiround latency-based status claim.

The wave only recommends status for its eight new seeds351/352 checkpoints. Old seeds349/350 remain seed_replication_failed/diagnostic; the six prior compact32/48/64 checkpoints remain diagnostic; compact96 seeds181/182 remain advisory-candidate. No prior status (advisory or diagnostic) is revised or restored; status_revisions is empty. Failure on the new protocol does not erase the earlier prospective protocol result, and conversely the earlier A+B failure is not reinterpreted as a pass.

## Integrity and resource cleanup

All eight new checkpoints match result.json/result.pt/aggregate bytes and SHA-256; aggregate self-checks recomputed accuracy/macro-F1 from confusion matrices, round means from retained rounds, thresholds/decisions and reference values. Data/feature hashes match the predeclared GPUHub reference; old aggregate and old checkpoints were verified unchanged. Queue after release rev1772: leases empty, both task slots done; remote scratch independently checked BASE_ABSENT on gpuhub-a/gpuhub-b with residual training processes 0; remote stderr bytes 0. The first attempt (lease epoch 6) was interrupted during input/model upload after lease claim and before training began; its two leases were released/fenced as failed and partial remote scratch was cleaned and confirmed absent, and the successful background rerun (lease epoch 7) produced all published artifacts. The aggregate artifact itself was not modified and contains only retry markers (runner_results requeued=true; queue_before_claim slots failed); lease_epoch=7 is recorded in seed351/seed352 runner_result.json, not in the aggregate. The detailed sanitized attempt-history operation record, private attempt1 log SHA-256 (158 bytes; only epoch-6 claimed lines), zero-byte stderr hash and cleanup facts are recorded in evidence JSON attempt_history. Manifest 260->268 checkpoints and 133,873,140->134,944,572 B; eight new entries are diagnostic, status counts unchanged for all existing entries.

## Checkpoints (all eight new entries diagnostic)

- `speech-commands-compact16-seed351-gpuhub-a-20270103.pt` (59145 bytes, SHA-256 `6893c0f9ba4059f3fdd0b48245d4345af5cfd0236b49b86742f708f41f7ea66a`, diagnostic, new)
- `speech-commands-compact16-seed352-gpuhub-b-20270103.pt` (59145 bytes, SHA-256 `4e1d6e24adf1a1ebdda49e6f8a4543999404de0449d3944505d435cb1a8a24f8`, diagnostic, new)
- `speech-commands-compact32-seed351-gpuhub-a-20270103.pt` (109001 bytes, SHA-256 `9c2bc319c3c9f62d22a7020eaf0d2c6ec8fa1061eff4b42ef5be45bf1661c2d2`, diagnostic, new)
- `speech-commands-compact32-seed352-gpuhub-b-20270103.pt` (109001 bytes, SHA-256 `20c8321b056722997afd1de225b8631f68f327ffe2b275a0f19d92755ee9c737`, diagnostic, new)
- `speech-commands-compact48-seed351-gpuhub-a-20270103.pt` (158857 bytes, SHA-256 `ab6f69a73b33aa08ad04bc67116cc5422ab7625521d58909f01538ef30eff00a`, diagnostic, new)
- `speech-commands-compact48-seed352-gpuhub-b-20270103.pt` (158857 bytes, SHA-256 `184606ded963063e1404c4371c267d3487203bbb5068307e50d54c9b8e89a57f`, diagnostic, new)
- `speech-commands-compact64-seed351-gpuhub-a-20270103.pt` (208713 bytes, SHA-256 `3bc968a25a61b64c3963a630a876d4323637eec6e0780a3d3fb19c6280b3b011`, diagnostic, new)
- `speech-commands-compact64-seed352-gpuhub-b-20270103.pt` (208713 bytes, SHA-256 `4f6e48e38c9f8693c326aac0ca67e36124644ba9a4c256783c0a45a25a14d191`, diagnostic, new)

Full per-seed/per-round metrics, round statistics, protocol motivation, reference measurements, decision checks/margins, old-seed comparison, limitations, queue/cleanup and sanitization details are embedded in [evidence/speech-commands-compact-multiround-20270103.json](speech-commands-compact-multiround-20270103.json). Reproduction scripts: `speech_commands_compact_multiround_head.py` and `run_speech_commands_compact_multiround_wave.py`.
