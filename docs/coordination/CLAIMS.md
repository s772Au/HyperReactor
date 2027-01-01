# 文件认领

更新时间：2027-01-01 17:44 UTC
核验基线：`origin/main` `4ca385d7b7e29ab03dca413589776cd558dc625a`

当前仅有 `docs/coordination/` 认领与 qa-catchup-source-rearm 一个短期认领；#1062 已在 `4ca385d7` 合入并释放 qa-catchup-terminal-debt 的 `kernel/src/triggers.rs`、`kernel/src/lib.rs`、`kernel/tests/kernel_contract.rs`、`docs/CONFIG.md`、`docs/HOST.md` 认领；qa-catchup-source-rearm 认领同范围（`kernel/src/triggers.rs`、`kernel/src/lib.rs`、`kernel/tests/kernel_contract.rs`、`docs/CONFIG.md`、`docs/HOST.md`）（调用方：Kernel::replace_config / Harness tg set 热改 periodic source；反例：CatchUp 有 opportunities=4/fires=1/skipped=1/owed=2 时仅改 source.period_ms，install_config 调 arm 重置 ConfigRuntime，累计计数与 owed/owed_due 静默清零、无 config_changed 收据，tick_ledger 守恒破坏；先红后绿）；#1055 已合入 `3062b133` 并释放 qa-resident-tick-events 的 `kernel/src/resident.rs` 认领；#1056 已合入 `8dcd5fa6` 并释放 qa-budget-saturated-plan 的 `kernel/src/budget/compaction.rs`、`kernel/src/budget/estimate.rs`、`kernel/tests/budget.rs`、`docs/BUDGET.md` 认领；#1044 治理账本已合入 `7e7386f7`；#1049 已合入并释放 qa-obs-wave2 的 projection/tests/OBSERVABILITY 文件认领（独立复核 PASS，精确本地 obs 56、obs_report 22；早先台账中的 obs 54 是旧计数误报，已由 c2761d9f 的复现结果纠正）；PR #1043 已在 `b16b3d6b` 合入并释放 qa-budget-trim 对 `kernel/src/host/assembly.rs`、`kernel/src/request_cache.rs` 的认领；`qa-budget-wave2` 的饱和 fits/compaction/docs 部分已由协作者 PR #1040 接管并释放我方认领（不再重复提交）；qa-budget-trim 已随 PR #1043 合入 `b16b3d6b` 释放认领（无活动认领）；qa-catchup-debt-p1 认领 `kernel/src/contract/validate.rs`、`kernel/src/contract/config.rs`、`kernel/src/contract/field.rs`、`kernel/src/triggers.rs`、`kernel/src/checkpoint.rs`、`kernel/tests/kernel_contract.rs`、`kernel/tests/host_recovery.rs`、`docs/CONTRACT.md`、`docs/CONFIG.md`、`docs/HOST.md`（#1031 合入后剩余多槽总预算、TickEvent 上限、`schedule.max_catch_up` 文档与 field 规则同步；先红后绿）（调用方：CatchUp periodic 晚到 fire/hot edit；反例：合法 max_catch_up=70000 生成 70000 owed_due，导出成功但 restore 因 65536 上限拒绝，u32::MAX 有 OOM 风险；先红后绿）；PR #1029 triggers Wave2 已在 `17692d25` 合入并释放 `kernel/src/triggers.rs`、`kernel/tests/kernel_contract.rs` 认领；PR #1024 obs 批次已在 `6dccea93` 合入并释放其五个文件认领；PR #1008 archive 批次已在 `41f2fcb1` 合入并释放其六个文件（含 `kernel/Cargo.toml`）认领；#968 治理账本已在 `d441c8b3` 合入；obs 波次已随 PR #1024 合入 `6dccea93` 释放全部五个文件认领；PR #995 已在 `134aa71c` 合入并释放 budget 文件认领；已合入任务 #995、#977、#978、#980、#981、#975、#989、#990、#987、#993、#970、#973、#972、#966、#962 等已释放原认领，历史 #779–#922 认领保持释放。完成本 PR 后释放 docs 认领。

