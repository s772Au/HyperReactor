# SLUE-HVB file-backed streaming-prefix latency

This public summary records a file-backed streaming proxy for the HyperReactor duplex Trigger lifecycle on ASAPP SLUE Phase 2 Harper Valley. It reuses frozen local Whisper-tiny and multilingual DistilBERT snapshots and does not claim microphone or AEC measurements.

## Configuration

- 80 validation utterances per GPUHub server
- 20%, 40%, 60%, 80% and 100% audio-prefix decodes plus stale revisions
- Two GPUHub runs with effect-free Trigger advice
- Partial, stale and overlap events abstain or defer according to the contract

| server | prefix+head p50 (ms) | prefix+head p95 (ms) | head-only p95 (ms) |
| --- | ---: | ---: | ---: |
| GPUHub-A | 35.0546 | 73.4316 | 0.066461 |
| GPUHub-B | 29.9967 | 59.7098 | 0.066619 |
| mean | 32.5257 | 66.5707 | 0.066540 |

Each server produced 480 ordered events. Partial defer, stale-revision abstain and overlap-final abstain were all 1.0. Receipt order was strict and no advice authorized execution.

This is a file-backed streaming proxy. It does not measure live microphone capture, AEC, device scheduling, transport jitter or production policy behavior.
