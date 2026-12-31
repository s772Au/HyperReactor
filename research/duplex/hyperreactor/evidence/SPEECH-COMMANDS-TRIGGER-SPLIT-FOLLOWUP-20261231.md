# Speech Commands trigger-adjacent split follow-up · 2026-12-31

## Scope

This four-seed GPUHub run covers the ten conventional Speech Commands labels `yes`, `no`, `up`, `down`, `left`, `right`, `on`, `off`, `stop` and `go`. The first attempt exposed that the pre-staged training shard had only seven labels, so this run uses a deterministic speaker-disjoint split derived from the complete public validation shard. Source labels remain unchanged. The head is advisory and cannot grant Trigger or HyperReactor execution authority.

## Reproducibility

- Remote main at launch: `2c2a89e39fc6a3f3e5cf69d15a38c8244cc62144`
- Derived train rows: 3,089. Derived validation rows: 614. Speaker overlap per seed: 0
- Train SHA-256: `9393ac11a3b04b0405b3271d0403568ce92e7dd0ee4d4459b8046b95261f86bf`
- Validation SHA-256: `cf05afd51d68ebbafd4b7e23d3d980eecd7a90649b0a6b196582a85117c2c760`
- Combined data digest: `fe3315a7588b03330c8546d0f7e1a9b6972a5e5ea767da823ced3aba68cf92b8`
- Queue after release: revision 265, digest `be61de97e0d5bc4192dbf25ad5129cdfc1b3857a8a30ac9811fcf072281bd4d3`, leases 0, audit through 305
- GPU assignments: seed 61 `gpuhub-a/gpu0`, seed 62 `gpuhub-b/gpu0`, seed 63 `gpuhub-a/gpu1`, seed 64 `gpuhub-b/gpu1`

## Results

| seed | accuracy | macro-F1 | head-only p95 ms | train s | checkpoint SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| 61 | 0.978827 | 0.978877 | 0.080778 | 67.53 | `999e65918a9bccfda97ebf883648022da7f0e211a8d79c2012b768b69f9e1e0f` |
| 62 | 0.978827 | 0.978778 | 0.084504 | 64.00 | `2551267f5c5761024da898e984957adce412716e560d503bb577e8226f318137` |
| 63 | 0.960912 | 0.961153 | 0.147843 | 72.46 | `bb47ff209d84f9b462c9318f08494a7c6862179097008aeacc894ed6492fc303` |
| 64 | 0.977199 | 0.977302 | 0.164909 | 73.17 | `c002f38563e6ecb789ef88234a234199d2ff9ef22065d29c540da3fdbac3ed67` |

Mean accuracy is `0.973941` with sample standard deviation `0.008720`. Mean macro-F1 is `0.974027` with sample standard deviation `0.008613`. Mean head-only p95 is `0.119509 ms`, with maximum `0.164909 ms`.

## Interpretation

The corrected split supports a stable ten-label frozen-feature keyword head. It does not establish conversational intent, multilingual coverage, full-duplex interruption, echo robustness, or end-to-end audio latency. The negative first attempt is retained separately as a data-boundary failure and recovery record. No keyword is mapped to HyperReactor's four decision classes.

Raw audio, private checkpoints and provider credentials remain outside the repository.

