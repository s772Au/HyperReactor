# Speech Commands compact16/32/48/64 new-seed replication (seeds 349/350, 2027-01-03)

Status: diagnostic — seed replication failed for all four variants. New seeds349/350 were trained on GPUHub a/b on the same speaker-disjoint ten-label data (hashes 9393ac11.../cf05afd5.../fe3315a7..., 3,089 train/614 validation, speaker overlap 0) and same frozen Whisper-small/head recipe as compact96. The predeclared replication rule requires BOTH Layer A (new 2-seed mean passes accuracy >= .9640553746, macro-F1 >= .9647768642, head-only p95 <= .145018125 ms, bytes < 308361) AND Layer B (combined four-seed mean passes all four conditions, with legacy compact64/48 p95 from GPUHub hardware-matched remeasurement .09043275/.0798112 ms and legacy compact32/16 GPUHub p95 .1178865/.1256465 ms). All four variants failed Layer A; compact32/48/64 passed Layer B but failed the A+B rule; compact16 failed both accuracy/macro-F1 conditions.

| variant | new2seed acc / macro-F1 | new2seed p95 ms (5-round sensitivity mean) | bytes | Layer A | combined4seed acc / macro-F1 | combined4seed p95 ms | Layer B | replication |
| --- | ---: | ---: | ---: | --- | ---: | ---: | --- | --- |
| compact16 | 0.949511 / 0.949068 | 0.1523865 (0.1052100) | 59,145 | FAIL | 0.949511 / 0.949275 | 0.1390165 | FAIL | FAILED |
| compact32 | 0.973127 / 0.973486 | 0.1605285 (0.1098631) | 109,001 | FAIL | 0.969055 / 0.969352 | 0.1392075 | pass | FAILED |
| compact48 | 0.973941 / 0.974103 | 0.1579880 (0.1044856) | 158,857 | FAIL | 0.974756 / 0.974984 | 0.1188996 | pass | FAILED |
| compact64 | 0.974756 / 0.974885 | 0.1690605 (0.1088517) | 208,713 | FAIL | 0.975570 / 0.975685 | 0.1297466 | pass | FAILED |

Per-seed new results (seed349 on gpuhub-a; seed350 on gpuhub-b; accuracy / macro-F1 / primary p95 ms): compact16: 349 0.944625/0.943721/0.120245, 350 0.954397/0.954415/0.184528; compact32: 349 0.972313/0.972629/0.120911, 350 0.973941/0.974343/0.200146; compact48: 349 0.970684/0.970856/0.118038, 350 0.977199/0.977349/0.197938; compact64: 349 0.973941/0.973939/0.157394, 350 0.975570/0.975832/0.180727. New-seed training accuracy/F1 for compact32/48/64 improved over the legacy seeds, but primary single-round post-training p95 means were noisy and exceeded .145018125 ms (compact32 .1605285, compact48 .1579880, compact64 .1690605, compact16 .1523865); the recorded 5-round sensitivity means (.1045-.1099 ms) are descriptive only and do not change the predeclared primary rule. No seeds, rounds or nodes were excluded; no rule was tuned.

Status revision (lead decision after agent recommendation): under the predeclared status_change_policy, prior advisory-candidate checkpoints for compact32 (seeds347/348), compact48 (seeds345/346) and compact64 (seeds345/346) are downgraded to diagnostic in manifest.json alongside the eight new diagnostic checkpoints. No advisory-candidate claim remains for compact16/32/48/64; the compact96 seeds181/182 reference remains advisory-candidate unchanged. Manifest 252->260, total 132,801,708->133,873,140 B. The combined four-seed Layer B passes for compact32/48/64, but the predeclared A+B rule failed due to Layer A p95; this negative stability result shows single-round head-only p95 is too noisy/seed-sensitive to support footprint advisory claims across new seeds without a stronger predeclared multi-round timing protocol (future work).

Integrity: 8 new checkpoints verified vs result.json/result.pt/aggregate; legacy seeds and compact96/64/48/32/16 aggregates SHA-verified; queue rev1742 leases empty, two terminal slots done, remote scratch cleaned/absent independently on both nodes, residual processes 0, stderr 0 B; data hashes match compact96; feature hashes seed349/350 recorded (cross-seed shuffle difference expected); legacy compact64/48 dragonrange feature/p95 caveat retained.

