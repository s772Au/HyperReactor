# Full-frame detector regions adapter

The public detector contract accepts normalized boxes through `detector_regions.py`. Each region has `x1`, `y1`, `x2`, `y2` and `score` in [0,1], with an optional bounded UTF-8 label. Empty detections are valid for a complete frame. The adapter caps a payload at 256 regions, rejects non-finite values and zero-area boxes, canonicalizes the list, and computes the SHA-256 digest carried by the specialist observation envelope.

`observe_detector_regions` delegates revision, age, cancellation, revocation and confidence checks to `specialist_observation_adapter.observe`. Its result is still a suggestion or typed refusal with `execution_authorized: false`. The helper does not convert normalized regions into screen coordinates, call a device, mutate a grant or send a provider request.

This closes the serialization boundary between a local full-frame detector and the existing Trigger lifecycle. Detector quality, proposal recall, association and calibration remain separate evaluation questions. The adapter tests are offline and effect-free.
