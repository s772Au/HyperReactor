# AMI hidden-96 label-smoothed fusion wave

A smaller AMI fusion head was trained with frozen Whisper-small and multilingual DistilBERT encoders. The head uses `LayerNorm -> Linear(1536,96) -> GELU -> Dropout(.15) -> Linear(96,2)`, unit class weights and label smoothing 0.08.

| resource | all accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 | checkpoint |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.774359 | 0.753278 | 0.753333 | 0.798450 | 0.860000 | 0.091535 ms | 606,153 B |
| GPUHub-B | 0.758974 | 0.737310 | 0.740000 | 0.792308 | 0.866667 | 0.144336 ms | 606,153 B |

Mean accuracy is 0.766667, below the existing 192-unit AMI mean of 0.784615. Mean head p95 is 0.117936 ms versus 0.141606 ms, and checkpoint size is about 49.4% smaller. This is a diagnostic footprint/latency comparison, not an active candidate.

SHA-256 values are `fcaf4869450a2fc93350695342228c371e3a24d961024e0a9fc5664b88a2d5b2` and `ea9494792e5ff4136264115fe3bbbc67a8ed4d3f93fc5cf628a31296712ac19b`.

The head keeps query/none semantics, overlap abstention and `execution_authorized=false`/`effect_invoked=false`. This head-only wave did not run a separate Trigger replay, so receipt-order behavior is unmeasured here. It does not establish streaming microphone behavior or Host effect authority.
