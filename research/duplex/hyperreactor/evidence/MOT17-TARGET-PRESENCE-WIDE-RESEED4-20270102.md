# MOT17 target-presence wide reseed4 (2027-01-02)

Status: **diagnostic / negative control**. Seeds 371/372 are materially unstable. Mean focal accuracy is **0.952732**, F1 **0.927093**, AUROC **0.989228**, head-only p95 **0.272686 ms**, all worse than reseed3. Seed 371 reaches 0.969526 accuracy and 0.954556 F1, while seed 372 falls to 0.935938 accuracy and 0.899630 F1. The cross-seed spread disqualifies this wave from default promotion.

The pair remains oracle-box and effect-free with `execution_authorized=false`, `effect_invoked=false`, strict receipt ordering and abstention on partial, stale, cancelled, low-visibility or low-confidence input.

Checkpoints:

- `mot17-target-presence-wide-reseed4-gpuhub-a-20270102.pt` (seed 371, 123321 bytes, SHA-256 `836c491594f1e7b40e13a22c09a209bce66dbc1cc8e069aec770e3b2427b0450`)\n- `mot17-target-presence-wide-reseed4-gpuhub-b-20270102.pt` (seed 372, 123321 bytes, SHA-256 `ccbec258119630c320ebb88e3f9b54f2daa0e1faadbbbb798d82ab0d33437041`)\n