Caveats: head-only latency after frozen Whisper-small encoder excludes audio capture, feature extraction, encoder/streaming/end-to-end timing; primary single-round protocol noisy, 5-round sensitivity descriptive only; two seeds per layer/two GPUHub nodes; status revision follows strict predeclared rule; frozen encoder; source keyword labels remain separate from HyperReactor policy labels; raw parquet/audio and base weights not published; advisory/effect-free only, no production default.

Checkpoints (all diagnostic; new 20270103 plus downgraded 20270102)

- `speech-commands-compact16-seed349-gpuhub-a-20270103.pt` (59145 bytes, SHA-256 `b2a438d5c9476e00fee148ace399ccc62ed888b2c4d5663677fc08372f9cf5c4`, diagnostic, new)
- `speech-commands-compact16-seed350-gpuhub-b-20270103.pt` (59145 bytes, SHA-256 `12e8c0ee32d0b20c27fd106b53e80f5d3034d5dfbe9c420812a94fb9dea1d330`, diagnostic, new)
- `speech-commands-compact32-seed349-gpuhub-a-20270103.pt` (109001 bytes, SHA-256 `28edfbf3eaec3fa6cedadf1ae9e1c5f23d88c06dbb775e8bd481fc59246761de`, diagnostic, new)
- `speech-commands-compact32-seed350-gpuhub-b-20270103.pt` (109001 bytes, SHA-256 `d974c8b41193738468babb2242209cfeb7d3d1084d01ff1e3b8f964cdc03dfbc`, diagnostic, new)
- `speech-commands-compact48-seed349-gpuhub-a-20270103.pt` (158857 bytes, SHA-256 `968084759734cadbbf3fce6af4db1425b462ec496b15581652ae33b27201c1ca`, diagnostic, new)
- `speech-commands-compact48-seed350-gpuhub-b-20270103.pt` (158857 bytes, SHA-256 `d6fa867aa4d8a2199e10584bf04846d0b4caf651f50128b5dc25537a548d5607`, diagnostic, new)
- `speech-commands-compact64-seed349-gpuhub-a-20270103.pt` (208713 bytes, SHA-256 `a927abcc8db8fd87289c21be8518371ed007f656d8e99a9f85ac1c7b6c391aee`, diagnostic, new)
- `speech-commands-compact64-seed350-gpuhub-b-20270103.pt` (208713 bytes, SHA-256 `aa94ccd1208c535b49d8115947aea56bc5c57516c544d6cfab99f8cf7abce38e`, diagnostic, new)
- `speech-commands-compact32-seed347-gpuhub-a-20270102.pt` (existing; SHA-256 `d2afad0d616a284caa2ce5a55de933a99eeb9a16a086ffbb1e53975ba94081d0`, diagnostic, downgraded from advisory-candidate)
- `speech-commands-compact32-seed348-gpuhub-b-20270102.pt` (existing; SHA-256 `b9928672823a087a5707c592101672dce8169b0823259ab3ccc703414e436142`, diagnostic, downgraded from advisory-candidate)
- `speech-commands-compact48-seed345-dragonrange-20270102.pt` (existing; SHA-256 `4d77b6f4b57eb9653a212c3953e45690c7e8ecd0cae4cb2041723d6bc68533ed`, diagnostic, downgraded from advisory-candidate)
- `speech-commands-compact48-seed346-dragonrange-20270102.pt` (existing; SHA-256 `93ab3b98a282f61927fc87045b17bb443e525e9f9955c6e58c122e0977c9042a`, diagnostic, downgraded from advisory-candidate)
- `speech-commands-compact64-seed345-dragonrange-20270102.pt` (existing; SHA-256 `fcdcb918e44ec61b28f341a2c0e8a1f6c072ebf7a1c3492e7265235264cb88ad`, diagnostic, downgraded from advisory-candidate)
- `speech-commands-compact64-seed346-dragonrange-20270102.pt` (existing; SHA-256 `7cda87550dd7cb179e018bcf7c296d565ba9ca3c951c5e8fa1355df26dfc8d75`, diagnostic, downgraded from advisory-candidate)

Full per-seed/per-layer metrics, confusion, ranges, predeclared rule and status-revision fields are embedded in [evidence/speech-commands-compact-seedrep-20270103.json](speech-commands-compact-seedrep-20270103.json). Reproduction scripts: `speech_commands_compact_seedrep_head.py` and `run_speech_commands_compact_seedrep_wave.py`.
