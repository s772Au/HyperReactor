# 可认领任务

更新时间：2027-01-01 06:22 UTC
状态值使用 `available`、`claimed`、`blocked`、`review`、`done`。认领前必须先更新 `CLAIMS.md`。

| ID | 优先级 | 目标 | 独占文件或目录 | 验收 | 状态 |
|---|---|---|---|---|---|
| infra-cache-bounds | P1 | 为 AssemblyCache 增加条目数、字节数和 LRU 上限 | `kernel/src/request_cache.rs`, `kernel/tests/request_cache.rs`, `docs/REQUEST-ASSEMBLY.md` | `cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test request_cache` | done（#786） |
| kernel-warning-and-feature-gates | P1 | 清理未读取 runner 状态并声明 feature-specific 测试边界 | `kernel/Cargo.toml`, `kernel/src/host/`, `kernel/src/transport/` | 默认与 `--no-default-features` all-targets 检查、定向单测 | done（#799） |
| archive-acl-closure | P1 | 覆盖归档编辑分支的递归 ACL 闭包并保持非 Host 拒绝语义 | `kernel/src/history.rs`, `kernel/tests/context_acl.rs`, `docs/ARCHIVE-HOST.md`, `docs/CONTEXT-ACL.md` | `context_acl` 23 项回归、all-targets 检查、diff 检查 | done（#801） |
| recovery-test-warning-cleanup | P2 | 删除恢复合约测试中的未使用导入和未调用 helper | `kernel/tests/recovery_operator_contract.rs` | 定向 check、diff 检查 | done（#802） |
| feature-cfg-cleanup | P1 | 收窄 SQLite 专用 field、archive 和 trace helper 的 feature 边界 | `kernel/src/field_acl.rs`, `kernel/src/host/mod.rs`, `kernel/src/host/trace.rs` | no-default/ureq/browser-host/all-features all-targets 检查、定向单测 | done（#804） |
| feature-warning-cleanup | P1 | 收窄 recovery 与 browser-host 的剩余 feature-specific warning | `kernel/src/host/recovery.rs`, `kernel/src/media/codec.rs`, `kernel/src/prompt.rs` | no-default/all-features check、384/420 库测试 | done（#807） |
| trigger-hotpath-borrowing | P2 | 重放 risk 与 budget compaction 的借用/缓冲复用优化 | `kernel/src/security/risk.rs`, `kernel/src/budget/compaction.rs` | risk/budget/security 定向测试、all-targets check | done（#806） |
| trigger-origin-recovery-replay | P2 | 重放来源分类与恢复覆盖的低分配热路径优化 | `kernel/src/security/origin.rs`, `kernel/src/host/recovery.rs` | origin 9、host recovery 29、program pending recovery 2、all-targets、CI | done（#818） |
| trigger-contract-hotpath-replay | P2 | 重放 Trigger 解析与权限扫描低分配优化 | `kernel/src/contract/tg.rs`, `kernel/src/contract/perm.rs` | contract_perm 18、contract_tg 11、all-targets、CI | done（#823） |
| macros-obs-hotpath-replay | P2 | 重放宏步骤轮询与观测 sink 所有权优化 | `kernel/src/macros/step_host.rs`, `kernel/src/obs/sink.rs` | macro_steps 34、obs 48、direct_macro 48、all-targets、CI | done（#824） |
| release-verification-matrix | P2 | 明确默认 PR 门禁与扩展发布验证边界 | `docs/RELEASE-MATRIX.md`, `docs/TESTING.md` | 脚本、Rust 测试目标和 CI 引用审计 | done（#825） |
| trigger-cold-start-index | P2 | 收窄 cold-start exclusion 的重复扫描 | `kernel/src/triggers.rs`, `kernel/tests/candidate_source.rs` | skipped-handle 与 candidate-source 定向测试、当前 main CI | done（#829） |
| stdio-cancellation-replay | P2 | 重放 stdio 取消和 framing 热路径 | `kernel/src/adapter/stdio.rs` | adapter lifecycle、trigger regression、当前 main CI | done（#832） |
| macros-obs-current-main-replay | P2 | 在最新主线重放宏步骤和 observability 优化 | `kernel/src/macros/step_host.rs`, `kernel/src/obs/sink.rs` | core、trigger-regression、unix-adapter CI | done（#833） |
| duplex-gpuhub-evidence | P2 | 记录 GPUHub 规则与模型 fastpath 的公开对照 | `research/duplex/hyperreactor/` | 证据文件、覆盖率摘要、无私密工件 | done（#839） |
| research-fastpath-coverage | P2 | 补 same-fixture fastpath 覆盖摘要 | `research/duplex/hyperreactor/coverage.json` | 公开 JSON/Markdown 证据可复现 | done（#840） |
| firefox-host-job | P1 | 修复或明确拒绝 Firefox 在 Windows Job 中的正式 Host 路径 | `browser/firefox-adapter.mjs`, Host 启动相关文件 | Issue #717 的 hello 到 bye、进程清理、Chromium 回归 | blocked |
| appcontainer-acl-contract | P1 | 为 ACL grant/drop 选择可证明的生命周期契约 | `kernel/src/isolation.rs`, Windows 集成测试和安全文档 | Issue #738 先完成契约选择，再做正向和失败清理回归 | blocked |
| recovery-attribution | P1 | 补 round、effect、receipt 的审计关联和组合恢复场景 | `kernel/src/checkpoint.rs`, recovery tests/docs | Issue #10 的迟到 abort、reload、无重放证据场景 | available |
| debian-baseline | P2 | 记录当前 main 的 Debian x86-64 构建和测试基线 | Issue #481、公开证据文件 | 环境、SHA、命令、时间、失败原因齐全 | blocked |
| gpu-fastpath-baseline | P2 | 维护文字/音频规则 fast path 的公开基线和停止条件 | Issue #727、公开实验产物 | 提交、版本、种子、夹具、指标、停止条件齐全 | done（规则基线） |
| public-coordination-refresh | P2 | 合并后刷新主线、任务和 PR 基线 | `docs/coordination/` | 同一变更同步 CURRENT、TASKS、CLAIMS、MERGE_QUEUE | done（本次刷新） |
| resident-transport-length | P1 | 用公开 stub 复现同一 Resident Host 多轮 transport failed:length | `kernel/src/transport/`, resident tests, docs | #888 已覆盖同连接短 Content-Length，继续补真实多轮对应和 no-replay 证据 | review（#888，Issue #854） |
| resident-function-call-stub | P1 | 为 Responses function_call 解析补无密钥 stub 回归 | `kernel/src/host/`, resident tests | 当前 main 已覆盖 function_call、普通文本、身份冲突、缺失和重复完成 | done（#855） |
| journal-lock-lease-race | P1 | 维护 revocation journal lease 的并发安全和回收边界 | `kernel/src/history.rs`, history lock tests | #875 已合入，shared lease 不误删，CI 全绿 | done（#875） |
| minds14-real-paired-replay | P2 | 复核双 GPUHub MINDs14 paired replay 与安全边界 | `research/duplex/` | #872 已合入，固定 data/split hash、来源许可、execution_authorized=false | done（#872） |
| specialist-synthetic-evidence | P2 | 审查 target/motion specialist synthetic evidence | `research/duplex/hyperreactor/`, docs | 只保留 read-only/advisory，补复现和环境边界后再转 Ready | claimed（#876 draft） |
| windows-temp-repro | P2 | 记录 Windows 测试环境可写 TEMP/TMP/TMPDIR 前提 | `docs/TESTING.md` | #877 已合入公开可复现命令，不改生产路径 | done（#877） |
| trigger-slot-index-replay | P2 | 复用已注册 scheduler slot index，减少 Host 查找扫描 | `kernel/src/host/guards.rs`, `kernel/src/host/mod.rs`, `kernel/src/host/program.rs` | core、trigger-regression、unix-adapter 全绿且保持 generation/state 校验 | done（#881） |
| public-readme-path-redaction | P2 | 从公开研究 README 移除内部工作区名 | `research/duplex/README.md` | #883 当前 main 三组 CI 全绿，无私有路径或工件 | done（#883） |
| nested-readme-path-redaction | P2 | 清理嵌套研究 README 的内部训练工作区名 | `research/duplex/hyperreactor/README.md` | 外部本地输出边界、无私有路径或工件 | done（#884） |
| coordination-index-refresh | P2 | 合并后同步公开协作索引和主线 SHA | `docs/coordination/` | CURRENT、TASKS、CLAIMS、MERGE_QUEUE、EXPERIMENTS 同一 PR 同步 | done（#883） |
| gpu-co-residency-replay | P2 | 记录 ASR 与 detector 共驻回放边界 | `research/duplex/hyperreactor/README.md` | 公开样本、无执行授权、共驻指标和 promotion limits | done（#897） |\n\n历史性能 PR 已合入的行为不要重复认领。Firefox、AppContainer、真实供应商和真实 ASR 需要特定环境或产品决策时保持 `blocked`，不要用合成结果替代证据。


