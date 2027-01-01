# Specialist observations and Host runtime replay

This note records the boundary between local specialist inference and the HyperReactor Host runtime.

## Dual GPUHub envelope replay

Detector, OCR and motion evidence from GPUHub-A and GPUHub-B were passed through the effect-free `hyperreactor.trigger.specialist-observation/1` envelope.

Each server produced three current `suggestion` records and three lifecycle `abstain` records. The abstentions covered stale input revision, revoked observation grant and cancelled observation. All records preserved source, kind, model revision, input revision, observation timestamp and payload digest. Every record kept `execution_authorized=false`.

The replay is advisory. It does not authorize coordinates, a device action or a downstream permission.

## Host and ProgramCtx runtime checks

The current `main` runtime was verified from commit `69c9d6bdf1e4f1a8affecfeaee54005ebbb10d4a`.

The existing Host/ProgramCtx tests passed for the following boundary cases.

- Five `program_device_receipts_` tests passed. They cover reverse waits without event history, cancellation without fabricated results, refusal and host-output exclusion, cross-round ticket isolation and typed act replies.
- Three `program_voice_indication` tests passed. They cover expired frame evidence, stale-scene rejection without consuming the sequence, stop failsafe, accepted voice rounds and refusal without `SIGNAL` rights.

These runtime checks keep Host rights, receipts and emergency stop authoritative. A specialist result may suggest or abstain, while it cannot bypass the Host lifecycle.

The replay uses synthetic specialist fixtures and does not claim production screenshot, camera, microphone or actuator accuracy.

## Rust Host-side validation

The kernel now exposes `host::specialist_observation::advise`. It validates the same schema, provenance, freshness, confidence, revocation and cancellation rules before returning an effect-free `suggestion`, `defer` or `abstain` record. The function sets `execution_authorized=false` and never creates a device action or receipt. Its unit tests cover lifecycle precedence, late observations, malformed provenance and serde round trips.

