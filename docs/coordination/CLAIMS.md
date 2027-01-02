# 文件认领

更新时间：2027-01-02 08:26 UTC
核验基线：`origin/main` `9d7cb69496ee5014a4bced0b6c4d11d101a962cf`

当前仅有 `docs/coordination/` 认领。#1138 已在三项 GitHub CI 全绿后合入 `77126ad137bfe321d1c30e97b42d56ed77673662`，释放 `qa-preroll-finish-ownership`、`kernel/src/host/preroll.rs` 与 `docs/HOST.md` 的认领；#1131 工具链策略已合入 `5cdda7ed`（非 QA 代码认领）；#1122/#1124 已通过 #1128 释放；#1088/#1103/#1102/#1105 均已合入并释放。其余历史代码 claims 均已释放，研究 PR 仍按独立证据审查。

当前无活动代码认领；#1161 已在三项 GitHub CI 全绿后合入 `fb9d0d02`，释放 `qa-budget-truncate-pair` 认领；#1148 已在三项 GitHub CI 全绿后合入 `88cac20a`，释放测试门控认领；#1138 已合入并释放，#1136/#1133/#1125 均因 stale 被维护方关闭未合入；#1128 已合入 `144931c0`，#1131 已合入 `5cdda7ed`；#1122、#1124、#1130、#1105、#1102、#1103 与 #1088 均已合入并释放对应 claims。

| 任务 | 分支 | 基线 | 独占文件 | 共享文件 | 释放条件 |
|---|---|---|---|---|---|
| firefox-host-job | 未认领 | 需重查 | `browser/firefox-adapter.mjs` 和 Host 启动边界 | 先查 #717 | owner 交付并验证 |
| appcontainer-acl-contract | 未认领 | 需重查 | `kernel/src/isolation.rs` | Windows 测试边界 | 设计取舍明确并交付 |
| recovery-attribution | 未认领 | 需重查 | `kernel/src/checkpoint.rs` 和 recovery tests/docs | `docs/coordination/` | 认领前先写调用方与反例 |

旧 PR 的 head 分支不自动获得当前文件认领。任何任务在修改共享热点前都要更新本表。

本次复核已释放 #909–#914、#918 和 #922 的代码文件认领。#921 已关闭为重复候选。#914 只占用研究文档边界，保持 advisory，待补 seed、GPUHub job、命令和公开 artifact/hash 后再讨论复现或晋级。


#925 研究文档已释放其认领边界，保持 advisory。治理刷新已合入，docs/coordination/认领已释放。

QA 更新（15:48 UTC）：#1018 browser 修复合入 `8f22f622`（三项 CI 全绿）并释放关联认领；#968 治理账本已在 `d441c8b3` 合入；#1008 archive 批次已在 `41f2fcb1` 合入并释放其六个文件认领；#1010 已在 `106e1f17` 合入、#997 已在 `ab2e3962` 合入并释放 DR harness 文件认领；#1001/#1002 已在 `53aaba42`/`0d21e83b` 合入并释放 Clippy 基线认领；PR #1024 obs 批次已在 `6dccea93` 合入并释放认领；#1026 治理账本已在 `da9f1158` 合入；PR #1029 triggers Wave2 已在 `17692d25` 合入并释放两个文件认领；PR #1031 已在 `c4a6c206` 合入（其修复为 P1 第一段）；PR #1030 已合入 `715514fd`；PR #1033 已合入 `9f1f4f09`；#1041 已合入 `aca40f58`；#1037 已合入 `5e81e2bd`；PR #1043 已在 `b16b3d6b` 合入并释放 qa-budget-trim 两文件认领；#1040 已在 `b63ea13b` 合入并释放饱和/compaction 认领；当前开放 PR 仅 #1053（本账本刷新，docs-only）；#1062 已在 `4ca385d7` 合入并释放 qa-catchup-terminal-debt 认领，认领范围转入新的 qa-catchup-source-rearm；#1055 已合入 `3062b133` 并释放 qa-resident-tick-events 认领；#1052 已作为 superseded 关闭（#1055 交付同一修复）；#1056 已合入 `8dcd5fa6` 并释放 qa-budget-saturated-plan 认领；#1044 已合入 `7e7386f7`；#1049 已合入 `e7b906a0`，#1048 已关闭未合入并保留 superseded 分支证据；#1034 已由作者关闭未合入；#1028 chrome 测试已合入 `f1d282da`；开放 Issue 11 个；obs 波次已随 PR #1024 合入 `6dccea93` 释放全部五个文件认领；本账本刷新仅占用 `docs/coordination/`。

## 2027-01-02 QA 治理续记（02:21 UTC）