| governance-legacy-cleanup | P2 | 隔离旧 TypeScript 原型并收窄默认入口 | G 工作组未提交工作树 | 独立分支、迁移回归、默认/legacy 测试和审计均通过 | claimed |
| model-specialists-local-wave | P2 | 记录模型训练结果与晋级边界 | 本地接续目录，不写入公共仓库权重 | 公开结果摘要、数据许可、失败对照和无副作用契约齐全 | review |
| harness-a1-promotion | P1 | 让 Harness 的模型提案可被独立验收 | H 工作组未提交工作树、`docs/coordination/`、`tools/` | A1 提案带基线哈希、限定路径、动作上限，独立回放通过后才可升级 | review |
| resource-runtime-identities | P1 | 为资源租约绑定隔离 runtime identity | `research/ops/`, `docs/` | focused scheduler tests、拒绝路径和独立复核 | done（#856） |

| resident-transport-length | P1 | 复现同一 Host 多轮 `transport:length` 并保持不重放 | `kernel/src/transport/`, Resident Host tests | #888 loopback fixture 已合入，仍需真实多轮对应和 no-replay 回归 | review（Issue #854） |
| responses-function-call-fixture | P1 | 补 Responses function_call 无密钥解析回归 | `kernel/src/transport/`, model/host tests | 当前 main 已覆盖 function_call、普通文本、身份冲突、缺失和重复完成 | done（#855） |


