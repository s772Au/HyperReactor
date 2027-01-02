# MOT17 target-presence wide reseed3 (2027-01-02)

Status: **advisory candidate**. Seeds 361/362 use the focal target-presence head. Mean accuracy is **0.963090**, F1 **0.944871**, AUROC **0.993796**, and head-only p95 **0.266479 ms**. Relative to reseed2 (351/352), quality rises slightly while p95 latency falls from 0.279043 ms to 0.266479 ms.

The pair is evaluated on oracle-box crops and remains effect-free with `execution_authorized=false`, `effect_invoked=false`, strict receipt ordering and abstention on partial, stale, cancelled, low-visibility or low-confidence input. This is an advisory target-presence head, not a full-frame detector.

Checkpoints:

- `mot17-target-presence-wide-reseed3-gpuhub-a-20270102.pt` (seed 361, 123321 bytes, SHA-256 `bd59c5df09c98125c5dcc9ff9a2b90eeaa0f68fdbfaa0110f8ddc4e408d44407`)\n- `mot17-target-presence-wide-reseed3-gpuhub-b-20270102.pt` (seed 362, 123321 bytes, SHA-256 `091c4cc7943c14189c0365117a0fb7fd9db4e5b2ec5c3c15f11eabcd0e53b948`)\n