# AMI hidden-128 temperature-calibrated held-out wave

This two-server wave trains a 128-unit Whisper-small plus multilingual DistilBERT fusion head on ES2008a, fits one scalar temperature and a confidence threshold on the disjoint IS1000a meeting, then evaluates once on the held-out ES2008b meeting. The head uses `LayerNorm -> Linear(1536,128) -> GELU -> Dropout(.10) -> Linear(128,2)` with label smoothing 0.02.

| resource | held-out accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | threshold | temperature | head p95 | checkpoint |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHUB-A | 0.784615 | 0.761252 | 0.753333 | 0.851852 | 0.360000 | 0.95 | 1.590492 | 0.150445 ms | 803,209 B |
| GPUHUB-B | 0.800000 | 0.782023 | 0.766667 | 0.872727 | 0.366667 | 0.95 | 1.482437 | 0.123523 ms | 803,209 B |

The two-server mean held-out accuracy is **0.792308** and mean non-overlap accuracy is **0.760000**. Mean selective accuracy reaches **0.862290** at only **0.363333** non-overlap coverage because calibration selected threshold 0.95. Mean head p95 is **0.136984 ms** and each checkpoint is 803,209 B.

Against the existing 192-unit AMI head on the same ES2008b evaluation meeting, mean accuracy is 0.802564, non-overlap accuracy 0.780000, selective accuracy 0.806475 at 0.896667 coverage, and head p95 0.145911 ms. Against hidden96 label smoothing, this wave has higher held-out quality and selective precision but larger footprint and much lower coverage. The conservative train/calibration/evaluation split also gives this wave less training data than the baseline. It is therefore published as a **diagnostic high-precision/low-coverage comparison**, not an active or advisory candidate.

The adapter preserves query/none semantics, overlap abstention and `execution_authorized=false`/`effect_invoked=false`. This head-only wave did not run a separate Trigger replay, so receipt-order behavior is unmeasured. It does not establish microphone streaming, interruption handling, policy-label accuracy or Host effect authority.

Checkpoint SHA-256 values are `6ae00cb53bd80355b3c3c0458bca727c5ab3850983f1b235d982a19df8fb326d` and `5f04a2312136bd40f3169960227190d6035369eaa063bc81202cd12d077dc338`.
