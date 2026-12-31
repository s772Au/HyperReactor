# 文件认领

更新时间：2026-12-31 19:32 UTC

| 任务 | 分支 | 基线 | 独占文件 | 共享文件 | 释放条件 |
|---|---|---|---|---|---|
| infra-cache-bounds | `codex-infra/recover-requirements` | `19690fe1` | `kernel/src/request_cache.rs`, `kernel/tests/request_cache.rs`, `docs/REQUEST-ASSEMBLY.md` | 无 | PR #786 合入或撤回 |
| public-coordination-refresh | `codex-infra/recover-requirements` | `19690fe1` | `docs/coordination/` | 无 | PR #786 合入或撤回 |
| firefox-host-job | 未认领 | 需重查 | `browser/firefox-adapter.mjs` 和 Host 启动边界 | 先查 #717 | owner 交付并验证 |
| appcontainer-acl-contract | 未认领 | 需重查 | `kernel/src/isolation.rs` | Windows 测试边界 | 设计取舍明确并交付 |

旧 PR 的 head 分支不自动获得当前文件认领。任何任务在修改共享热点前都要更新本表。
