# AMI Whisper-small mildbalanced real-head wave (2027-01-01)

This dual-GPUHub wave uses the fixed AMI meeting split with fixed 1.5x query class weight. Overlap remains forced to abstain and `execution_authorized=false`.

Against the previous Whisper-small v4 mean, accuracy moved from **0.784615** to **0.794872**, macro-F1 from **0.767207** to **0.778510**, non-overlap accuracy from **0.760000** to **0.773333**, and head p95 from **0.141606 ms** to **0.134404 ms**.

| GPUHub | accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage | head p95 | SHA-256 |
|---|---:|---:|---:|---:|---:|---:|---|
| gpuhub-a | 0.784615 | 0.767435 | 0.760000 | 0.800000 | 0.866667 | 0.157550 ms | `69daeffa2aa6f9c9e98fee7bbb6efcc651bb068c3fda7fcc76af98340638062b` |
| gpuhub-b | 0.805128 | 0.789584 | 0.786667 | 0.804688 | 0.853333 | 0.111258 ms | `57f2df6fd3f18da09f579662c863edfaa0c2e401c67bf9de4e06b409d8ff8777` |

The model is an advisory candidate only. Raw AMI audio remains private.

