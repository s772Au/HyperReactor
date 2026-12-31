# 文件认领

更新时间：2026-12-31 22:08 UTC

当前没有占用核心代码文件的长期认领。已合入任务 #779、#780、#781、#782、#784、#785、#786、#787、#799、#801、#802、#804、#806、#807、#818 已释放原认领。文档刷新任务只占用 `docs/coordination/`，完成本 PR 后释放。

| 任务 | 分支 | 基线 | 独占文件 | 共享文件 | 释放条件 |
|---|---|---|---|---|---|
| public-coordination-refresh | `codex-infra/post-818-governance-refresh-r1` | `13a43eaf` | `docs/coordination/` | 无 | 本 PR 合入或撤回 |
| firefox-host-job | 未认领 | 需重查 | `browser/firefox-adapter.mjs` 和 Host 启动边界 | 先查 #717 | owner 交付并验证 |
| appcontainer-acl-contract | 未认领 | 需重查 | `kernel/src/isolation.rs` | Windows 测试边界 | 设计取舍明确并交付 |
| recovery-attribution | 未认领 | `13a43eaf` | `kernel/src/checkpoint.rs` 和 recovery tests/docs | `docs/coordination/` | 认领前先写调用方与反例 |

旧 PR 的 head 分支不自动获得当前文件认领。任何任务在修改共享热点前都要更新本表。
