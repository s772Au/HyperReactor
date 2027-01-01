# 文件认领

更新时间：2027-01-01 19:04 UTC
核验基线：`origin/main` `dce3e0834814648e18e5d332d23c7728a8bf2bba`

当前仅有 `docs/coordination/` 认领与 qa-audit-journal-drop-count 一个短期认领；qa-audit-journal-drop-count 认领 `kernel/src/host/audit_journal.rs`、`kernel/tests/durable_audit_journal.rs`、`docs/OBSERVABILITY.md`（调用方：Host durable audit journal/bus observer/stats；反例：sync_channel 1024 队列满 try_send 丢弃已接受记录，byte-cap 与 queue-full 同写 dropped_capacity 且 append_one/stats_snapshot 用 max 合并少计、write_errors 可能被覆盖；docs/OBSERVABILITY.md:145 仍承诺同步追加/仅 max_bytes 丢弃；先红后绿）；#1076 已在 `2aa02532` 合入并释放 qa-public-checkpoint-loader 的 `research/duplex/hyperreactor/minds14_real_paired_replay.py`、`research/duplex/hyperreactor/hvb_streaming_prefix_latency_dynamic.py`、`research/duplex/hyperreactor/checkpoint_loader.py`、`research/duplex/hyperreactor/test_checkpoint_loading_safety.py` 认领（独立复审 PASS；调用方为公共 checkpoint bundle/README 文档化回放入口，反例为 weights_only=False 任意反序列化与校验后按 path 重开的 TOCTOU；先红后绿）；#1068 已在 `d92b688a` 合入并释放 qa-catchup-source-rearm 的 `kernel/src/triggers.rs`、`kernel/src/lib.rs`、`kernel/tests/kernel_contract.rs`、`docs/CONFIG.md`、`docs/HOST.md` 认领（#1065/#1066 已作为 superseded 关闭）；#1062 已在 `4ca385d7` 合入并释放 qa-catchup-terminal-debt 同范围认领；#1055 已合入 `3062b133` 并释放 qa-resident-tick-events 的 `kernel/src/resident.rs` 认领；#1056 已合入 `8dcd5fa6` 并释放 qa-budget-saturated-plan 的 `kernel/src/budget/compaction.rs`、`kernel/src/budget/estimate.rs`、`kernel/tests/budget.rs`、`docs/BUDGET.md` 认领；#1044 治理账本已合入 `7e7386f7`；#1049 已合入并释放 qa-obs-wave2 的 projection/tests/OBSERVABILITY 文件认领（独立复核 PASS，精确本地 obs 56、obs_report 22；早先台账中的 obs 54 是旧计数误报，已由 c2761d9f 的复现结果纠正）；PR #1043 已在 `b16b3d6b` 合入并释放 qa-budget-trim 对 `kernel/src/host/assembly.rs`、`kernel/src/request_cache.rs` 的认领；`qa-budget-wave2` 的饱和 fits/compaction/docs 部分已由协作者 PR #1040 接管并释放我方认领（不再重复提交）；qa-budget-trim 已随 PR #1043 合入 `b16b3d6b` 释放认领（无活动认领）；qa-catchup-debt-p1 认领 `kernel/src/contract/validate.rs`、`kernel/src/contract/config.rs`、`kernel/src/contract/field.rs`、`kernel/src/triggers.rs`、`kernel/src/checkpoint.rs`、`kernel/tests/kernel_contract.rs`、`kernel/tests/host_recovery.rs`、`docs/CONTRACT.md`、`docs/CONFIG.md`、`docs/HOST.md`（#1031 合入后剩余多槽总预算、TickEvent 上限、`schedule.max_catch_up` 文档与 field 规则同步；先红后绿）（调用方：CatchUp periodic 晚到 fire/hot edit；反例：合法 max_catch_up=70000 生成 70000 owed_due，导出成功但 restore 因 65536 上限拒绝，u32::MAX 有 OOM 风险；先... (line truncated to 2000 chars)

