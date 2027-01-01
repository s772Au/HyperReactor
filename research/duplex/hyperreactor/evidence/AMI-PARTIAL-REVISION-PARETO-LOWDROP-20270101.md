# AMI partial/revision low-dropout comparison - 2027-01-01

A two-server AMI prefix/revision run compared a lower-dropout, lower-learning-rate head without label smoothing against the existing partial/revision head. Whisper-tiny and multilingual DistilBERT stayed frozen. Each validation utterance produced 35%, 70% and 100% prefix events plus a stale revision probe.

| server | non-overlap accuracy | macro-F1 | selective coverage | decoder+head p95 | head p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.675000 | 0.669841 | 0.950000 | 69.503479 ms | 0.062449 ms |
| GPUHub-B | 0.675000 | 0.669841 | 0.925000 | 72.717996 ms | 0.083607 ms |

The configuration did not improve the previous AMI partial/revision result. Partial defer, stale abstain, overlap abstain, strict receipt order and execution_authorized=false held on both servers. The checkpoints and source are retained as a negative control for Harness regression.
