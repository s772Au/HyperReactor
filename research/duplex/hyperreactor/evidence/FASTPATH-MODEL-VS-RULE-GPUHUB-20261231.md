# Rule fast path versus tiny text head · GPUHub · 2026-12-31

This is a same-fixture control comparison from the public Ring2 text/audio replay. It uses the 12 held-out transcript rows from the deterministic fixture, the same receipt/interruption/correction gate, and a tiny dense text head trained on the remaining 36 rows. It is pipeline evidence only. The audio values are generated in memory and no live ASR or microphone is involved.

## Environment

- GPUHub-A, NVIDIA GeForce RTX 4090 D, Python 3.12.3, PyTorch 2.7.1+cu126, CUDA device `cuda:0`
- seed 20261231, epochs 40
- fixture SHA-256 `46ca5c03d814ba57a82dc17d4edb47d01a8b42e8b1d779c02523fe8d1af9b28e`
- determinism digest `e8d80c5d900d262b6ca991b8399812428492dd94034fe9cbe9bfa924753de2c6`

## Held-out comparison

| path | accuracy | missed stops | false interruptions | missed redirects | wrong redirects | p95 latency |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| rule fast path | 0.833333 | 1 | 0 | 0 | 0 | 2.803 µs |
| tiny text head | 0.250000 | 1 | 5 | 2 | 1 | 0.138888 ms |

The rule path is both more accurate and lower latency on this held-out fixture. The tiny model has no abstentions in this control and increases false interruptions from 0 to 5. The model checkpoint is private and was removed from GPUHub after capture.

## Gate and replay

Receipt ordering, interruption and correction checks all passed on the deterministic fixture. The replay contains a stale frame, a skipped frame and a delivered frame with final lags of 215 ms and 95 ms in the two scripted traces.

## Boundary

This result is a control-path negative model comparison. It does not establish ASR quality, real audio, overlap, echo, full-duplex interruption under live contention, Host end-to-end acknowledgement or execution authorization. The rule and model outputs remain advisory and cannot bypass the Host.

