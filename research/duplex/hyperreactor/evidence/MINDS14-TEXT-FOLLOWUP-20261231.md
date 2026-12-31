# MINDs14 text-head follow-up - 2026-12-31

Two independent GPUHUB runs trained an MLP head over frozen `distilbert/distilbert-base-multilingual-cased` features from the licensed public PolyAI MINDs14 zh-CN transcription subset. The original 14 intent labels are retained. No label is mapped to HyperReactor stop, redirect, query or none.

| seed | resource | accuracy | macro-F1 | head-only p95 (ms) | checkpoint SHA-256 |
| ---: | --- | ---: | ---: | ---: | --- |
| 45 | GPUHUB-A GPU0 | 0.910891 | 0.904961 | 0.100820 | `64521f2c5f82e73e0575515d693efac3f275f6bad344360b220cef198f380ce8` |
| 46 | GPUHUB-B GPU0 | 0.950495 | 0.949697 | 0.134704 | `a8f6c61d23bc9f3df713d6ba17092f55379bbd0cc3a1a9704e95187fc0872c29` |
| mean | - | 0.930693 | 0.927329 | 0.117762 | - |
| sample stddev | - | 0.028004 | 0.031633 | 0.023960 | - |

Data SHA-256 is `cea0246e1a54afe5a3ab9d9542baa53c7cb45fc8f4e28e7872ebafefb25ba99d` for both runs. Queue revision 229 has digest `19882ad8a39c70108da76cb6d810f5ee9d1e920f7a416ed21a8d773bb74499ea`, 0 active leases, and audit sequence 1-249. Both GPUHUB temporary directories were removed and verified clean after collection.

This is generic single-language banking-intent text evidence. It does not establish the HyperReactor four-label decision model, live ASR behavior, revision/overlap handling, or device effects.

