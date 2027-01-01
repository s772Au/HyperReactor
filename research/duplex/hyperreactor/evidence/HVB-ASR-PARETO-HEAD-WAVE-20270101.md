# SLUE-HVB ASR head Pareto wave · 2027-01-01

Two GPUHub RTX 4090D runs compared three small-head configurations over the same frozen Whisper-tiny decoder transcripts and frozen multilingual DistilBERT text embeddings. The source is SLUE-HVB under CC BY 4.0. The head remains query/none only, and overlap, stale, cancelled and low-confidence cases stay effect-free abstentions.

| server | selected variant | all accuracy | non-overlap accuracy | selective accuracy @ 0.70 | coverage @ 0.70 | head p95 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| GPUHub-A | baseline | 0.912500 | 0.922680 | 0.940541 | 0.953608 | 0.202195 ms |
| GPUHub-B | balanced | 0.925000 | 0.938144 | 0.942408 | 0.984536 | 0.132612 ms |

The threshold grid exposed a useful Pareto tradeoff. GPUHub-A reached 0.954802 selective accuracy at 0.912371 coverage with threshold 0.85, and GPUHub-B reached 0.955801 at 0.932990 coverage for its baseline variant at threshold 0.85. These values are exploratory dev-set comparisons and do not promote a default policy head. The selected checkpoints and all three variant metrics are available in the machine-readable evidence JSON and the checkpoint manifest.

The run generated two small checkpoints. They are advisory artifacts for Harness replay. The public source is `hvb_asr_pareto_head.py`. It keeps the encoders frozen and trains only a small fusion head. No source act maps to HyperReactor stop or redirect, and every result keeps `execution_authorized=false`.
