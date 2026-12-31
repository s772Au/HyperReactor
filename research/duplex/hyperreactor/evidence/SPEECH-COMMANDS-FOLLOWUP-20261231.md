# Google Speech Commands follow-up · 2026-12-31

## Scope

This is a four-seed GPUHub follow-up on the CC-BY-4.0 Google Speech Commands v0.02 dataset. It uses frozen Whisper-small encoder features and a small MLP head. Source keyword labels remain unchanged. The head is an advisory speech specialist and does not grant Trigger or HyperReactor execution authority.

## Reproducibility

- Remote main at launch: `22abcfd207c832496ebb1c2bf9b9cea3bebaa25c`
- Dataset train rows: 14,142. Validation rows: 9,982. Selected labels: `down`, `eight`, `bed`, `bird`, `cat`, `dog`, `backward`
- Train rows used per seed: 4,900. Validation rows: 1,648. Speaker overlap per seed: 0
- Train SHA-256: `3104193b88158e7f507ecedd249283b1bfacd23bc84fde2d424df86bb9ca6279`
- Validation SHA-256: `06683ef0761319a415ee516939c64b9b7a20be0b6bb17ce8d2b6e36abe373a46`
- Combined data digest: `4506ad4c34b4161dcf18832d0f2934fd641f5a6a0614845dc4156e4d6d884079`
- Queue after release: revision 241, digest `5cbfe98b4ed8f54ef0ddc35119668510088a0986ec852e763a015dda18064364`, leases 0, audit through 269
- GPU assignments: seed 53 `gpuhub-a/gpu0`, seed 54 `gpuhub-b/gpu0`, seed 55 `gpuhub-a/gpu1`, seed 56 `gpuhub-b/gpu1`

## Results

| seed | accuracy | macro-F1 | head-only p95 ms | train s | checkpoint SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| 53 | 0.973908 | 0.971882 | 0.077747 | 99.59 | `ecb9cf0977bcb868e17409b085ef49731ad2b058b0675791de66aaaf17fd6000` |
| 54 | 0.966626 | 0.962076 | 0.077434 | 103.56 | `73da5533818f6eeac4891f091fd01ad6d2fa529791a284281962c09097a916fa` |
| 55 | 0.976335 | 0.973084 | 0.121060 | 104.91 | `d1135c0e79d3b5a9299b5c726b3ce07f7cd76fdad7b55ab9b60fa8538ec3de9c` |
| 56 | 0.977549 | 0.975176 | 0.117059 | 103.24 | `c318723ad6d910b6731658ad070fbe38f38b33af3b5e7653f4ee436aec894ca6` |

Mean accuracy is `0.973604` with sample standard deviation `0.004892`. Mean macro-F1 is `0.970554` with sample standard deviation `0.005814`. Mean head-only p95 is `0.098325 ms`, with maximum `0.121060 ms`.

## Promotion boundary

The result confirms a repeatable frozen-feature keyword head under a speaker-disjoint split. It does not establish conversational intent, multilingual coverage, full-duplex interruption behavior, echo robustness, or end-to-end audio latency. No label is mapped to HyperReactor's four decision classes. A future promotion run still needs independently authored partial and revised transcripts, overlap, echo, interruption and Host receipt replay.

Raw audio, private checkpoints and provider credentials remain outside the repository.

