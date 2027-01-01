# 文件认领

更新时间：2027-01-01 23:08 UTC
核验基线：`origin/main` `144931c011c35f2d4d412c6b38289393997a41b6`

当前活动代码认领：`qa-preroll-finish-ownership`（PR #1130，独占 `kernel/src/host/preroll.rs`；共享 `docs/coordination/`）。#1122 与 #1124 已在三项 GitHub CI 全绿后合入，#1128 已合入 `144931c011c35f2d4d412c6b38289393997a41b6` 并释放相关代码认领。其余历史代码 claims 均已释放，研究 PR 仍按独立证据审查。

当前仅上述 #1130 认领与 `docs/coordination/`；#1125 已关闭为 stale superseded（未合入），#1128 已合入 `144931c011c35f2d4d412c6b38289393997a41b6`；#1122、#1124、#1105、#1102、#1103 与 #1088 均已合入并释放对应 claims。

| 任务 | 分支 | 基线 | 独占文件 | 共享文件 | 释放条件 |
|---|---|---|---|---|---|
| qa-preroll-finish-ownership | qa/preroll-finish-ownership | `144931c011c35f2d4d412c6b38289393997a41b6` | `kernel/src/host/preroll.rs` | `docs/coordination/` | PR #1130 合入或关闭后释放 |
| firefox-host-job | 未认领 | 需重查 | `browser/firefox-adapter.mjs` 和 Host 启动边界 | 先查 #717 | owner 交付并验证 |
| appcontainer-acl-contract | 未认领 | 需重查 | `kernel/src/isolation.rs` | Windows 测试边界 | 设计取舍明确并交付 |
| recovery-attribution | 未认领 | 需重查 | `kernel/src/checkpoint.rs` 和 recovery tests/docs | `docs/coordination/` | 认领前先写调用方与反例 |

旧 PR 的 head 分支不自动获得当前文件认领。任何任务在修改共享热点前都要更新本表。

本次复核已释放 #909–#914、#918 和 #922 的代码文件认领。#921 已关闭为重复候选。#914 只占用研究文档边界，保持 advisory，待补 seed、GPUHub job、命令和公开 artifact/hash 后再讨论复现或晋级。


#925 研究文档已释放其认领边界，保持 advisory。治理刷新已合入，docs/coordination/认领已释放。

QA 更新（15:48 UTC）：#1018 browser 修复合入 `8f22f622`（三项 CI 全绿）并释放关联认领；#968 治理账本已在 `d441c8b3` 合入；#1008 archive 批次已在 `41f2fcb1` 合入并释放其六个文件认领；#1010 已在 `106e1f17` 合入、#997 已在 `ab2e3962` 合入并释放 DR harness 文件认领；#1001/#1002 已在 `53aaba42`/`0d21e83b` 合入并释放 Clippy 基线认领；PR #1024 obs 批次已在 `6dccea93` 合入并释放认领；#1026 治理账本已在 `da9f1158` 合入；PR #1029 triggers Wave2 已在 `17692d25` 合入并释放两个文件认领；PR #1031 已在 `c4a6c206` 合入（其修复为 P1 第一段）；PR #1030 已合入 `715514fd`；PR #1033 已合入 `9f1f4f09`；#1041 已合入 `aca40f58`；#1037 已合入 `5e81e2bd`；PR #1043 已在 `b16b3d6b` 合入并释放 qa-budget-trim 两文件认领；#1040 已在 `b63ea13b` 合入并释放饱和/compaction 认领；当前开放 PR 仅 #1053（本账本刷新，docs-only）；#1062 已在 `4ca385d7` 合入并释放 qa-catchup-terminal-debt 认领，认领范围转入新的 qa-catchup-source-rearm；#1055 已合入 `3062b133` 并释放 qa-resident-tick-events 认领；#1052 已作为 superseded 关闭（#1055 交付同一修复）；#1056 已合入 `8dcd5fa6` 并释放 qa-budget-saturated-plan 认领；#1044 已合入 `7e7386f7`；#1049 已合入 `e7b906a0`，#1048 已关闭未合入并保留 superseded 分支证据；#1034 已由作者关闭未合入；#1028 chrome 测试已合入 `f1d282da`；开放 Issue 11 个；obs 波次已随 PR #1024 合入 `6dccea93` 释放全部五个文件认领；本账本刷新仅占用 `docs/coordination/`。
