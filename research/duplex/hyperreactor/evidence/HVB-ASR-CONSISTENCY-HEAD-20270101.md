# SLUE-HVB transcript-consistency head - 2027-01-01

This comparison keeps the Whisper-tiny decoder and multilingual DistilBERT encoder frozen and trains a small query/none fusion head. Each training transcript receives bounded deletion, neutral-token substitution, prefix truncation and local repetition variants. Clean and corrupted cross-entropy is combined with a clean-to-corrupted KL consistency term.

| server | clean accuracy | corrupted accuracy | corrupted selective accuracy | corrupted coverage | head p95 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.900000 | 0.912500 | 0.939560 | 0.938144 | 0.249382 |
| GPUHub-B | 0.908333 | 0.891667 | 0.923497 | 0.943299 | 0.162449 |

Mean clean accuracy is 0.904167 and mean corrupted selective accuracy is 0.931529. This is below the existing decoder-transcript robust head, so the consistency variant is retained as a negative comparison and is not promoted. It preserves overlap abstention, strict receipt order and effect-free execution.

The reusable source is hvb_asr_consistency_head.py. The two small checkpoints are listed in the public checkpoint manifest for Harness regression. Raw audio and base-model snapshots remain private.
