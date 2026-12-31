# Trigger adapter stress replay - 2026-12-31

This deterministic, effect-free replay exercises partial, revision, conflict and interrupt-shaped inputs through the existing fusion adapter contract. It does not connect to automatic execution.

| case | kind | status | reason | execution authorized |
| --- | --- | --- | --- | --- |
| partial_redirect | partial | defer | partial transcript is not a final input | False |
| stale_revision_stop | revision | abstain | input revision is stale | False |
| current_revision_query | revision | suggestion | candidate | False |
| audio_text_conflict | conflict | abstain | text and audio candidates conflict | False |
| interrupt_stop_candidate | interrupt | suggestion | candidate | False |
| interrupt_stop_stale | interrupt_revision | abstain | input revision is stale | False |
| low_confidence_redirect | threshold | abstain | confidence below advisory threshold | False |

Counts are `{'defer': 1, 'abstain': 4, 'suggestion': 2}` across 7 cases. Every result has `execution_authorized=false`, and `auto_execution_invoked=false`. A current final stop is recorded only as an advisory suggestion. The trusted Host must still perform its own Stop, cancellation, freshness and receipt handling.

This is a deterministic contract replay. It does not establish microphone, ASR, overlap, latency, network-loss or device-effect behavior.

