# SLUE-HVB ASR transcript-consistency variants=4 diagnostic wave

This two-seed GPUHub wave uses the frozen Whisper-small plus DistilBERT fusion head with four bounded decoder-transcript variants per training row and a 0.75 selective threshold. The head remains query/none-only, abstains on overlap rows and cannot authorize effects.

| metric | GPUHub-A seed 181 | GPUHub-B seed 182 | mean |
| --- | ---: | ---: | ---: |
| clean accuracy | 0.945833 | 0.941667 | 0.943750 |
| clean macro-F1 | 0.945832 | 0.941667 | 0.943750 |
| corrupted accuracy | 0.912500 | 0.916667 | 0.914583 |
| corrupted macro-F1 | 0.912462 | 0.916644 | 0.914553 |
| clean non-overlap accuracy | 0.958763 | 0.958763 | 0.958763 |
| corrupted non-overlap accuracy | 0.922680 | 0.922680 | 0.922680 |
| clean selective coverage at 0.75 | 0.943299 | 0.927835 | 0.935567 |
| clean selective accuracy | 0.967213 | 0.977778 | 0.972495 |
| head p95 ms | 0.263799 | 0.244577 | 0.254188 |

The four-variant mean clean accuracy remains 0.943750, but corrupted accuracy falls to 0.914583 and clean selective coverage falls to 0.935567. Mean head p95 rises to 0.254188 ms. Relative to the published three-variant seed-171/172 wave, this is a diagnostic negative control rather than an advisory candidate.

## Artifacts

- `../hvb_asr_consistency_head.py` is the public implementation.
- `../checkpoints/20270101/hvb-asr-consistency-v4-gpuhub-a-20270101.pt` has 1197129 bytes and SHA-256 `978d805c79c0cb82728e2c336dc3e0a3d1d419eb14a560173ff13e29355c7eff`.
- `../checkpoints/20270101/hvb-asr-consistency-v4-gpuhub-b-20270101.pt` has 1197129 bytes and SHA-256 `6128bfcf3923cc60bb2694a6a60d9a0a533b3a7d5060fd3c8b2c4f84d6fa1b39`.
- The machine-readable evidence is `SLUE-HVB-ASR-CONSISTENCY-V4-WAVE-20270101.json`.

Both checkpoints are diagnostic, overlap-abstaining, query/none-only and execution-free.
