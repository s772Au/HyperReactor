# Speech Commands compact32/16 footprint extension wave (2027-01-02)

Status: mixed — compact32 is advisory-candidate (compact_footprint_advisory_candidate); compact16 is diagnostic lower-bound, not promoted. Same speaker-disjoint ten-label data and frozen Whisper-small encoder/MLP-head recipe as compact96, now trained on restored GPUHub a/b (RTX4090D, seeds347/348, one seed per node, feature batch16 restored to compact96 protocol). Data hashes 9393ac11.../cf05afd5.../fe3315a7..., 3,089 train / 614 validation, speaker overlap 0; head LayerNorm(768)->Linear(768,hidden)->GELU->Dropout(0.10)->Linear(hidden,10); 25 epochs, AdamW lr .002 wd .02, label smoothing .01, minibatch split64, max_per_class500. Raw parquet/audio and Whisper-small base-model weights are not published; only small trained MLP head checkpoints are published; source labels stay separate from HyperReactor policy labels.

| variant | seed / node | accuracy | macro-F1 | head-only p95 ms (primary) | 5-round sensitivity mean ms | checkpoint bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| compact32 | 347 / gpuhub-a | 0.964169 | 0.964749 | 0.105657 | 0.082048 | 109,001 |
| compact32 | 348 / gpuhub-b | 0.965798 | 0.965686 | 0.130116 | 0.092489 | 109,001 |
| compact32 | mean | 0.964984 | 0.965218 | 0.117887 | 0.087269 | 109,001 |
| compact16 | 347 / gpuhub-a | 0.954397 | 0.954540 | 0.073020 | 0.071950 | 59,145 |
| compact16 | 348 / gpuhub-b | 0.944625 | 0.944425 | 0.178273 | 0.110458 | 59,145 |
| compact16 | mean | 0.949511 | 0.949483 | 0.125646 | 0.091204 | 59,145 |
| compact96 reference | 181/182 GPUHub | 0.969055 | 0.969777 | 0.1381125 | — | 308,361 |
| compact64 reference | GPUHub hardware-matched | 0.976384 | 0.976485 | 0.09043275 | — | 208,713 |
| compact48 reference | GPUHub hardware-matched | 0.975570 | 0.975866 | 0.0798112 | — | 158,857 |

Decision (predeclared per variant, 2-seed mean): thresholds accuracy >= .9640553746, macro-F1 >= .9647768642, head-only p95 <= .145018125 ms, checkpoint bytes < 308361. compact32 passes all four: accuracy .9649837 (+.000928), macro-F1 .9652179 (+.000441), p95 .1178865 ms (headroom .027132), bytes 109,001 (-64.65% vs compact96) -> compact_footprint_advisory_candidate. compact16 passes p95 .1256465 ms and bytes 59,145 (-80.82%) but fails accuracy .9495114 (-.014544) and macro-F1 .9494825 (-.015294) -> diagnostic lower-bound. Relative to compact96: compact32 accuracy -0.0040717, macro-F1 -0.0045590, p95 .854x; compact16 accuracy -0.0195440, macro-F1 -0.0202944, p95 .910x. compact32 margins are small; all seeds/nodes/rounds retained, no rule tuning or seed selection. Final manifest status: compact32 checkpoints advisory-candidate (109,001B each); compact16 checkpoints diagnostic (59,145B each); bundle 248->252, 132,465,416->132,801,708B.

Caveats: head-only p95 after frozen Whisper-small encoder excludes audio capture, feature extraction, encoder/streaming/end-to-end timing; probe is one precomputed feature row batch=1 in post-training Dropout-active mode (5-round sensitivity reported descriptively, primary single-round protocol unchanged); two seeds/two nodes, no statistical test; compact32 accuracy/F1 margins are small; compact16 must not be promoted; source keyword labels stay separate from HyperReactor four-way policy labels; frozen encoder; raw parquet/audio and base weights not published; advisory/effect-free only, not a production default.

Checkpoints

- `speech-commands-compact32-seed347-gpuhub-a-20270102.pt` (109001 bytes, SHA-256 `d2afad0d616a284caa2ce5a55de933a99eeb9a16a086ffbb1e53975ba94081d0`, advisory-candidate)
- `speech-commands-compact32-seed348-gpuhub-b-20270102.pt` (109001 bytes, SHA-256 `b9928672823a087a5707c592101672dce8169b0823259ab3ccc703414e436142`, advisory-candidate)
- `speech-commands-compact16-seed347-gpuhub-a-20270102.pt` (59145 bytes, SHA-256 `e0777c10df8c6e24be58774ae3c42e14036af4d378b467e9657445217ffe8df4`, diagnostic)
- `speech-commands-compact16-seed348-gpuhub-b-20270102.pt` (59145 bytes, SHA-256 `d691648bf21471a19beeb6c85cc23e1234c465add5f04352e30ee48cf2e0ef3c`, diagnostic)

Full per-seed metrics, data/feature hashes, predeclared rule, decision margins, hardware/environment, queue/cleanup and limitations are embedded in [evidence/speech-commands-compact32-16-20270102.json](speech-commands-compact32-16-20270102.json). Reproduction scripts: `speech_commands_compact32_16_head.py` and `run_speech_commands_compact32_16_wave.py`.
