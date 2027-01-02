# Curated checkpoint archive wave · 2027-01-02

This wave adds 6 previously unlisted non-empty checkpoints (1,624,622 bytes) to the public bundle. The updated manifest has 164 entries totaling 86,076,432 bytes. All six files are small head or adapter artifacts.

| Model | Seeds | Size each | Review | Evidence |
| --- | ---: | ---: | --- | --- |
| MINDs14 frozen fusion hidden128 baseline | 2 | 809,289 B | diagnostic | lower-quality baseline retained for regression |
| MOT17 detector-proposal motion | 2 | 1,639 B | diagnostic | zero valid windows, deferred history |
| MOT17 velocity-smoothing gate | 2 | 1,383 B | advisory-candidate | ADE/FDE improve versus constant velocity, p95 caveat |

## Contract and provenance

Every checkpoint is effect-free. Trigger replay keeps `execution_authorized=false`, uses `suggestion` for complete observations, `defer` for partial observations and `abstain` for stale, cancelled or low-confidence observations. The detector-proposal wave records `windows=0`, so it is retained only as a diagnostic artifact. The velocity gate uses oracle track centers on one MOT17 sequence and remains an advisory comparison.

The four 77,840,677-byte Faster-RCNN snapshots are intentionally excluded from this small public bundle. They remain in the private GPUHub artifact store and are recorded in the JSON evidence as a separate large-model candidate.

Full per-file hashes and metrics are in `CURATED-CHECKPOINT-ARCHIVE-20270102.json`.
