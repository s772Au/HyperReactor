# SLUE-HVB calibrated-small retry3 seeds 213/214 (2027-01-02)

Status: **advisory candidate**. Mean all accuracy is 0.954167, macro-F1 0.954160, non-overlap accuracy 0.974227, selective accuracy 0.983691 at coverage 0.948454, with head-only p95 0.165804 ms. Compared with hidden-128 robust-small (0.950000/0.949986/0.978610/0.969072/0.153156 ms and 803,145 bytes), this gains quality and adds 0.012648 ms p95 plus 393,984 bytes per checkpoint.

Per-seed calibration thresholds diverge at 0.85 (seed 213) and 0.70 (seed 214), with selective accuracies 0.983425/0.983957 and coverages 0.932990/0.963918. Query/none labels, overlap abstention, partial defer and stale/cancelled/low-confidence abstention remain enforced. `execution_authorized=false`, `effect_invoked=false`.

Checkpoints:

- `hvb-asr-calibrated-small-retry3-seed213-gpuhub-a-20270102.pt` (seed 213, 1197129 bytes, SHA-256 `403aff777a7b8885dd2b1e54122bf7a5e7415fa492846136ab34c5e5c07b0262`)\n- `hvb-asr-calibrated-small-retry3-seed214-gpuhub-b-20270102.pt` (seed 214, 1197129 bytes, SHA-256 `5b4921caad16564b557ea6f2832ab0386d21a2241f0d26dd2b2af594283b6819`)\n