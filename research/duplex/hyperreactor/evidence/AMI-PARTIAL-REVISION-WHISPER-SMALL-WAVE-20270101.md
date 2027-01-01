# AMI Whisper-small partial and revision wave

Both GPUHub servers trained the same frozen Whisper-small plus DistilBERT head on AMI prefixes at 35%, 70% and 100%. The replay kept Trigger lifecycle checks alongside the quality metrics.

| server | non-overlap accuracy | macro-F1 | selective coverage | decoder+head p50 (ms) | decoder+head p95 (ms) | head p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | 0.775000 | 0.774859 | 0.925000 | 78.021866 | 131.428586 | 0.063956 |
| GPUHub-B | 0.700000 | 0.699248 | 0.950000 | 90.187756 | 153.438528 | 0.063924 |

Mean non-overlap accuracy was 0.737500 versus 0.675000 for the selected Whisper-tiny retry2 comparison. The improvement comes with a decoder-plus-head p95 increase from 67.923 ms to 142.434 ms. This creates a quality/latency Pareto candidate for Harness comparison, rather than a universal default.

Partial inputs deferred at rate 1.0, stale revisions abstained at rate 1.0, annotated overlap abstained at rate 1.0, and receipt order remained strict. No event authorized execution or invoked an effect. AMI labels remain query/none only, and the source audio stays private.

