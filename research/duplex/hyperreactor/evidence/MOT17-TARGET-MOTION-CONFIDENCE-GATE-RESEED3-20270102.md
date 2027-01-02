# MOT17 target-motion confidence gate reseed3 (2027-01-02)

Status: **diagnostic / negative control**. Seeds 261 and 262 do not improve constant velocity. At threshold >=0.50 the gate has zero model fraction and defers entirely to constant velocity. Thresholds 0.30 and 0.40 remain worse on aggregate. The target_presence_probe is advisory-only.

Contract: `execution_authorized=false`, `effect_invoked=false`, strict receipt ordering, and abstention on stale or low-confidence input. Ground-truth crops and oracle track boxes leave detector proposal and association errors unmeasured. This checkpoint is retained for diagnostic replay and is not a default model.

Checkpoints:

- `mot17-target-motion-confidence-gate-reseed3-gpuhub-a-20270102.pt` (seed 261, 175677 bytes, SHA-256 `5ec96812d5329dfcdb640c2e2dcb286f3629a18779e6a9e8eb4d0bc65922c701`)
- `mot17-target-motion-confidence-gate-reseed3-gpuhub-b-20270102.pt` (seed 262, 175677 bytes, SHA-256 `ec99c7be067063bef67bfedfff93e30b4e9345883415ef4cfb4b46cb6c8fdc69`)
