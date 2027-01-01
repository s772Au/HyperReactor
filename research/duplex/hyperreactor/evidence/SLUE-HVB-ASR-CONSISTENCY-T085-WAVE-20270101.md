# SLUE-HVB ASR threshold-0.85 consistency wave

This two-seed GPUHub wave uses the public frozen Whisper-small plus DistilBERT fusion head with three bounded decoder-transcript variants per training row and a 0.85 selective threshold. Outputs remain query/none-only, overlap-abstaining and execution-free.

## Results

| metric | GPUHub-A seed 191 | GPUHub-B seed 192 | mean |
| --- | ---: | ---: | ---: |
| clean accuracy | 0.950000 | 0.950000 | 0.950000 |
| clean macro-F1 | 0.949997 | 0.949986 | 0.949991 |
| corrupted accuracy | 0.912500 | 0.933333 | 0.922917 |
| corrupted macro-F1 | 0.912486 | 0.933292 | 0.922889 |
| clean non-overlap accuracy | 0.958763 | 0.974227 | 0.966495 |
| corrupted non-overlap accuracy | 0.917526 | 0.948454 | 0.932990 |
| clean selective coverage at 0.85 | 0.896907 | 0.902062 | 0.899485 |
| clean selective accuracy | 0.977011 | 0.977143 | 0.977077 |
| head p95 ms | 0.247672 | 0.110476 | 0.179074 |

The threshold-0.85 wave is an advisory candidate for clean accuracy and latency. Compared with the threshold-0.70 three-variant candidate, clean accuracy rises from 0.943750 to 0.950000 and p95 falls from 0.188317 ms to 0.179074 ms. Corrupted accuracy falls from 0.925000 to 0.922917 and clean coverage falls to 0.899485, so robustness and coverage remain explicit review dimensions.

## Artifacts

- `../hvb_asr_consistency_head.py` is the public implementation.
- `../checkpoints/20270101/hvb-asr-consistency-t085-gpuhub-a-20270101.pt` has 1197129 bytes and SHA-256 `1dc488304adc139b56cf0ad7c278239c7788e1d5f766a92f90343f5534966174`.
- `../checkpoints/20270101/hvb-asr-consistency-t085-gpuhub-b-20270101.pt` has 1197129 bytes and SHA-256 `72418c3a450f294cbec0a38b1c578ac5fee63319f0531a8e1d702b67f355e502`.
- The machine-readable evidence is `SLUE-HVB-ASR-CONSISTENCY-T085-WAVE-20270101.json`.

The checkpoints remain advisory, overlap-abstaining, query/none-only and execution-free.
