# Speech Commands Whisper-small compact96 wave

A two-GPUHub speaker-disjoint ten-label experiment reduced the frozen Whisper-small MLP head from 256 to 96 hidden units.

| server | accuracy | macro-F1 | head p95 ms | checkpoint bytes |
| --- | ---: | ---: | ---: | ---: |
| gpuhub-a | 0.960912 | 0.962207 | 0.160412 | 308361 |
| gpuhub-b | 0.977199 | 0.977347 | 0.115813 | 308361 |

Mean accuracy is 0.969055 and mean macro-F1 is 0.969777. Mean head p95 is 0.138112 ms versus 0.154144 ms for the 256-unit Whisper-small head. Checkpoints are 308,361 bytes each versus 806,921 bytes, a 61.8% storage reduction. This is an advisory latency/footprint Pareto candidate with a small quality decline.

The source labels remain outside the HyperReactor four-way policy mapping. Trigger replay is effect-free with execution_authorized=false.
