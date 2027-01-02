# MOT17 optical-flow reseed diagnostic wave (2027-01-02)

This independent two-GPUHub wave reruns the Farneback detector-region optical-flow specialist with seeds 321 and 322. Calibrated flow improves raw flow locally, but remains worse than constant velocity on the oracle aggregate. Trigger replay has strict receipt ordering with `execution_authorized=false` and `effect_invoked=false`.

| GPUHub | seed | calibrated ADE | CV ADE | calibrated FDE | CV FDE | calibrated p95 FDE | CV p95 FDE | calibrated head p95 | bytes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| A | 321 | 3.294399 | 1.288644 | 5.143860 | 2.128255 | 17.915924 | 7.566373 | 0.181319 ms | 183,079 |
| B | 322 | 3.516939 | 1.288644 | 5.491693 | 2.128255 | 18.206268 | 7.566373 | 0.176751 ms | 183,079 |
| mean | — | **3.405669** | **1.288644** | **5.317777** | **2.128255** | **18.061096** | **7.566373** | **0.179035 ms** | **183,079** |

The calibrated flow deltas versus constant velocity are +2.117025 ADE, +3.189523 FDE and +10.494723 p95 FDE. Both checkpoints are marked `negative-control` diagnostic artifacts.

This remains a one-sequence, downsampled detector-region comparison. It does not establish detector recall, association, camera calibration or physical capture. Checkpoint SHA-256 values are `8d6d50263ee622281a256c7d9ff37c84a92f61ab88a2b81857ab680528d747ca` and `148842044386478efb189d90ea777c3521b9f6d94519ec1ac18fe2695d50e346`.

The machine-readable result is [mot17-optical-flow-reseed2-20270102.json](mot17-optical-flow-reseed2-20270102.json).
