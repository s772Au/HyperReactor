# Paired duplex replay - 2026-12-31

One deterministic event stream was sent through the rule, ASR-to-text, direct-audio and fusion adapters. The audio channel is a synthetic intent label and the ASR channel contains a controlled error on one stop event.

| path | statuses | suggestion accuracy | missed stops | false interruptions | missed redirects | wrong redirects | wall p95 us |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| rule_fastpath | `{'defer': 3, 'suggestion': 4, 'abstain': 4}` | 1.0 | 1 | 0 | 2 | 0 | 18.500 |
| asr_text | `{'defer': 3, 'suggestion': 3, 'abstain': 5}` | 1.0 | 2 | 0 | 2 | 0 | 6.900 |
| direct_audio | `{'defer': 3, 'suggestion': 5, 'abstain': 3}` | 1.0 | 1 | 0 | 2 | 0 | 5.000 |
| fusion | `{'defer': 3, 'suggestion': 3, 'abstain': 5}` | 1.0 | 2 | 0 | 2 | 0 | 7.800 |

Receipt order is `queued, finalized, rejected` for the stop revision, `queued, finalized` for the redirect revision, and `finalized` for each standalone event. The replay matched this order for every path.

The fusion path abstains on disagreement, stale revisions, overlap and echo. A final clean candidate remains an advisory suggestion and never authorizes execution.

This is a deterministic contract replay. Its latency column uses fixed ingress-to-advice budgets for path comparison and the wall-clock value only covers local Python adapter calls. It provides no live microphone, ASR, overlap, echo, device or network evidence.

