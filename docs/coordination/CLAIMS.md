# 文件认领

更新时间：2027-01-01 21:04 UTC
核验基线：`origin/main` `14b38ba2a86b9ec727a93179833b682d0062af03`

当前仅有 `docs/coordination/` 认领与 qa-checkpoint-loader-bounded-read 一个短期认领；qa-checkpoint-loader-bounded-read 认领 `research/duplex/hyperreactor/checkpoint_loader.py`、`research/duplex/hyperreactor/test_checkpoint_loading_safety.py`、`research/duplex/hyperreactor/evidence/mot17-velocity-smoothing-alpha95-20270101.json`、`research/duplex/hyperreactor/checkpoints/20270101/README.md`、`research/duplex/hyperreactor/README.md`（调用方：公共 checkpoint bundle 安全加载入口；反例：`read_text`/`read_bytes` 在校验前无界读取 manifest/checkpoint，超大或替换文件在拒绝前耗尽内存；先红后绿）；#1088 已在三项 GitHub CI 全绿后 squash 合入 `85ed7244`，释放 `qa-audit-journal-drop-count` 的五个代码与文档文件认领；重复候选 #1093 已关闭。其余历史代码 claims 均已释放，研究 PR 仍按独立证据审查。

当前活动代码认领仅 qa-checkpoint-loader-bounded-read（#1106，checkpoint_loader.py/test_checkpoint_loading_safety.py + evidence/双 README 对齐 + manifest 状态词表；协作者并行 #1105 为 bounded-read 同组件候选，最终只合并一个）；#1088（qa-audit-journal-drop-count）已合入 85ed7244 并释放，其余历史 claims 保持释放。

| 任务 | 分支 | 基线 | 独占文件 | 共享文件 | 释放条件 |
|---|---|---|---|---|---|
| qa-checkpoint-loader-bounded-read | `qa/checkpoint-loader-bounded-read` | `14b38ba2a86b9ec727a93179833b682d0062af03` | `research/duplex/hyperreactor/checkpoint_loader.py`、`research/duplex/hyperreactor/test_checkpoint_loading_safety.py`、`research/duplex/hyperreactor/evidence/mot17-velocity-smoothing-alpha95-20270101.json`、`research/duplex/hyperreactor/checkpoints/20270101/README.md`、`research/duplex/hyperreactor/README.md` | `docs/coordination/` | PR #1106 独立复核并合并/关闭后释放 |
| firefox-host-job | 未认领 | 需重查 | `browser/firefox-adapter.mjs` 和 Host 启动边界 | 先查 #717 | owner 交付并验证 |
| appcontainer-acl-contract | 未认领 | 需重查 | `kernel/src/isolation.rs` | Windows 测试边界 | 设计取舍明确并交付 |
| recovery-attribution | 未认领 | 需重查 | `kernel/src/checkpoint.rs` 和 recovery tests/docs | `docs/coordination/` | 认领前先写调用方与反例 |

旧 PR 的 head 分支不自动获得当前文件认领。任何任务在修改共享热点前都要更新本表。

本次复核已释放 #909–#914、#918 和 #922 的代码文件认领。#921 已关闭为重复候选。#914 只占用研究文档边界，保持 advisory，待补 seed、GPUHub job、命令和公开 artifact/hash 后再讨论复现或晋级。


#925 研究文档已释放其认领边界，保持 advisory。治理刷新已合入，docs/coordination/认领已释放。

QA 更新（15:48 UTC）：#1018 browser 修复合入 `8f22f622`（三项 CI 全绿）并释放关联认领；#968 治理账本已在 `d441c8b3` 合入；#1008 archive 批次已在 `41f2fcb1` 合入并释放其六个文件认领；#1010 已在 `106e1f17` 合入、#997 已在 `ab2e3962` 合入并释放 DR harness 文件认领；#1001/#1002 已在 `53aaba42`/`0d21e83b` 合入并释放 Clippy 基线认领；PR #1024 obs 批次已在 `6dccea93` 合入并释放认领；#1026 治理账本已在 `da9f1158` 合入；PR #1029 triggers Wave2 已在 `17692d25` 合入并释放两个文件认领；PR #1031 已在 `c4a6c206` 合入（其修复为 P1 第一段）；PR #1030 已合入 `715514fd`；PR #1033 已合入 `9f1f4f09`；#1041 已合入 `aca40f58`；#1037 已合入 `5e81e2bd`；PR #1043 已在 `b16b3d6b` 合入并释放 qa-budget-trim 两文件认领；#1040 已在 `b63ea13b` 合入并释放饱和/compaction 认领；当前开放 PR 仅 #1053（本账本刷新，docs-only）；#1062 已在 `4ca385d7` 合入并释放 qa-catchup-terminal-debt 认领，认领范围转入新的 qa-catchup-source-rearm；#1055 已合入 `3062b133` 并释放 qa-resident-tick-events 认领；#1052 已作为 superseded 关闭（#1055 交付同一修复）；#1056 已合入 `8dcd5fa6` 并释放 qa-budget-saturated-plan 认领；#1044 已合入 `7e7386f7`；#1049 已合入 `e7b906a0`，#1048 已关闭未合入并保留 superseded 分支证据；#1034 已由作者关闭未合入；#1028 chrome 测试已合入 `f1d282da`；开放 Issue 11 个；obs 波次已随 PR #1024 合入 `6dccea93` 释放全部五个文件认领；本账本刷新仅占用 `docs/coordination/`。
