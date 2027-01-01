# 文件认领

更新时间：2027-01-01 11:11 UTC

当前仅有 archive 批次认领与 `docs/coordination/` 认领；qa-archive-wave1 认领 checkpoint 与 archive_host 相关文件；PR #995 已在 `134aa71c` 合入并释放 budget 文件认领；已合入任务 #995、#977、#978、#980、#981、#975、#989、#990、#987、#993、#970、#973、#972、#966、#962 等已释放原认领，历史 #779–#922 认领保持释放。完成本 PR 后释放 docs 认领。

| 任务 | 分支 | 基线 | 独占文件 | 共享文件 | 释放条件 |
|---|---|---|---|---|---|
| qa-archive-wave1 | `qa/archive-wave1` | `53d91f2f` | `kernel/src/checkpoint.rs`、`kernel/src/archive_host.rs`、`kernel/src/history.rs`、`kernel/src/sql_source.rs`、`kernel/src/host/recovery.rs` | `docs/coordination/` | archive 批次 PR 独立复核并合并/关闭后释放 |
| firefox-host-job | 未认领 | 需重查 | `browser/firefox-adapter.mjs` 和 Host 启动边界 | 先查 #717 | owner 交付并验证 |
| appcontainer-acl-contract | 未认领 | 需重查 | `kernel/src/isolation.rs` | Windows 测试边界 | 设计取舍明确并交付 |
| recovery-attribution | 未认领 | 需重查 | `kernel/src/checkpoint.rs` 和 recovery tests/docs | `docs/coordination/` | 认领前先写调用方与反例 |

旧 PR 的 head 分支不自动获得当前文件认领。任何任务在修改共享热点前都要更新本表。

本次复核已释放 #909–#914、#918 和 #922 的代码文件认领。#921 已关闭为重复候选。#914 只占用研究文档边界，保持 advisory，待补 seed、GPUHub job、命令和公开 artifact/hash 后再讨论复现或晋级。


#925 研究文档已释放其认领边界，保持 advisory。治理刷新已合入，docs/coordination/认领已释放。

QA 更新（11:11 UTC）：#977 已在 `1e0a0c33`、#978 已在 `8bbf0ae7`、#980 已在 `3533f024`、#981 已在 `3767a6dc`、PR #995 已在 `134aa71c` 合入；#1000/#1001/#997/#968 当前开放；PR #989/#975/#966、#990、#987、#993 均已合入并释放认领；archive 波次开始认领 `kernel/src/checkpoint.rs` 与 `kernel/src/archive_host.rs`；本账本刷新仅占用 `docs/coordination/`。
