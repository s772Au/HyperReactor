# 文件认领

更新时间：2027-01-01 12:56 UTC

当前仅有 obs 与 triggers-wave2 批次认领及 `docs/coordination/` 认领；qa-triggers-wave2 认领 `kernel/src/triggers.rs`、`kernel/tests/kernel_contract.rs`（调用方：周期性 ready/hot edit；反例：CatchUp→Coalesce 热切后 trailing/coalesced 双重计数与 400ms/300ms 同刻双发，先红后绿）；PR #1008 archive 批次已在 `41f2fcb1` 合入并释放其六个文件（含 `kernel/Cargo.toml`）认领；#968 治理账本已在 `d441c8b3` 合入；qa-obs-wave1 短期认领 `kernel/src/obs/sink.rs`、`kernel/src/obs/projection.rs`、`kernel/src/obs/panel.rs`、`kernel/tests/obs.rs` 与 `docs/OBSERVABILITY.md`；PR #995 已在 `134aa71c` 合入并释放 budget 文件认领；已合入任务 #995、#977、#978、#980、#981、#975、#989、#990、#987、#993、#970、#973、#972、#966、#962 等已释放原认领，历史 #779–#922 认领保持释放。完成本 PR 后释放 docs 认领。

| 任务 | 分支 | 基线 | 独占文件 | 共享文件 | 释放条件 |
|---|---|---|---|---|---|
| qa-obs-wave1 | `qa/obs-wave1` | `219c3a80` | `kernel/src/obs/sink.rs`、`kernel/src/obs/projection.rs`、`kernel/src/obs/panel.rs`、`kernel/tests/obs.rs`、`docs/OBSERVABILITY.md` | `docs/coordination/` | PR #1024 独立复核并合并/关闭后释放 |
| qa-triggers-wave2 | `qa/triggers-wave2` | `71b1624e` | `kernel/src/triggers.rs`、`kernel/tests/kernel_contract.rs` | `docs/coordination/` | triggers Wave2 PR 独立复核并合并/关闭后释放 |
| firefox-host-job | 未认领 | 需重查 | `browser/firefox-adapter.mjs` 和 Host 启动边界 | 先查 #717 | owner 交付并验证 |
| appcontainer-acl-contract | 未认领 | 需重查 | `kernel/src/isolation.rs` | Windows 测试边界 | 设计取舍明确并交付 |
| recovery-attribution | 未认领 | 需重查 | `kernel/src/checkpoint.rs` 和 recovery tests/docs | `docs/coordination/` | 认领前先写调用方与反例 |

旧 PR 的 head 分支不自动获得当前文件认领。任何任务在修改共享热点前都要更新本表。

本次复核已释放 #909–#914、#918 和 #922 的代码文件认领。#921 已关闭为重复候选。#914 只占用研究文档边界，保持 advisory，待补 seed、GPUHub job、命令和公开 artifact/hash 后再讨论复现或晋级。


#925 研究文档已释放其认领边界，保持 advisory。治理刷新已合入，docs/coordination/认领已释放。

QA 更新（12:56 UTC）：#1018 browser 修复合入 `8f22f622`（三项 CI 全绿）并释放关联认领；#968 治理账本已在 `d441c8b3` 合入；#1008 archive 批次已在 `41f2fcb1` 合入并释放其六个文件认领；#1010 已在 `106e1f17` 合入、#997 已在 `ab2e3962` 合入并释放 DR harness 文件认领；#1001/#1002 已在 `53aaba42`/`0d21e83b` 合入并释放 Clippy 基线认领；PR #1024（obs 批次，4 原子提交）当前开放，开放 Issue 14 个；obs 波次短期认领 `kernel/src/obs/sink.rs`、`projection.rs`、`panel.rs`、`kernel/tests/obs.rs` 与 `docs/OBSERVABILITY.md`；本账本刷新仅占用 `docs/coordination/`。
