# Speech Commands cleanup and hash verification - 2026-12-31

Both GPUHUB temporary directories were removed and verified clean after seeds 53-64. No trainer process remained, and both RTX 4090D cards sampled at 0% utilization with 1 MiB used memory.

| check | result |
| --- | --- |
| queue revision | 265 |
| queue digest | `be61de97e0d5bc4192dbf25ad5129cdfc1b3857a8a30ac9811fcf072281bd4d3` |
| active leases | 0 |
| audit sequence | 1-305 |
| speech task states | all 12 done, queued/running 0 |
| head seeds 53-56 data hash | `4506ad4c...d884079` consistent |
| negative seeds 57-60 data hash | `4506ad4c...d884079` consistent, degenerate down-only result |
| corrected seeds 61-64 data hash | `fe3315a7...cf92b8` consistent |
| checkpoint hashes | unique within each group and matched aggregate reports |

The 57-60 wave remains a documented negative result because its bounded train shard contained only `down` among the requested ten labels. Seeds61-64 use the corrected speaker-disjoint ten-label split and are the usable follow-up. No weights or raw audio are included in this public verification report.

