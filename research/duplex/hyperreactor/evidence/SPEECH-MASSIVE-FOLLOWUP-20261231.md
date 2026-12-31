# Speech-MASSIVE follow-up smoke — 2026-12-31

Two independent GPUHub seeds trained a frozen Whisper-small linear head on 12 local `train_115` shards. The experiment preserves the 60 source intents and does not map them to HyperReactor policy labels.

| seed | GPUHub | rows | labels | accuracy | macro-F1 | train seconds |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 71 | GPUHub-A | 1380 | 60 | 0.111524 | 0.075027 | 36.94 |
| 72 | GPUHub-B | 1380 | 60 | 0.100372 | 0.085240 | 34.95 |

Both runs saw 1,380 rows at source rate 48 kHz and resampled them to 16 kHz before Whisper. The two data-hash maps are identical. The low score is expected for a 60-way, few-shot smoke and is not a quality claim.

The queue recorded both tasks as `done`, revision 271, with zero leases after cleanup. Remote smoke directories were removed. GPUHub-B retains only the pre-existing Whisper cache.

## Boundary

The dataset is CC-BY-NC-SA-4.0. This result is research-only. It has no speaker-disjoint guarantee in `train_115`, no HyperReactor label mapping, no microphone or live ASR evidence, and no execution authority.

