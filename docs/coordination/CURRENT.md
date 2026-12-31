# 当前主线

更新时间：2026-12-31 21:17 UTC
核验基线：`origin/main` `3eb37994263937d9f5a40defc7d22a7b1e9f4bdd`

## 已核验完成

- Token 解析、审批撤销、JPEG 上限、SSE 边界、Win32 `STILL_ACTIVE` 和语音桥接证据门禁已有实现与回归。
- Unix adapter lifecycle #779、Linux adapter CI #785、AssemblyCache 上限 #786、kernel/contract/host/trigger 性能增量 #780–#782、#784、#787 已合入当前 main。
- 治理入口 #790、operator 重复鉴权头回放测试 #792、provenance 回放测试 #793，以及 #789/#795 的安全改动已在其他协作线合入。当前主线经过本地合并后回归：adapter 21、obs 48、obs_report 22、request_cache 27、transport 85 全部通过，`cargo check --all-features --all-targets` 通过。
- AssemblyCache 当前有条目数、驻留字节数和 LRU 限制。默认值及显式 `CacheLimits` 均由 `request_cache` 测试覆盖。
- kernel 精简 #799 已合入，移除了未读取的 `InProcRunner.frames` 状态，将 `ImageSlots::push` 限定为测试接口，并为 SQLite 专用集成测试补齐 `required-features`。默认和 `--no-default-features` 的 all-targets 检查均通过。
- 归档 ACL 修复 #801 已合入，读、编辑和写入检查现在沿递归的 `parent`/`edited_into` 闭包覆盖编辑分支。`context_acl` 23 项回归与 `cargo check --all-features --all-targets` 均通过。
- 恢复合约测试清理 #802 已合入，删除未使用导入和未调用的 `revise` helper，保持运行时行为不变。

## 工作组交接状态

- **G 项目治理与精简**：治理入口 #790 已合入。当前工作组还有根目录旧 TypeScript 原型迁移、默认测试脚本收窄和少量低风险 Rust 清理。#801 与 #802 已落主线，新的 feature 矩阵 cfg 清理需经过独立 PR 验收后才能计入当前事实。
- **M 模型与神经网络**：本地训练波次已完成双机四卡并行和失败对照。文本/音频意图头、目标识别、运动预测和双工策略都保持无副作用。结果只写入本地接续目录，尚未把权重或私有原始数据放入公共仓库，也未接入 Trigger 权限或设备动作。
- **H Harness 与 RSI**：A0 已验证一次受控 DeepSeek 请求，模型请求 1 次、设备动作 0、权限变化 0。A1 任务、提案捕获和独立验收器已就绪，当前能力仍是 A0，不能把一次模型输出当作独立负责或递归改进能力。
## 当前未闭合

| 项目 | 状态 | 证据或下一步 |
|---|---|---|
| Firefox Host → Windows Job | blocked | typed refusal 已交付，真实 Host→Firefox hello 到 bye、进程清理仍需可复现 Windows 环境 |
| AppContainer ACL 生命周期 | blocked | Issue #738 仍需先确定临时目录所有权与撤销契约，不能用猜测恢复整个 DACL |
| 审计归因和组合恢复 | available | Issue #10，需要 effects、round、receipt 关联及 pending/uncertain 进程退出回归 |
| Debian x86-64 基线 | blocked | Issue #481，等待公开可复现环境和构建记录 |
| Phase 2 决策 | blocked | Issue #493 的产品取舍不由协作者代替决定 |
| GPUHub 文字/音频 fast path | done（规则基线） | Issue #727 的规则与失败模型记录可复现；未把结果宣称为真实 ASR 或已晋级模型 |
| 真实麦克风、实时 ASR、真人重叠、跨进程 sidecar | not tested | 只接受真实设备和可复现授权环境的证据 |
| 真实供应商、AppContainer 正向路径、x64 部署 | not tested/blocked | 没有可复现环境时保持该状态 |

## 开放 PR 处理原则

- #795 与 #789 的凭据脱敏和 URL 边界安全改动已由其他协作线合入。原 #788 已由 #795 在当前主线重放并合入。本工程线未参与这些安全改动的实现或评估。
- #799 的工作代码精简与 feature 矩阵修复已合入当前 main，相关认领已释放。#801 的归档 ACL 修复与 #802 的测试清理也已合入，相关认领释放。
- 其余历史 `dsh/`、`feat/` 和旧 `codex-infra/` PR 先按 `MERGE_QUEUE.md` 重查 owner、调用方、当前 main 基线和独立测试，再决定重放、替代或关闭。开放状态不代表可合入。

## 下一次复核点

1. `git fetch origin --prune` 后核对当前 main、开放 PR、工作树和真实调用方。
2. 新代码任务先认领文件边界，再跑定向测试、`git diff --check`、敏感信息扫描和独立复核。
3. 合并后在同一变更中刷新本目录和本地断点，避免历史 SHA 继续作为当前事实。
