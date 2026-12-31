# MINDs14 fusion follow-up · 2026-12-31

Three independent split seeds were run after the first two seeds. The same local licensed 502-row PolyAI MINDs14 zh-CN paired audio/transcription file was used for every run (`data_sha256=cea0246e1a54afe5a3ab9d9542baa53c7cb45fc8f4e28e7872ebafefb25ba99d`).

| seed | resource | accuracy | macro-F1 | head-only p95 (ms) | train (s) | checkpoint SHA |
| ---: | --- | ---: | ---: | ---: | ---: | --- |
| 45 | gpuhub-a/gpu0 | 0.910891 | 0.901803 | 0.154387 | 44.95 | `2cbe8ea5c3f0d41f2e1f345d699c057ed6af5d548fbfefd96d4334241fa6da03` |
| 46 | gpuhub-b/gpu0 | 0.960396 | 0.960391 | 0.099300 | 23.93 | `b7dab178656e4a74219a952d341f702c04d7e80b12a815ca0e845a2e7f56c0b3` |
| 47 | gpuhub-b/gpu1 | 0.950495 | 0.956916 | 0.184781 | 25.39 | `d00eab2a82383217879faee2025b036d51e05ca457484b0b408e2484f66ae3b2` |

Mean accuracy is 0.940594 with sample standard deviation 0.026196. Mean macro-F1 is 0.939703 with sample standard deviation 0.032869. The seed spread is material, so the highest single seed is not a promotion criterion.

This remains a generic banking-intent specialist. It is not trained on HyperReactor stop, redirect, query or none labels. The three runs do not establish microphone input, ASR quality, speaker overlap, revised partial transcripts, interruption behavior, or device authority. The structured record is [`minds14-fusion-followup-seeds45-47.json`](artifacts/minds14-fusion-followup-seeds45-47.json).


