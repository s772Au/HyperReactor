# 可认领任务

状态值使用 `available`、`claimed`、`blocked`、`review`、`done`。认领前必须先更新 `CLAIMS.md`。

| ID | 优先级 | 目标 | 独占文件或目录 | 验收 | 状态 |
|---|---|---|---|---|---|
| infra-cache-bounds | P1 | 为 AssemblyCache 增加条目数、字节数和 LRU 上限 | `kernel/src/request_cache.rs`, `kernel/tests/request_cache.rs`, `docs/REQUEST-ASSEMBLY.md` | `cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test request_cache`，检查驻留字节不超过上限 | review |
| firefox-host-job | P1 | 修复或明确拒绝 Firefox 在 Windows Job 中的正式 Host 路径 | `browser/firefox-adapter.mjs`, Host 启动相关文件 | Issue #717 的 hello 到 bye、进程清理、Chromium 回归 | blocked |
| appcontainer-acl-contract | P1 | 为 ACL grant/drop 选择可证明的生命周期契约 | `kernel/src/isolation.rs`, Windows 集成测试和安全文档 | Issue #738 选定契约后做正向和失败清理回归 | blocked |
| recovery-attribution | P1 | 补 round、effect、receipt 的审计关联和组合恢复场景 | `kernel/src/checkpoint.rs`, recovery tests/docs | Issue #10 的合并冲突、迟到 abort、reload、无重放证据 | available |
| debian-baseline | P2 | 记录当前 main 的 Debian x86-64 构建和测试基线 | Issue #481、公开证据文件 | 环境、SHA、命令、时间、失败原因齐全 | blocked |
| gpu-fastpath-baseline | P2 | 维护文字/音频规则 fast path 的公开基线和停止条件 | Issue #727、PR #748/#755、公开实验产物 | 提交、版本、种子、夹具、指标、停止条件和恢复命令齐全 | done |
| public-coordination-refresh | P2 | 合并后刷新主线、任务和 PR 基线 | `docs/coordination/` | 每次合并后更新时间、SHA、状态和释放认领 | review |

Firefox、AppContainer、真实供应商和真实 ASR 需要特定环境或决策时，任务保持 `blocked`，不要用合成结果替代证据。
