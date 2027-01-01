# Speech Commands Whisper-tiny wave · 2027-01-01

This record summarizes a private two-server replay on a speaker-disjoint
Google Speech Commands v0.02 ten-label subset. Each server froze an
OpenAI Whisper-tiny encoder and trained only a small MLP head. Source labels
remain the original keywords.

| server | seed | accuracy | macro-F1 | head p95 (ms) | speaker overlap |
| --- | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 81 | 0.954397 | 0.954097 | 0.098235 | 0 |
| GPUHub-B | 82 | 0.951140 | 0.952088 | 0.074853 | 0 |

The mean accuracy was 0.952769 and mean macro-F1 was 0.953093. The
Whisper-tiny comparison is about 2.1 percentage points below the existing
Whisper-small ten-label mean of roughly 0.974, while the frozen-head p95 is
slightly lower. This is a lightweight deployment comparison, not a promotion
decision.

The Trigger replay covered a current complete suggestion, incomplete-input
defer, stale revision, expired observation, revoked grant, cancellation and
low-confidence abstention. Receipt order was strict, and every record kept
`execution_authorized=false` and `effect_invoked=false`.

## Boundary

The ten keyword labels are not HyperReactor's four policy labels. The run uses
frozen encoders and a bounded parquet split, so it does not validate streaming
ASR, microphone capture, AEC, natural interruptions, network transport or
device effects. Raw audio and checkpoints remain private. The model is
advisory-only.