当前活动代码认领仅 qa-audit-journal-drop-count（audit_journal.rs/durable_audit_journal.rs/OBSERVABILITY.md）；#1076（qa-public-checkpoint-loader）已合入 2aa02532 并释放，qa-catchup-source-rearm 已于 #1068 合入后释放。

| 任务 | 分支 | 基线 | 独占文件 | 共享文件 | 释放条件 |
|---|---|---|---|---|---|
| qa-audit-journal-drop-count | `qa/audit-journal-drop-count` | `dce3e083` | `kernel/src/host/audit_journal.rs`、`kernel/tests/durable_audit_journal.rs`、`docs/OBSERVABILITY.md` | `docs/coordination/` | PR 独立复核并合并/关闭后释放 |
| firefox-host-job | 未认领 | 需重查 | `browser/firefox-adapter.mjs` 和 Host 启动边界 | 先查 #717 | owner 交付并验证 |
| appcontainer-acl-contract | 未认领 | 需重查 | `kernel/src/isolation.rs` | Windows 测试边界 | 设计取舍明确并交付 |
| recovery-attribution | 未认领 | 需重查 | `kernel/src/checkpoint.rs` 和 recovery tests/docs | `docs/coordination/` | 认领前先写调用方与反例 |

旧 PR 的 head 分支不自动获得当前文件认领。任何任务在修改共享热点前都要更新本表。

本次复核已释放 #909–#914、#918 和 #922 的代码文件认领。#921 已关闭为重复候选。#914 只占用研究文档边界，保持 advisory，待补 seed、GPUHub job、命令和公开 artifact/hash 后再讨论复现或晋级。


#925 研究文档已释放其认领边界，保持 advisory。治理刷新已合入，docs/coordination/认领已释放。

QA 更新（15:48 UTC）：#1018 browser 修复合入 `8f22f622`（三项 CI 全绿）并释放关联认领；#968 治理账本已在 `d441c8b3` 合入；#1008 archive 批次已在 `41f2fcb1` 合入并释放其六个文件认领；#1010 已在 `106e1f17` 合入、#997 已在 `ab2e3962` 合入并释放 DR harness 文件认领；#1001/#1002 已在 `53aaba42`/`0d21e83b` 合入并释放 Clippy 基线认领；PR #1024 obs 批次已在 `6dccea93` 合入并释放认领；#1026 治理账本已在 `da9f1158` 合入；PR #1029 triggers Wave2 已在 `17692d25` 合入并释放两个文件认领；PR #1031 已在 `c4a6c206` 合入（其修复为 P1 第一段）；PR #1030 已合入 `715514fd`；PR #1033 已合入 `9f1f4f09`；#1041 已合入 `aca40f58`；#1037 已合入 `5e81e2bd`；PR #1043 已在 `b16b3d6b` 合入并释放 qa-budget-trim 两文件认领；#1040 已在 `b63ea13b` 合入并释放饱和/compaction 认领；当前开放 PR 仅 #1053（本账本刷新，docs-only）；#1062 已在 `4ca385d7` 合入并释放 qa-catchup-terminal-debt 认领，认领范围转入新的 qa-catchup-source-rearm；#1055 已合入 `3062b133` 并释放 qa-resident-tick-events 认领；#1052 已作为 superseded 关闭（#1055 交付同一修复）；#1056 已合入 `8dcd5fa6` 并释放 qa-budget-saturated-plan 认领；#1044 已合入 `7e7386f7`；#1049 已合入 `e7b906a0`，#1048 已关闭未合入并保留 superseded 分支证据；#1034 已由作者关闭未合入；#1028 chrome 测试已合入 `f1d282da`；开放 Issue 11 个；obs 波次已随 PR #1024 合入 `6dccea93` 释放全部五个文件认领；本账本刷新仅占用 `docs/coordination/`。
