# SLUE-HVB robust-small hidden-128 temperature calibration retry2

This two-GPUHub wave uses frozen Whisper-small and multilingual DistilBERT encoders with a trainable hidden-128 query/none head. Seeds 601 and 602 select a scalar temperature of 0.5 on train logits only, then evaluate untouched validation rows. It is retained as a **negative-control diagnostic** against the existing hidden-128 robust-small candidate because all-row quality regresses while selective coverage and head latency improve.

| seed | all accuracy | macro-F1 | non-overlap accuracy | selective accuracy | coverage over non-overlap | p95 head ms | temperature | checkpoint bytes | SHA-256 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 601 | 0.937500 | 0.937490 | 0.958763 | 0.978836 | 0.974227 | 0.095241 | 0.5 | 803,145 | `caf5d87e179b2f1e39e9f104609dd626f575259f87134da676b73b4db0379eb5` |
| 602 | 0.937500 | 0.937447 | 0.963918 | 0.979058 | 0.984536 | 0.091088 | 0.5 | 803,145 | `7911915363930419782adce121e975882dd7aab96b77d50e80e8846508f38f6c` |
| mean | 0.937500 | 0.937469 | 0.961340 | 0.978947 | 0.979381 | 0.093165 |  | 803,145 |  |

The prior hidden-128 robust-small wave averaged 0.950000 accuracy, 0.949986 macro-F1, 0.978610 selective accuracy, 0.963918 coverage and 0.153156 ms p95. The retry loses 1.25 percentage points of all-row accuracy and macro-F1, while improving coverage by about 1.55 points and reducing head p95 by about 39%. It is not a production default.

Trigger replay is explicit and effect-free. `defer` covers partial prefixes, overlap rows are forced to `abstain`, and a stale revision case is refused. The evidence records `model_revision`, `input_revision`, `captured_at_us`, `valid_until_us`, partial-defer and abstain/refusal counters, strict receipt ordering, and null queue/host-ack latency with `latency_status=unmeasured in offline GPUHub replay`. `execution_authorized=false` and `effect_invoked=false`.

Artifacts

- Aggregate `SLUE-HVB-ASR-ROBUST-SMALL-HIDDEN128-TEMPCAL-RETRY2-WAVE-20270102.json`
- Evidence `SLUE-HVB-ASR-ROBUST-SMALL-HIDDEN128-TEMPCAL-RETRY2-EVIDENCE-20270102.json`
- Source `hvb_asr_robust_head_hidden128_tempcal.py`
- Runner `run_hvb_asr_robust_small_hidden128_tempcal_wave.py`
- Checkpoints under the matching artifact directory
