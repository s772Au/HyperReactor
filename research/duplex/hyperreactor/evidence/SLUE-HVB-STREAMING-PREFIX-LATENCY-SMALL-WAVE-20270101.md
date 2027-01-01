# SLUE-HVB Whisper-small streaming-prefix proxy (2027-01-01)

The dual-server file-backed proxy uses the Whisper-small partial-revision fusion head on 80 balanced validation rows and five prefix ratios. It is an offline lifecycle probe.

| GPUHub | p50 decoder+head | p95 decoder+head | head-only p95 | partial defer | stale abstain | overlap abstain | receipt order |
|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | 72.364143 ms | 131.518969 ms | 0.064759 ms | 1.0 | 1.0 | 1.0 | True |
| gpuhub-b | 78.116762 ms | 142.203072 ms | 0.065368 ms | 1.0 | 1.0 | 1.0 | True |

Both runs kept every output advisory with `execution_authorized=false`. The proxy does not claim microphone, AEC, transport or live endpoint coverage.

