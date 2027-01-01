# 文件认领

更新时间：2027-01-01 08:35 UTC

当前没有占用核心代码文件的长期认领。已合入任务 #779、#780、#781、#782、#784、#785、#786、#787、#799、#801、#802、#804、#806、#807、#818、#823、#824、#825、#829、#832、#833、#839、#840、#844、#846、#847、#848、#853、#856、#864、#866、#867、#868、#869、#872、#875、#877、#881、#882、#883、#884、#895、#897、#899、#900、#909、#910、#911、#912、#913、#914、#918、#922 已释放原认领。#921 已关闭为重复候选。文档刷新任务只占用 `docs/coordination/`，完成本 PR 后释放。

| 任务 | 分支 | 基线 | 独占文件 | 共享文件 | 释放条件 |
|---|---|---|---|---|---|
| qa-triggers-periodic-wave1 | `qa/triggers-periodic-wave1` | `df5ca0f5` | `kernel/src/triggers.rs`、`kernel/tests/kernel_contract.rs` | `docs/coordination/` | PR #959 独立复核并合并/关闭后释放 |
| firefox-host-job | 未认领 | 需重查 | `browser/firefox-adapter.mjs` 和 Host 启动边界 | 先查 #717 | owner 交付并验证 |
| appcontainer-acl-contract | 未认领 | 需重查 | `kernel/src/isolation.rs` | Windows 测试边界 | 设计取舍明确并交付 |
| recovery-attribution | 未认领 | 需重查 | `kernel/src/checkpoint.rs` 和 recovery tests/docs | `docs/coordination/` | 认领前先写调用方与反例 |

旧 PR 的 head 分支不自动获得当前文件认领。任何任务在修改共享热点前都要更新本表。

本次复核已释放 #909–#914、#918 和 #922 的代码文件认领。#921 已关闭为重复候选。#914 只占用研究文档边界，保持 advisory，待补 seed、GPUHub job、命令和公开 artifact/hash 后再讨论复现或晋级。


#925 研究文档已释放其认领边界，保持 advisory。治理刷新已合入，docs/coordination/认领已释放。

本轮为 PR #959 认领 `kernel/src/triggers.rs` 与 `kernel/tests/kernel_contract.rs`；文档刷新分支仅占用 `docs/coordination/`（CURRENT/MERGE_QUEUE/CLAIMS），PR 提交后释放。#938/#956/#957/#958 均为已关闭聚合项，不保留代码认领。
