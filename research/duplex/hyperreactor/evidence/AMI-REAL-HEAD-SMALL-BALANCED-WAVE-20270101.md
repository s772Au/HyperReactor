# AMI Whisper-small balanced real-head wave (2027-01-01)

This dual-GPUHub wave uses the fixed AMI meeting split with inverse-frequency class weighting. Overlap remains forced to abstain and `execution_authorized=false`.

Against the previous Whisper-small v4 mean, accuracy moved from **0.784615** to **0.782051**, macro-F1 from **0.767207** to **0.766679**, non-overlap accuracy from **0.760000** to **0.756667**, and head p95 from **0.141606 ms** to **0.124757 ms**.

| GPUHub | accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 | SHA-256 |
|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | 0.800000 | 0.779085 | 0.773333 | 0.786260 | 0.873333 | 0.137725 ms | `3faccde03523d2651e1e1b676942c981fb6b2ab531ff3a666d42cb24a4813694` |
| gpuhub-b | 0.764103 | 0.754274 | 0.740000 | 0.750000 | 0.880000 | 0.111790 ms | `84081a499a0be4727c2e1b748a886d56122a57a997cab85e430dde2bc7f456e2` |

The model is an advisory candidate only. Raw AMI audio remains private.

