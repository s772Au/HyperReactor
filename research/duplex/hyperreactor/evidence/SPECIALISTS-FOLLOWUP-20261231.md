# Target and motion specialist follow-up · 2026-12-31

Two independent seeds were added to the existing synthetic specialist baselines.

| track | seed | resource | primary metrics |
| --- | ---: | --- | --- |
| target recognition | 31 | gpuhub-b/gpu1 | center MAE 0.039607, p95 0.082923, presence P/R 1.0/1.0 |
| target recognition | 41 | gpuhub-a/gpu0 | center MAE 0.035364, p95 0.083205, presence P/R 1.0/1.0 |
| motion prediction | 37 | gpuhub-b/gpu1 | model MAE 0.762816 px, p95 1.658543 px, constant-velocity MAE 2.076774 px |
| motion prediction | 43 | gpuhub-b/gpu0 | model MAE 0.779850 px, p95 1.710705 px, constant-velocity MAE 2.170220 px |

Both networks remain advisory. Target coordinates are observations only. Motion forecasts require fresh observations and cannot authorize a device effect. The fixtures are synthetic bright-square scenes and synthetic constant-acceleration tracks, so they do not establish real camera geometry, occlusion handling or deployment behavior.

