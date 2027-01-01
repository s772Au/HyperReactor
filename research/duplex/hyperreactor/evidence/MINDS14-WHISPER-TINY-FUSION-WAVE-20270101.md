# MINDs14 Whisper-tiny audio-text fusion comparison · 2027-01-01

This record summarizes a private two-server comparison on the same 101-row MINDs14 zh-CN holdout used by the Whisper-small paired replay. Each server froze a Whisper-tiny audio encoder and a multilingual DistilBERT transcription encoder, then trained only a fusion MLP. The original 14 generic banking labels remain unchanged.

| server | seed | accuracy | macro-F1 | fusion head p95 (ms) |
| --- | ---: | ---: | ---: | ---: |
| GPUHub-A | 91 | 0.891089 | 0.888070 | 0.126956 |
| GPUHub-B | 92 | 0.920792 | 0.911338 | 0.170060 |

Mean accuracy was 0.905941 and mean macro-F1 was 0.899704. The existing Whisper-small paired replay reached 0.910891 on the same holdout. The tiny audio encoder therefore remains a lightweight comparison and is not promoted over the Whisper-small baseline.

The Trigger replay returned `defer` for partial input, `suggestion` for a current candidate and five abstentions for stale, expired, revoked, cancelled and low-confidence cases. Receipt order was strict and every record kept `execution_authorized=false` and `effect_invoked=false`.

## Boundary

This is a generic banking benchmark. Its labels are not HyperReactor policy labels. The comparison excludes microphone capture, streaming ASR, AEC, queue contention, device I/O and Host acknowledgement. Raw audio and checkpoints remain private.