## 2027-01-01 合并结果

| ID | 目标 | 验收边界 | 状态 |
|---|---|---|---|
| archive-recovered-writer-queue | 归档恢复 writer queue | 定向恢复回归与 CI | done（#909） |
| deferred-intents-cancel-revocation | 停止、取消和撤销后的 deferred intents | 拒绝优先、无重放回归 | done（#910） |
| planned-positions-overflow | 扩大 planned positions 容量计算 | 边界回归与 CI | done（#911） |
| browser-json-context-release | 收窄 browser JSON context 与 turn release 生命周期 | 浏览器回归与资源释放检查 | done（#912） |
| sse-terminal-event-kind | 统一 SSE terminal event kind 失败诊断 | transport 回归与文档同步 | done（#913） |
| specialist-third-wave-evidence | 记录第三波 specialist robustness 观察 | synthetic/read-only/advisory，补 provenance 前不得晋级 | review（#914） |
| browser-stream-failure-cleanup | 清理浏览器失败流的 turn/stream 资源 | 定向浏览器回归与 32-bit planned positions 回归 | done（#918） |
| specialist-host-observation | 在 Host 入口验证 specialist observation provenance 与生命周期 | effect-free advice、拒绝优先级、serde 回归 | done（#922） |


## 2027-01-01 合并结果补充

| ID | 目标 | 验收边界 | 状态 |
|---|---|---|---|
| slue-hvb-real-frozen-head | 记录 SLUE-HVB 真实数据冻结头校准基线 | license、hash、overlap abstention、无 stop/redirect 晋级 | done（#925，research-only） |
| governance-final-refresh | 同步五份治理索引到当前 main | CURRENT、TASKS、CLAIMS、MERGE_QUEUE、EXPERIMENTS | done（#926） |