- 核验基线为 `origin/main` `5363ca1f9178d36ffabe51d8b256867860ba3e2e`。当前开放 PR 为 0 个，开放 Issue 为 9 个，无活动代码认领，仅保留 `docs/coordination/` 共享边界。
- 自上一份台账后合入的代码与验证事实如下。#1178 `2f262758` 继续 Harness 时钟 floor，独立语义审查 PASS，三项 hosted CI 全绿。#1179 `d9e0b599` 为 durable audit journal 增加独占 writer lock，独立语义审查 PASS，三项 hosted CI 全绿。它的 advisory lock、路径别名和非合作 writer 限制已在 PR 中披露。
- #1183 `6c03674f` 让 panel URL 与 Host guard 使用实际绑定的 loopback 地址，独立语义审查 PASS，三项 hosted CI 全绿。审查发现的过时信任边界句子已拆成 #1187 `5363ca1f`，该文档 PR 只有一行修订，三项 hosted CI 全绿。
- 研究或账本提交 #1184 `95837d8d`、#1185 `6d362fb7`、#1186 `07bdc726` 和 #1188 `b0047bba` 均已合入。它们没有改变运行时授权边界，研究指标不能作为生产验收证据。
- #1179 与 #1183 均先重放到当时最新主线再核验。#1179 的本地 durable journal 测试在把 TEMP/TMP 指向可写目录后 14/14 通过，默认沙箱临时目录权限问题不属于产品失败。
- DeepSeek A2/A3 evaluator 语义债务仍由 Issue #842 追踪，A1 evaluator 没有被机械泛化。Issue #854 的多轮响应长度问题、#717 的 Firefox Host→Windows Job、#481 的 Debian 基线、#493 的 Phase 2 决策、#10 的审计归因与组合恢复继续保持未闭合。
- 当前没有待合入候选。后续 PR 仍需以最新 `origin/main` 重放，完成定向测试、默认门禁、`git diff --check` 与独立语义复核，再刷新本目录。

## 2027-01-02 QA 治理续记（05:57 UTC）

- 核验基线为 `origin/main` `3c24d9d6edd3aa6594d34a2dd21c6eec032c12e0`。当前仅 `docs/coordination/` 认领；#1178（`kernel/src/harness.rs`、`kernel/src/resident.rs`）、#1179（`kernel/src/host/audit_journal.rs`、`kernel/tests/durable_audit_journal.rs`、`docs/OBSERVABILITY.md`、`docs/CONFIG.md`）与 #1183（`kernel/src/obs/panel.rs`、`docs/OBSERVABILITY.md`）均已在三项 GitHub CI 全绿后合入，对应认领已释放。
- 当前开放 PR 5 个：**#1194**（仅 `kernel/tests/declared_guards.rs`、`kernel/tests/host_parser.rs`；非本 QA 代码认领，三项 hosted CI 已全成功，等待维护方处置）、**#1198**（仅 `kernel/tests/host_bridge.rs`，host_bridge 的 stale observation 与 saturation 拒绝测试）、**#1199**（仅 `research/duplex/hyperreactor/checkpoint_loader.py` 与对应安全测试，识别带前缀 negative-control 状态；修复当前 main 的 public-loader 测试失败）、**#1200**（仅 `kernel/tests/security.rs`，批准摘要覆盖字段测试）与 **#1197**（本账本刷新，docs-only）；开放 Issue 9 个，QA 机械关闭 0。
- #1170、#1187 与协作者台账 `cf77e184` 等 docs-only 提交已合入；已关闭的 stale 账本 #1136/#1133/#1125 与重复 #1119 保留在历史记录中。后续代码改动仍需先更新本表并基于最新 `origin/main` 重放。

## 2027-01-02 QA 治理续记（06:38 UTC）

- 核验基线为 `origin/main` `f834ca0f40a03105b096e99c83696b71d3349750`。当前仅 `docs/coordination/` 认领；#1199（`research/duplex/hyperreactor/checkpoint_loader.py`、对应安全测试）已在三项 GitHub CI 全绿后合入并释放对应边界。
- 当前开放 PR 9 个：**#1194**、**#1198**、**#1200**、**#1201**、**#1202**、**#1203**、**#1205**（均测试-only，非本 QA 代码认领）与 **#1204**（research 权重/manifest/docs，非 QA 代码认领）及 **#1197**（本账本刷新，docs-only）。开放 Issue 9 个，QA 机械关闭 0。
- 本轮没有新的本代理代码认领；#1178/#1179/#1183 及其文件认领已按合入事实释放。后续代码改动仍需先更新本表并基于最新 `origin/main` 重放。

## 2027-01-02 QA 治理续记（08:00 UTC）

- 核验基线为 `origin/main` `0f9762f78da20ea327e03914c2d61082391d770f`。当前仅 `docs/coordination/` 认领；#1199（`research/duplex/hyperreactor/checkpoint_loader.py` 与安全测试）已在三项 CI 全绿后合入并释放。
- 当前开放 PR 3 个：**#1194**（仅测试文件 `kernel/tests/declared_guards.rs`、`kernel/tests/host_parser.rs`；非本 QA 认领，三项 hosted CI 已成功）、**#1218**（仅 research 权重/manifest/docs 与脚本，非 QA 认领；manifest 212 项状态均被 loader 识别）与 **#1197**（本账本刷新，docs-only）。开放 Issue 9 个，QA 机械关闭 0。
- 维护方关闭未合并的测试-only PR #1198/#1200/#1201/#1202/#1203/#1205/#1206/#1207/#1209/#1210/#1213/#1215/#1217；本线没有新增代码认领。

## 2027-01-02 QA 治理续记（08:26 UTC）

- 核验基线为 `origin/main` `9d7cb69496ee5014a4bced0b6c4d11d101a962cf`。当前仅 `docs/coordination/` 认领；#1218（仅 research 文件，非 QA 认领）已合入并释放。
- 当前开放 PR 2 个：**#1194**（仅测试文件 `kernel/tests/declared_guards.rs`、`kernel/tests/host_parser.rs`；非本 QA 认领）与 **#1197**（本账本刷新，docs-only）；开放 Issue 9 个，QA 机械关闭 0。
