# SLUE-HVB ASR transcript-consistency augmentation wave

This fresh two-seed GPUHub wave trains the public frozen Whisper-small plus DistilBERT fusion head with three bounded decoder-transcript variants per training row. The variants delete one token, substitute a neutral token, truncate a prefix or repeat a local token. The head remains query/none-only, abstains on overlap rows and cannot authorize effects.

## Results

| metric | GPUHub-A seed 171 | GPUHub-B seed 172 | mean |
| --- | ---: | ---: | ---: |
| clean accuracy | 0.945833 | 0.941667 | 0.943750 |
| clean macro-F1 | 0.945832 | 0.941663 | 0.943748 |
| corrupted accuracy | 0.920833 | 0.929167 | 0.925000 |
| corrupted macro-F1 | 0.920832 | 0.929165 | 0.924999 |
| clean non-overlap accuracy | 0.963918 | 0.958763 | 0.961340 |
| corrupted non-overlap accuracy | 0.938144 | 0.948454 | 0.943299 |
| clean selective coverage at 0.70 | 0.948454 | 0.963918 | 0.956186 |
| clean selective accuracy | 0.978261 | 0.967914 | 0.973088 |
| head p95 ms | 0.252467 | 0.124167 | 0.188317 |

The clean mean accuracy is 0.943750. Corrupted transcripts retain 0.925000 mean accuracy and 0.964376 selective accuracy at mean coverage 0.940722. This is an advisory robustness candidate for Harness comparison, not a default Trigger policy.

## Artifacts

- `../hvb_asr_consistency_head.py` is the public implementation.
- `../checkpoints/20270101/hvb-asr-consistency-aug4-gpuhub-a-20270101.pt` has 1197569 bytes and SHA-256 `af7b65af3778477dc010d17df0091cf4746ff53202e7fea6e4528f12691c3f81`.
- `../checkpoints/20270101/hvb-asr-consistency-aug4-gpuhub-b-20270101.pt` has 1197705 bytes and SHA-256 `0a41901cc056b24ca432912d47a7b68f02c0ecd62154115eefc323c1fced9a6c`.
- The machine-readable evidence is `SLUE-HVB-ASR-CONSISTENCY-AUG4-WAVE-20270101.json`.

The checkpoints are advisory, overlap-abstaining, query/none-only and execution-free.
