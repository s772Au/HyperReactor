# Speech Commands trigger-adjacent negative wave · 2026-12-31

The requested ten-label run used the bounded `speech-train.parquet` already staged on GPUHub. Inspection showed that this training shard contained seven labels only: `down`, `eight`, `bed`, `bird`, `cat`, `dog`, and `backward`. The ten requested trigger-adjacent labels therefore left only `down` in the training rows.

All four seeds converged to the same degenerate classifier that predicted `down` for every validation example. Accuracy was `0.101809` and macro-F1 was `0.018480` for every seed. The result is recorded as a failed, non-improving run. Its checkpoints are excluded from promotion and no model mapping was added.

The resource queue released all four leases cleanly at revision 253 with digest `be288bd5a60f7f0e50a7802afbfe474b59858507a831465af3e5165a6491420c`.

To recover, a new speaker-disjoint ten-label split was built from the complete public validation shard, with source labels preserved and no speaker overlap. Corrected seeds 61–64 are running separately.