独立语义复核边界：`qa-catchup-source-rearm` 尚未 PASS。source.kind 从 Periodic 切换为 Signal 时已复现 `opportunities=1`、`fires=2`，非 Periodic fires 混入 `tick_ledger`，候选需修复后再审，认领保持 active。

| 任务 | 分支 | 基线 | 独占文件 | 共享文件 | 释放条件 |
|---|---|---|---|---|---|
| qa-catchup-source-rearm | `qa/catchup-source-rearm` | `4ca385d7` | `kernel/src/triggers.rs`、`kernel/src/lib.rs`、`kernel/tests/kernel_contract.rs`、`docs/CONFIG.md`、`docs/HOST.md` | `docs/coordination/` | PR 独立复核并合并/关闭后释放 |
| firefox-host-job | 未认领 | 需重查 | `browser/firefox-adapter.mjs` 和 Host 启动边界 | 先查 #717 | owner 交付并验证 |
| appcontainer-acl-contract | 未认领 | 需重查 | `kernel/src/isolation.rs` | Windows 测试边界 | 设计取舍明确并交付 |
| recovery-attribution | 未认领 | 需重查 | `kernel/src/checkpoint.rs` 和 recovery tests/docs | `docs/coordination/` | 认领前先写调用方与反例 |

旧 PR 的 head 分支不自动获得当前文件认领。任何任务在修改共享热点前都要更新本表。

本次复核已释放 #909–#914、#918 和 #922 的代码文件认领。#921 已关闭为重复候选。#914 只占用研究文档边界，保持 advisory，待补 seed、GPUHub job、命令和公开 artifact/hash 后再讨论复现或晋级。


#925 研究文档已释放其认领边界，保持 advisory。治理刷新已合入，docs/coordination/认领已释放。

QA 更新（15:48 UTC）：#1018 browser 修复合入 `8f22f622`（三项 CI 全绿）并释放关联认领；#968 治理账本已在 `d441c8b3` 合入；#1008 archive 批次已在 `41f2fcb1` 合入并释放其六个文件认领；#1010 已在 `106e1f17` 合入、#997 已在 `ab2e3962` 合入并释放 DR harness 文件认领；#1001/#1002 已在 `53aaba42`/`0d21e83b` 合入并释放 Clippy 基线认领；PR #1024 obs 批次已在 `6dccea93` 合入并释放认领；#1026 治理账本已在 `da9f1158` 合入；PR #1029 triggers Wave2 已在 `17692d25` 合入并释放两个文件认领；PR #1031 已在 `c4a6c206` 合入（其修复为 P1 第一段）；PR #1030 已合入 `715514fd`；PR #1033 已合入 `9f1f4f09`；#1041 已合入 `aca40f58`；#1037 已合入 `5e81e2bd`；PR #1043 已在 `b16b3d6b` 合入并释放 qa-budget-trim 两文件认领；#1040 已在 `b63ea13b` 合入并释放饱和/compaction 认领；当前开放 PR 仅 #1053（本账本刷新，docs-only）；#1062 已在 `4ca385d7` 合入并释放 qa-catchup-terminal-debt 认领，认领范围转入新的 qa-catchup-source-rearm；#1055 已合入 `3062b133` 并释放 qa-resident-tick-events 认领；#1052 已作为 superseded 关闭（#1055 交付同一修复）；#1056 已合入 `8dcd5fa6` 并释放 qa-budget-saturated-plan 认领；#1044 已合入 `7e7386f7`；#1049 已合入 `e7b906a0`，#1048 已关闭未合入并保留 superseded 分支证据；#1034 已由作者关闭未合入；#1028 chrome 测试已合入 `f1d282da`；开放 Issue 11 个；obs 波次已随 PR #1024 合入 `6dccea93` 释放全部五个文件认领；本账本刷新仅占用 `docs/coordination/`。
