# Real-speech MINDs14 audio follow-up - 2026-12-31

Two independent GPUHUB runs trained an MLP head over frozen `openai/whisper-small` features from the licensed public PolyAI MINDs14 zh-CN audio subset. The original 14 intent labels are retained. No label is mapped to HyperReactor stop, redirect, query or none.

| seed | resource | accuracy | macro-F1 | head-only p95 (ms) | checkpoint SHA-256 |
| ---: | --- | ---: | ---: | ---: | --- |
| 45 | GPUHUB-A GPU0 | 0.712871 | 0.715372 | 0.184028 | `438ca37c70322f00a222ffc3d98bbadd82647b44630b9bfaae19ff66a3d491d9` |
| 46 | GPUHUB-B GPU0 | 0.722772 | 0.724625 | 0.188939 | `564c62d81095cdd404643ac8f31525bfe5312bfcb2ecf74815170fc5b3728119` |
| mean | - | 0.717822 | 0.719998 | 0.186483 | - |
| sample stddev | - | 0.007001 | 0.006543 | 0.003473 | - |

Data SHA-256 is `cea0246e1a54afe5a3ab9d9542baa53c7cb45fc8f4e28e7872ebafefb25ba99d` for both runs. Queue revision 223 has digest `d056a9e5e8c3a81a6efd88b65ea81c81e37e715e481c958017a0c44c0489f2a1`, 0 active leases, and audit sequence 1-243. Both GPUHUB temporary directories were removed and verified clean after collection.

This is real speech evidence for a generic single-language banking task. It does not establish microphone quality, live ASR, partial or revised transcripts, overlap or interruption behavior, and it must remain advisory. The original 14-label task cannot be treated as a HyperReactor four-label decision model without independently authored mapped data and a separate validation gate.

