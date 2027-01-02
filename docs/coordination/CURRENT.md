# 当前主线

更新时间：2027-01-02 08:26 UTC
核验基线：`origin/main` `9d7cb69496ee5014a4bced0b6c4d11d101a962cf`

## 已核验完成

- Token 解析、审批撤销、JPEG 上限、SSE 边界、Win32 `STILL_ACTIVE` 和语音桥接证据门禁已有实现与回归。
- Unix adapter lifecycle #779、Linux adapter CI #785、AssemblyCache 上限 #786、kernel/contract/host/trigger 性能增量 #780–#782、#784、#787 已合入当前 main。
- 治理入口 #790、operator 重复鉴权头回放测试 #792、provenance 回放测试 #793，以及 #789/#795 的安全改动已在其他协作线合入。当前主线经过本地合并后回归：adapter 21、obs 48、obs_report 22、request_cache 27、transport 85 全部通过，`cargo check --all-features --all-targets` 通过。
- AssemblyCache 当前有条目数、驻留字节数和 LRU 限制。默认值及显式 `CacheLimits` 均由 `request_cache` 测试覆盖。
- kernel 精简 #799 已合入，移除了未读取的 `InProcRunner.frames` 状态，将 `ImageSlots::push` 限定为测试接口，并为 SQLite 专用集成测试补齐 `required-features`。默认和 `--no-default-features` 的 all-targets 检查均通过。
- 归档 ACL 修复 #801 已合入，读、编辑和写入检查现在沿递归的 `parent`/`edited_into` 闭包覆盖编辑分支。`context_acl` 23 项回归与 `cargo check --all-features --all-targets` 均通过。
- 恢复合约测试清理 #802 已合入，删除未使用导入和未调用的 `revise` helper，保持运行时行为不变。
- feature 矩阵 cfg 清理 #804 已合入，将 SQLite 专用的 field ACL、archive root-read 和 trace 审计 helper 限定在对应 feature 下。no-default、ureq-only、browser-host-only、all-features all-targets 检查与定向单测均通过。
- warning 收窄 #807 已合入，SQLite-only recovery helpers 与 browser-host decode budget 已限定在对应 feature。no-default 与 all-features 的库测试分别为 384 passed / 1 ignored 和 420 passed / 1 ignored，剩余仅 `host/mod.rs:1322` 的既有 `unused_mut`。
- 触发器性能重放 #806 已合入，risk、budget compaction 的关键路径改为借用与复用缓冲，risk 2 项、budget 30 项、security 78 项定向测试和 all-targets check 均通过。
- 触发器来源与恢复覆盖优化 #818 已合入，基于当前 main 重放 #810 的独立候选，origin 9、host recovery 29、program pending recovery 2 项定向测试，全目标检查和 GitHub Actions run 53044474869 均通过。
- contract 热路径重放 #823 已合入，`contract_perm` 18、`contract_tg` 11、all-targets 与 CI run 53049340752 均通过。
- macros/obs 热路径重放 #824 已合入，`macro_steps` 34、`obs` 48、`direct_macro` 48、all-targets 与 CI run 53050358189 的 core、trigger-regression、unix-adapter 均通过。
- 发布验证矩阵 #825 已合入，明确默认 PR 门禁、扩展发布检查和 Firefox Host → Windows Job 的阻断边界。

## 工作组交接状态

- **G 项目治理与精简**：治理入口 #790 已合入。当前工作组还有根目录旧 TypeScript 原型迁移、默认测试脚本收窄和少量低风险 Rust 清理。#801、#802、#804、#807、#806、#818、#823、#824 与 #825 已落主线，#810/#811、#814/#817/#822 已作为过时重复候选关闭。剩余 warning 只保留一处既有 mut，未把大文件结构拆分误报为完成。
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
- #799 的工作代码精简与 feature 矩阵修复已合入当前 main，相关认领已释放。#801 的归档 ACL 修复、#802 的测试清理、#804/#807 的 feature cfg 清理、#806 的触发器性能重放、#818 的来源/恢复路径优化、#823 的 contract 优化和 #824 的 macros/obs 优化也已合入，相关认领释放。#810/#811、#814/#817/#822 为过时或重复候选，已关闭并保留取代关系。
- 其余历史 `dsh/`、`feat/` 和旧 `codex-infra/` PR 先按 `MERGE_QUEUE.md` 重查 owner、调用方、当前 main 基线和独立测试，再决定重放、替代或关闭。开放状态不代表可合入。

## 下一次复核点

1. `git fetch origin --prune` 后核对当前 main、开放 PR、工作树和真实调用方。
2. 新代码任务先认领文件边界，再跑定向测试、`git diff --check`、敏感信息扫描和独立复核。
3. 合并后在同一变更中刷新本目录和本地断点，避免历史 SHA 继续作为当前事实。
## 当前待验证问题

- Issue #854 `transport failed:length`：同一 Resident Host 多轮请求的响应长度/连接复用兼容性待用公开 stub 复现，禁止自动重试动作。
- Issue #855 `function_call`：Responses function-call 解析需要无密钥 stub 回归，普通文本必须保持非动作结果。

## 本次接续（2026-12-31）

- #829 cold-start exclusion 索引、#832 stdio replay 与 #833 macros/obs replay 已在当前 main 合入，core、trigger-regression、unix-adapter 均全绿。
- #843 从 #838 重放的单文件 Trigger 广播预分配已在 CI 全绿后合入当前 main。
- #839 和 #840 只补充公开 duplex 研究证据，未改变运行时权限或设备行为。
- #856 已将独立 run/profile/observation identity 写入公共租约格式，旧计划保持兼容，路径仍由本地适配器私有映射。
- Dragonrange 无外部模型长测已验证 5 次失败路径可停止、3 个独立 profile 可并发且停止后无 Host 残留，15 秒单进程 WS/handles/threads 稳定。原始日志和配置只保留在机器本地。
## 2027-01-01 当前接续

- #867 Trigger scheduler/journal 分片、#868 fusion replay helper、#869 Speech-MASSIVE 60 类保守映射探针、#872 MINDs14 双 GPUHub paired replay、#875 journal lease 并发修复和 #877 Windows 可写 TEMP/TMP/TMPDIR 测试前提均已合入当前 main。
- #872 证据固定 seed、数据和 split hash，执行授权全为 false，未提交音频或权重。README 保留原 AV decision/playback/训练入口，并补充 PolyAI/MINDs14 数据集卡、CC-BY-4.0 和准确离线复现命令。
- #875 在 core、trigger-regression、unix-adapter 全绿后合入。它在注册表锁内二次确认强引用数，回收 dead Weak，并覆盖 shared lease，避免 Drop 与 lookup 交错时误删仍在使用的 mutex。
- #876 target/motion specialist evidence 保持 Draft，当前只声称 synthetic、read-only、advisory。转 Ready 前需补复现命令、PyTorch/CUDA 版本和本地 checkpoint/hash 边界。
- #881 已合入，Host guard、live handle 和 program endpoint 复用 scheduler slot index，保留 generation/state 校验，core、trigger-regression、unix-adapter 全绿。
- #882 的公开 README 路径脱敏已由 #883 基于当前主线重做并合入，旧基线候选关闭。
- #883 已合入，协作索引、任务表、认领表、合并队列和实验索引均以当前 main 记录，三组 CI 全绿。
- #888 已合入，新增同一 TCP 连接短 Content-Length 的 loopback 回归，保持 no-retry 语义。
- #884 已移除嵌套研究包 README 中剩余的内部训练工作区名，保留外部本地输出边界。
- Issue #854 继续追踪同一 Resident Host 多轮 transport failed:length，禁止自动重试动作。#888 已加入同连接短 Content-Length loopback 证据，真实多轮根因仍待对应，保持开放。
- 历史大体量或过时 PR #286、#273、#270、#449、#578、#417、#248 已关闭并保留历史提交。#256 已关闭并保留分支与审查记录，后续若重做需基于当前 main 另开窄 PR。
- Issue #855 已完成无密钥 Responses function_call 回归核验，普通文本保持非动作，已关闭。
- Dragonrange synthetic long-test 已完成五次失败路径、句柄/内存采样和浏览器/桌面合同回归。原始日志仍只在机器本地，不把该证据扩大为真实供应商 SLA。

## PR 清理记录（2027-01-01）

- 关闭 #286、#273、#270、#449、#578、#417、#248 的评论已说明取舍和重新开启条件。关闭不删除提交、证据或研究结论。
- #854 不因合成 loopback 夹具而宣称根因已定位。当前 transport 对不完整响应保守失败，禁止自动重试模型动作。
- #892 GPUHub 本地音频回放边界、#893 协调基线和 #896 文档基线刷新均已合入。#897 GPUHub ASR/检测共驻回放文档和 GPUHub OCR smoke 文档（#900）也已合入，明确为公开样本、闭合 admission、无执行授权的 advisory 观察。
- #895 GPUHub local detector smoke 已合入，只覆盖 procedural fixture、拒绝探针和有界内存，不代表真实 UI 或相机准确率。Issue #894 记录 P07 启动 anchor 与静态像素夹具时序的区分。#256 已关闭，避免过时的 CUDA-only OCR 原型继续作为可合入工作。#903 specialist observation envelope 已合入，保持 effect-free，仅作为研究边界。

## 公开协作边界

动态任务只以本目录、GitHub Issue、分支、PR 和 CI 为准。研究 PR 必须写清数据来源、许可、hash、停止条件和未验证平台。代码 PR 必须保持单一逻辑边界，合并前核对当前 main、实际调用方和独立回归。重复或过时候选直接关闭并在评论中保留取代关系。


## 2027-01-01 合并接续（#909–#914）

- #909 归档恢复 writer queue 修复已合入，恢复路径保持 bounded、可取消并复用现有 writer 状态。
- #910 在紧急停止、取消和撤销后收敛 deferred intents，保持拒绝优先、无重放和无权限扩大。
- #911 将 planned positions 的容量计算扩大到 i128，消除边界溢出风险，未改变协议语义。
- #912 清理浏览器 JSON context 与 turn release 的生命周期，保持释放和回执边界。
- #913 统一 SSE terminal event kind 的失败诊断格式，并同步相关文档。
- #914 是第三波 specialist robustness 研究记录。内容只使用 synthetic、read-only、advisory 观察，缺少 seed、GPUHub job、命令和公开 artifact/hash 的完整 provenance，不能进入运行时或发布门槛。
- #918 修复浏览器流收集失败时的 turn/stream 清理，并将 planned positions 极值测试改为架构中立的 usize.try_from 断言。
- #922 将 specialist observation 的 provenance、freshness、confidence、撤销和取消校验放入 Rust Host 的 effect-free 入口，始终 execution_authorized=false，不创建设备动作或回执。
- #921 是与 #922 内容相同的重复候选，已关闭。#923 是过时文档候选，已关闭。
- 当前主线已核验到 `1d31ff36a71a87e252cfc19581f6be4624908329`。没有待合入的代码 PR；本次治理刷新 #926 已合入。


## 2027-01-01 研究接续（#925）

- #925 记录 SLUE-HVB real frozen-head calibration baseline，数据来源、CC BY 4.0、split hash、query/none 映射、overlap abstention 和 execution_authorized=false 边界均已公开。
- 该记录使用 reference transcript，源 taxonomy 没有 stop/redirect 标签，不能解释为 ASR、真人对话、实时延迟或生产 Trigger 准确率。
- 当前主线已核验到 `1d31ff36a71a87e252cfc19581f6be4624908329`，没有待合入的代码 PR；本次治理刷新 #926 已合入。

## 2027-01-01 QA 缺陷治理循环（12:04 UTC）

- 当前核验基线为 `origin/main` `41f2fcb16c22fc7600a3b97c48a3f0726bd3a013`（#1008 archive 批次合入）。#1008 QA archive 批次 3 个原子提交（AR1 `38c37b97`/AR3 `7133b39d`/AR2 `caa756cc`）已在三项 GitHub CI 全绿后合入，独立复核 PASS；#1010 perf(trigger) 已在三项 GitHub CI 全绿后合入 `106e1f17`；#997 DR 长跑 harness 已在三项 GitHub CI 全绿后合入 `ab2e3962`；#1001/#1002 已合入并清理近期 Clippy 基线漂移；MOT17/Whisper/duplex 文档证据批次已推进。main CI 状态以 GitHub 实时为准，不宣称全绿。
- 开放 PR 审计快照 1 个：#968（本账本刷新，docs-only，branch head `ffd7595e`；需在合并前沿最新 main 重放）。#1008、#1010、#997、#1000、#1005 已关闭/合入，不再列为候选。当前无其他开放 PR。
- 已合入 archive 批次（`41f2fcb1`）残余边界：OS 锁完全串行化新版本；旧版 create_new/PID 协议仍有极小 unlink 窗口；恢复 writer 的等待入队可能阻塞维护线程直到健康 writer 排空有界通道；非 Unix/Windows 平台 fail-closed。独立复核要求的两项 AR1 竞态已修复并复测。
- DR Win11 长跑已在镜像提交 `a02508b4860887b73fa2e4251da5699d3e279ada` 执行 `test:infra` 5 轮，5/5 通过，且在 `fd891b06a2ed0dd665df9a38d7e0f71751d50dfb` 又执行 3 轮，3/3 通过、0 超时。两次结果均只作为部署/资源基线，不替代当前提交的 CI。
- 资源观察：旧 DR 记录显示 Node 峰值约 63.5 MiB private、210 handles；当前 main 复测 Node 峰值约 63.07 MiB private、210 handles、17 threads。rustc/linker 峰值约 1.79/0.23 GiB 属构建开销，不能归因于 Host 泄漏。原始日志留在 DR，不上传仓库。
- 开放 Issue 16 个，本轮自动关闭 0 条，按 GitHub 实时状态处理。审计结论必须逐项复现，不能把历史快照直接当成当前缺陷。
- 协作规则：docs-only 账本不修改运行时代码；分支强推前先核对协作者提交，后续优先 fast-forward 或明确恢复祖先关系。

## 2027-01-01 QA 缺陷治理循环（13:00 UTC）

- 当前核验基线为 `origin/main` `6dccea938c2fc178c0fcc5f9b7e05ab7763751e5`（#1024 obs 批次合入）。#1024 QA obs 批次 4 个原子提交 `40c870e1`/`7596d5e1`/`aa1cf166`/`b81e2f60` 已在三项 GitHub CI 全绿后合入，独立复核最终 PASS；#1018 browser busy-stream 修复已合入 `8f22f622`（三项 CI 全绿）；#968 治理账本已在 `d441c8b3` 合入（其账本次级提交链 `589d73a6`/`79bc6b90`/`eea5186f` 等均已保留）；#1008 archive 批次 `41f2fcb1`、#1010 `106e1f17`、#997 `ab2e3962`、#1001/#1002 已合入；#1000/#1005 由 Governance 关闭为 superseded；optical-flow 提交 `5de8586a`/`e710aed6`/`efe3122e` 已推进。main CI 以 GitHub 实时为准，不宣称全绿。
- 开放 PR 审计快照 1 个：#1026（本账本刷新，docs-only；PR base `71b1624e`，已重放到该快照基线）。#1024 已三项 CI 全绿后合入 `6dccea93`，#1018 已合入 `8f22f622`，均从候选移除；无零歧义机械关闭项。
- 已合入 obs 批次（`6dccea93`）残余边界：停机排空共享单一约 5s 截止点（含 1ms 轮询粒度），超预算事件计 dropped 后返回；瞬态重开失败窗口内的事件不重放；Projection trigger 保留上限 256 且满额受保护时跳过新视图；panel 慢车道 8 任务饱和时未分类连接（含未出现完整 POST /estop 前缀的急停）立即 best-effort 503，完整前缀直接进入 control 槽。
- 开放 Issue 14 个（较上一快照 16 个减少 2，均非 QA 机械关闭；#1018 合入关闭其关联项）；本轮自动关闭 0 条，按 GitHub 实时状态处理。审计结论必须逐项复现。
- triggers 跟进（待复现）：audit-triggers 在 `8f22f622` 复核报告 CatchUp→Coalesce 热切可能把最后 owed 同时计为 coalesced 与 trailing，并可能同刻启动 trailing 与 fresh；已认领 `qa-triggers-wave2`，先写确定性红测，再按单缺陷契约边界修复（不改 skip/checkpoint 校验）。

## 2027-01-01 QA 缺陷治理循环（13:44 UTC）

- 当前核验基线为 `origin/main` `17692d25d3bab322e37bcdb3ad5193afd588717b`（#1029 triggers Wave2 合入）。#1029 triggers Wave2 单原子提交 `1951d00a` 已在三项 GitHub CI 全绿后合入，独立复核 PASS，含两条红绿回归（热切双重计数/同刻双发、通用 Coalesce fresh 吸收既有 trailing）；#1028 test(chrome) 已合入 `f1d282da`（三项 CI 全绿）；#1026 治理账本已在 `da9f1158` 合入（PR head `635fb8a3`，保留 13:00 快照与 triggers-wave2 认领）；#1024 obs 批次在 `6dccea93` 合入、#1018 browser 修复在 `8f22f622` 合入；#1008 archive 批次 `41f2fcb1`、#1010 `106e1f17`、#997 `ab2e3962`、#1001/#1002 已合入；#1000/#1005 由 Governance 关闭为 superseded。main CI 以 GitHub 实时为准，不宣称全绿。
- 开放 PR 审计快照 1 个：#1030（本账本刷新，docs-only）。#1029 已合入 `17692d25`，从候选移除；无零歧义机械关闭项。
- triggers Wave2 残余边界：反向 Coalesce→CatchUp 热切遗留 trailing 另开跟进；fresh 吸收事件使用既有 `host_lag` 原因标签，outcome/opportunity/merged_into/账本正确但标签因果近似；测试缺口（旧 trailing 组合、>128 回执截断、legacy owed>len、热切后 checkpoint 恢复）已记录为非阻塞。
- 开放 Issue 11 个；本轮 QA 自动关闭 0 条，按 GitHub 实时状态处理。
- 新 P1 候选（audit-archive 复核，未实现）：合法 `max_catch_up` 无上界，CatchUp 一次调度可生成超过恢复格式上限的 owed_due/TickEvent（例 70000），导出成功但 restore 拒绝，极大值有 OOM 风险；将作为独立契约边界 PR 先红后绿修复，当前 #1030 账本不宣称已修复。

## 2027-01-01 QA 缺陷治理循环（15:08 UTC）

- 当前核验基线为 `origin/main` `a3b210cfce22dbefead783f72ce3e55d5843e77e`（MOT17 target-presence Pareto wave 合入）。#1037 ASR head Pareto 已在 `5e81e2bd` 合入；#1035 P1 后续契约边界修复已在三项 GitHub CI 全绿后合入 `d8a2fa67`（原 head `3e75f634`，跨槽 1,000,000 预算、TickEvent 128、129 边界与 field/CONTRACT/CONFIG/HOST 文档同步）；#1037 已在 `5e81e2bd` 合入；#1031 已在 `c4a6c206` 合入（原 PR head `dc0805a5`，契约上界 65536 与 checkpoint 单槽常量共享）；#1030 治理账本已在 `715514fd` 合入；#1029 triggers Wave2 已在 `17692d25` 合入。
- 开放 PR 审计快照 1 个：#1033（本账本刷新，docs-only）。#1035 已合入 `d8a2fa67`、#1037 已合入 `5e81e2bd`，均从候选移除；#1034 已由作者关闭以免与 #1033 同改 docs/coordination，分支/提交保留，其 Dragonrange 证据已在本账本保留。无零歧义机械关闭项。开放 Issue 11 个，本轮 QA 自动关闭 0 条。
- P1 后续 PR #1035 已在 `d8a2fa67` 合入（独立复核 PASS，7 文件；本地 kernel_contract 61、contract_delta 41、contract_doc 6、host_recovery 29、lib 481/1 ignored、complexity/fmt/Clippy/all-targets 通过），`qa-catchup-debt-p1` 认领释放。#1035 在 #1031 基础上增加跨槽债务总预算 1,000,000 与单槽运行时钳制、每次结算 TickEvent 最多 128 条（fresh Coalesce 吸收的 1 条计入同一预算），并同步 `kernel/src/contract/field.rs`、`docs/CONTRACT.md`、`docs/CONFIG.md`、`docs/HOST.md`。
- Dragonrange infra 长测摘要（基线 `c4a6c206`，由 #1034 转交）：3 轮 `test:infra` 3/3 通过且无超时；每轮候选进程数 13，进程树最大约工作集 51.4–51.5 MiB、PrivateBytes 62.3–62.9 MiB、句柄 226、线程 24；原始日志/JSONL 仅保存在 Dragonrange，不作为泄漏证明或 SLA。
- budget 后续候选（audit-budget 在 `c4a6c206` 复核）：(1) BudgetReport 以饱和 total_tokens 判 fits，`context=u64::MAX` 且 input/reserved_output 溢出时误报 `fits=true, over_tokens=0`；(2) `trim_images` 去 4096 上限后每删一图重测并 `Vec::remove(0)`，大量未 pin 图为 O(n²) 同步阻塞。`qa-budget-wave2` 本地预修提交 `10eef039`（饱和 fits）与 `8d95abc3`（trim 单遍）已提交；独立复核指出 `reserved_output=0` 且 input 已饱和时仍 fail-open、compaction 规划器与 fits 不一致、`docs/BUDGET.md` 过时，实现者正在补修；尚未创建开放 PR。

## 2027-01-01 QA 缺陷治理循环（16:27 UTC）

- 当前核验基线为 `origin/main` `e7b906a0f5fa4f05bce4ba9790d91a86d7cdd74c`（#1049 合并提交；前置研究提交为 `6c2c49b8` Speech Commands Whisper-small wave、`c2059d7d` MINDs14 Whisper-small wave、`88f9e6e3` AMI partial revision）。#1049 obs Wave2 修复以 `c2761d9f` 基于 `88f9e6e3` 完成，三项 GitHub CI 全绿后合并为 `e7b906a0`；合并前主线已推进到研究提交，合并提交未另起独立 push CI，按此证据边界理解。#1043 trim 修复已合入 `b16b3d6b`，#1040 饱和预算修复已合入 `b63ea13b`，#1035 P1 后续 `d8a2fa67`、#1033 `9f1f4f09`、#1041 `aca40f58`、#1037 `5e81e2bd` 均保持已合入。
- 开放 PR 审计快照 1 个：#1044（本账本刷新，docs-only）。#1049 已合入 `e7b906a0`，#1048 已关闭未合入并保留分支与审查证据，作为 #1049 的 superseded 候选。开放 Issue 11 个，本轮 QA 自动关闭 0 条。
- obs 结论：#1049 将 `MAX_TRIGGER_HISTORY=256` 限定为非最新旧代际历史，每个合法 `(kernel,slot)` 的最新代际始终保留，默认单 kernel 上界为 1024+256=1280，`max_rounds>256` 与多 kernel 约束已写入 OBSERVABILITY。独立复核 PASS，PR CI 三 job 全绿；精确本地输出为 obs 56、obs_report 22、lib 487/1 ignored。早先台账中的 obs 54 是旧计数误报，已由 c2761d9f 的复现结果纠正。
- budget 结论：#1040/#1043 已进入主线，`qa-budget-wave2`、`qa-budget-trim` 与 `qa-obs-wave2` 认领均释放，当前仅保留 `docs/coordination/` 认领。
- Dragonrange 追加证据（主 `b16b3d6b`，2027-01-01 15:51:57–15:59:01 UTC）：5 轮 `test:infra` 5/5 通过、无超时；每轮候选进程 17；第 2–5 轮稳定在约 51.2–51.8 MiB 最大工作集、62.4–63.2 MiB private、229 handles、最多 30 threads；第 1 轮含冷编译，`rustc`/linker 约 2.1 GiB 属构建峰值而非运行时泄漏信号；原始日志仅在 Dragonrange。
## 2027-01-01 QA 缺陷治理循环（16:50 UTC）

- 当前核验基线为 `origin/main` `7e7386f778e35b356017c1f49290f61dcb775ee3`（#1044 治理账本合并提交）。#1044 协作者刷新 head `b9915ae0` 后合入 `7e7386f7`；#1049 obs Wave2 已在 `e7b906a0` 合入，三项 PR CI 全绿、独立复核 PASS（精确本地 obs 56、obs_report 22、lib 487/1 ignored）；#1048 已以 superseded 关闭未合入并保留分支/证据；#1043/#1040 已合入；开放 PR 1 个（#1052 本账本刷新/认领，docs-only），开放 Issue 11 个、本轮 QA 机械关闭 0。
- 新 P2 候选（audit-admission 在 `c2059d7d` 复核源码确认）：Resident 每轮只 `take_admission_notices()`，从不 `take_tick_events()`；而 Contract periodic 的 admission 拒绝（`admission_wait`）与正常 Coalesce/hot edit 结算都会向 `tick_events` push，唯一消费者 `Host::dispatch::drain_tick_events` 不在 Resident 路径，长驻进程队列随时间无界增长。已在 CLAIMS 认领 `qa-resident-tick-events`（`kernel/src/resident.rs`、`kernel/tests/verify_resident.rs`），先红后绿修复；不改变公开 Trait/接口签名。
- 本轮只读复审补充：audit-admission 上轮三项已修复项不重复且除 Resident TickEvent 外无新高价值候选；audit-preroll 无新候选；audit-archive 曾报告旧快照 `max_catch_up>65536` 恢复拒绝，但 docs/CONFIG.md:319 与 docs/HOST.md:92 已明确这是 #1035 评审接受的 fail-closed 升级不兼容限制，审计方撤回、不另立 P1；无代码改动。
- 新增 P2 候选（audit-triggers 在 7e7386f7 复核）：CatchUp 终态槽仍保留 `runtime.owed/owed_due`，`outstanding_catch_up_debt` 计入已不可能偿还的死债；d8a2fa67 的跨槽 1,000,000 预算被终态槽永久占用，最终使后续存活 CatchUp Trigger 的 room 恒为 0（只记 skipped/catch_up_limit）。已认领 `qa-catchup-terminal-debt`（triggers.rs/kernel_contract.rs/CONFIG/HOST），先红后绿；不修改已接受的总量上界与旧快照 fail-closed 校验。
- 新增 P2 候选（audit-budget 在 7e7386f7 复核）：`plan_compaction` 的饱和总量保护仅在 `limit==u64::MAX` 生效；当 `limit < u64::MAX` 且 total_tokens 为 u64::MAX 溢出哨兵时，planner 用 `saturating_sub(freed)` 从哨兵扣成本，可得到 after_tokens=0/Fits 并发出破坏性 Delete，而真实剩余仍超限。已认领 `qa-budget-saturated-plan`（compaction/estimate/budget tests/BUDGET），先红后绿。
- obs 只读复审：projection #1049 及 sink/panel/report 无新回归；audit-obs 另报 durable audit journal 队列满时静默丢弃与计数混算，涉及“未超 max_bytes 是否承诺不丢”与 emit 延迟的契约取舍，本轮记录为待决策候选，不认领、不擅自改变异步丢弃契约。
- 认领状态：`qa-budget-wave2`、`qa-budget-trim`、`qa-obs-wave2` 均已释放；当前 `docs/coordination/` 与 `qa-resident-tick-events`（resident.rs/verify_resident.rs）、`qa-catchup-terminal-debt`、`qa-budget-saturated-plan` 三个短期认领。

## 2027-01-01 QA 缺陷治理循环（17:17 UTC）

- 当前核验基线为 `origin/main` `f0f51a18e86282331d6f36922daee0dfae34c1f6`（#1056 budget 修复合入 `8dcd5fa6` 后的 research 提交）。#1056 fix(budget): fail closed on saturated totals at smaller contexts 在 Governance review PASS 与三项 CI 全绿后 squash 合入 `8dcd5fa6`；预算饱和总量在任何 limit 下均不再发出破坏性移动，`qa-budget-saturated-plan` 认领已释放。
- 开放 PR 审计快照 2 个：**#1053**（本账本刷新，docs-only）与 **#1055**（Resident TickEvent 排空，head `438bf329`，base `6cd272cc`，仅 `kernel/src/resident.rs`，Governance review PASS，GitHub CI 运行中）；#1052 已作为 superseded 关闭未合入（#1055 交付同一 Resident 修复，分支/证据保留）；#1056 已合入。开放 Issue 11 个，本轮 QA 机械关闭 0。
- CatchUp 终态债 P2 进展（本地提交 `48404bc1`，尚未建 PR）：实现终态结算 owed→skipped、≤128 收据并清空 owed/owed_due；根代理验证 kernel_contract 62、targeted 1、check/lib 测试、fmt/Clippy/complexity 全通过；独立复核结论为有条件 PASS，要求移除 `discard_pending_offer(reason == "revoked")` 字符串钩子，改为在 `Kernel::revoke` 终态判定后显式结算。已把 `kernel/src/lib.rs` 加入 `qa-catchup-terminal-debt` 认领；旧快照中已终态槽的死债在升级后需待槽复用/删除才释放，将在 CONFIG/HOST 明确为残余，不静默改写恢复历史。
- obs 只读复审补充：projection #1049 及 sink/panel/report 无新回归；audit-obs 报告 durable audit journal 队列满时静默丢弃且计数与上限丢弃混算，但修复需要在“阻塞背压”与“允许异步丢弃并拆独立计数”之间做契约取舍，继续列为待决策候选，不认领。
## 2027-01-01 QA 缺陷治理循环（17:20 UTC）

- 当前核验基线为 `origin/main` `3062b13321a09b7e8fdad649fb972910dbae0f09`（#1055 Resident 排空合并提交；前置 `f0f51a18` research 与 `8dcd5fa6` budget 饱和修复）。#1055 fix(resident): drain periodic tick observations（原 head `438bf329`，base `6cd272cc`，仅 `kernel/src/resident.rs`，Governance review PASS）三项 CI 全绿后合入 `3062b133`；`qa-resident-tick-events` 认领释放。#1056 fix(budget): fail closed on saturated totals at smaller contexts 已合入 `8dcd5fa6` 并释放 `qa-budget-saturated-plan` 认领。开放 PR 1 个（#1053 本账本刷新，docs-only），开放 Issue 11 个、本轮 QA 机械关闭 0。
- CatchUp 终态债 P2：本地提交 `48404bc1` 经根代理全门控验证与独立复核有条件 PASS；must-fix 为移除 `discard_pending_offer(reason=="revoked")` 字符串钩子，改为 `Kernel::revoke` 终态判定后显式结算，并已把 `kernel/src/lib.rs` 纳入 `qa-catchup-terminal-debt` 认领（本账本刷新）。旧快照中已终态槽的死债不静默迁移，将在 CONFIG/HOST 记录为待槽复用/删除才释放；`max(owed,len)` 措辞修正为内存态防御，不冒充真实旧快照兼容。实现者正在 amend，尚未建 PR。
- 账本清理：移除已合入任务的 stale active 认领文字（`qa-budget-trim` 已随 #1043 `b16b3d6b` 释放、`qa-resident-tick-events` 已随 #1055 `3062b133` 释放），保留历史合并记录。
- Dragonrange 证据（`e7b906a0`，2027-01-01 17:02:47–17:07:31 UTC）：`test:host` hot runs 2/2 完成、无超时；每轮候选进程 17；最大约 248/257 MiB 与 170/185 MiB working/private，229–231 handles，26–27 threads；原始日志保留在 Dragonrange。

## 2027-01-01 QA 缺陷治理循环（17:32 UTC）

- 当前核验基线已推进至 `origin/main` `d79498093331ff7c5e8a229f2a5d2b8e8accc1e6`。该提交及前一提交仅新增 MOT17 研究证据，未改变本轮治理结论；#1055 仍以合并提交 `3062b133` 计，#1056 仍以 `8dcd5fa6` 计。
- 当前开放 PR 仅 **#1053**，为三份台账的 docs-only 刷新；#1052、#1059 均已关闭且 superseded。`obs` 复现事实保持 `obs 56`、`obs_report 22`、`lib 487/1 ignored`，早先的 obs 54 计数是误报。
- 当前认领仅保留 `docs/coordination/` 与 `qa-catchup-terminal-debt`，Resident TickEvent 和饱和预算认领均已随 #1055/#1056 合入释放。
## 2027-01-01 QA 缺陷治理循环（17:44 UTC）

- 当前核验基线为 `origin/main` `4ca385d7b7e29ab03dca413589776cd558dc625a`（#1062 CatchUp 终态债修复合入）。#1062 fix(trigger): settle CatchUp debt on terminal instances（原 head `96484b85`，base `d7949809`，5 文件，无公开 API/格式变更）在独立复审 PASS（无 must-fix）与三项 GitHub CI 全绿后合入 `4ca385d7`；显式终态结算已覆盖 end/revoke(FIRE 或 RUN+cancellation)/stop_firing/自然结束/单轮结束/missing_run/reincarnation，旧快照已保存终态死债按文档不静默迁移；`qa-catchup-terminal-debt` 认领释放。开放 PR 仅 #1053，开放 Issue 11 个、本轮 QA 机械关闭 0。
- 新 P2 候选（audit-triggers 在 d7949809 确认）：`install_config` 在 source 热改时调用 `arm`，若 missed 仍为 CatchUp 则不会触发 CatchUp→非CatchUp 的债务结算；`arm` 整体替换 ConfigRuntime，仅保留 last，静默清空 owed/owed_due、opportunities、ticks_skipped/coalesced/admission_refused 及 pending/trailing，且无 `config_changed` 收据。公开反例：periodic period=100ms/max_catch_up=2，在 350ms 触发后账本 opportunities=4/fires=1/skipped=1/owed=2；仅改 source.period_ms=200 后在 400ms replace_config，当前计数全 0、owed 消失，违反 tick_ledger 守恒并丢失已承诺补发轮次。已在同一认领范围转入 `qa-catchup-source-rearm`，实现者从当前 main 独立先红后绿，不触碰已合入 #1062 历史。
- 认领状态：`qa-budget-wave2`、`qa-budget-trim`、`qa-obs-wave2`、`qa-resident-tick-events`、`qa-budget-saturated-plan`、`qa-catchup-terminal-debt` 均已释放；当前 `docs/coordination/` 与 `qa-catchup-source-rearm`（triggers.rs/lib.rs/kernel_contract.rs/CONFIG/HOST）一个短期认领。
- `qa-catchup-source-rearm` 尚未 PASS。独立语义复核复现 source.kind 从 Periodic 切换为 Signal 时 `tick_ledger.fires` 混入非 Periodic fires（opportunities=1、fires=2），同样违反守恒，需修复后再审，当前认领保持 active。

## 2027-01-01 QA 缺陷治理循环（17:59 UTC）

- 当前核验基线为 `origin/main` `19fc338b8c7b5e8e3638e184ce8329d7204a853b`。该提交 `Publish AMI Whisper-small class-weight wave` 仅新增研究证据，不改变 #1062 合入事实或 source-rearm 未 PASS 的审查边界；#1062 仍以 `4ca385d7` 计。
- 当前开放 PR 仅 **#1053**，三份台账保持 docs-only；#1052、#1059 均已关闭且 superseded。`obs` 复现仍为 `obs 56`、`obs_report 22`、`lib 487/1 ignored`，早先 obs 54 是误报。

## 2027-01-01 QA 缺陷治理循环（18:12 UTC）

- 当前核验基线为 `origin/main` `a51e49313a7b86f3991702ca5a3961cb2612f435`。17:59 后的主线直接提交 `76701cdd`（Repair public checkpoint bundle integrity）与 `a51e4931`（Add safe public checkpoint loader）不属于本轮 QA claim；QA 已合入 #1062 `4ca385d7`、#1055 `3062b133`、#1056 `8dcd5fa6` 保持不变。
- 开放 PR 审计快照 4 个：**#1053**（本账本刷新，docs-only）、**#1065**（source 热改账本修复，head `3a0c4134`，base `19fc338b`）、**#1066**（协作者周期→周期窄替代，head 以 PR 为准）、**#1068**（协作者从 #1065 修复分支重开，head `2071f41c`，base `76701cdd`，包含 source-rearm 修复 + TickLedger.fires 按周期机会守恒推导的补丁与 Periodic→Signal 回归）。独立语义复核在 #1065 上复现了 Periodic→Signal 后 `tick_ledger.fires` 混入 Slot 总 fires（opportunities=1、fires=2）；#1068 是包含该修复的更强候选；最终只合并一个 source-rearm 修复，其余按 superseded 处理并保留证据。
- source-rearm 实际 P2 仍成立：source 热改时 `install_config` 调 `arm` 静默清空 owed/pending/trailing 与累计 tick/event 计数（公开反例 opportunities=4/fires=1/skipped=1/owed=2 变全 0）。`qa-catchup-source-rearm` 认领保持 active（triggers.rs/lib.rs/kernel_contract.rs/CONFIG/HOST），无新增 claim；候选合并后释放。
- obs audit_journal 候选评估（audit-obs）：代码注释与实现已固定为“异步有界队列（1024），队列满允许丢弃并计 dropped_capacity，不阻塞事件总线”；docs/OBSERVABILITY.md:145 仍承诺同步追加/仅 max_bytes 丢弃，且 stats 合并用 max 会少计 queue-full + byte-cap 丢弃。建议修文档 + 内部计数相加（不新增公开字段、不改阻塞背压）；契约违背先按 P2、修正后降为 P3。本轮先记录，不认领。
- 其他复审：audit-budget 在 `19fc338b` 无新候选；audit-admission 在 `19fc338b` 无新候选。开放 Issue 11 个，本轮 QA 机械关闭 0。

## 2027-01-01 QA 缺陷治理循环（18:17 UTC）

- source-rearm P2 已由协作者 PR **#1068** 在 `d92b688a` 合入（`fix(trigger): preserve source-rearm tick accounting`；原 head `2071f41c`，base `76701cdd`，三项 CI 全绿）。该修复包含：#1065 的 ReArmHistory/rearm_source 修复（保留累计 tick/event 计数、按旧窗口结算 owed/pending/trailing、旧 owed 不转新周期、128 收据上限）以及 `TickLedger.fires` 按周期机会守恒推导的补充修复（Periodic→Signal 等源切换不再混入非周期 Slot fires）。#1065 与本代理 #1066（窄周期→周期替代）均已关闭为 superseded（#1066 未被合并），分支与证据保留；`qa-catchup-source-rearm` 认领释放，当前仅 `docs/coordination/` 认领。
- 开放 PR 审计快照 1 个：**#1053**（本账本刷新，docs-only）。主线在 #1068 合入后继续到 `9c61dbf1`（Document safe checkpoint loading in manifest；具体以 origin/main 为准），`76701cdd`/`a51e4931` 仍为 checkpoint 相关主线直接提交，不属于本轮 QA claim。开放 Issue 11 个、本轮 QA 机械关闭 0。
- obs audit_journal 候选仍为已记录待决策项：异步有界队列允许 queue-full 丢弃与 docs/OBSERVABILITY.md:145 的同步/仅 byte-cap 丢弃承诺不一致，stats 用 max 合并少计；审计建议仅改文档 + 内部计数相加（不改公开结构/不阻塞 emit），契约违背按 P2、修正后 P3。本波未认领。
- 复审补充：audit-budget 在 `19fc338b` 无新候选；audit-admission 在 `19fc338b` 无新候选；audit-triggers 后续未发现除已修复 source-rearm/fires 外的新高价值项。

## 2027-01-01 QA 缺陷治理循环（18:27 UTC）

- 当前基线为 `origin/main` `4712b9eb667c33977512a14726dc53b2c9ba1f18`（#1072 research gated fusion diagnostic wave 合入；前一条为 `9c61dbf1` 安全检查点 manifest 文档）。开放 PR 快照仅 **#1053**（本账本刷新，docs-only）；#1072 已合入并从开放集合移除。开放 Issue 11 个、本轮 QA 机械关闭 0。
- 新确认候选（audit-archive 在 9c61dbf1）：(1) P1 公共 checkpoint 回放脚本 `research/duplex/hyperreactor/minds14_real_paired_replay.py:44` 的 `make_head` 以 `torch.load(..., weights_only=False)` 加载 `--audio/text/fusion-checkpoint`，与 bundle README 要求仅用安全加载器/weights_only=True 冲突，恶意 checkpoint 可在加载阶段执行任意 Python 序列化代码；最小修复改为 `weights_only=True`/安全加载并校验 schema/classes/state_dict，补不执行哨兵的回归。(2) P2 `research/duplex/hyperreactor/checkpoint_loader.py:83-91` 读字节算 SHA-256 后仍按 path 调 `torch.load(path,...)`，校验与使用非同一文件（TOCTOU）；最小修复单次读数据后用 `io.BytesIO(data)` 加载且不再按路径重开。
- 已认领 `qa-public-checkpoint-loader`（`research/duplex/hyperreactor/minds14_real_paired_replay.py`、`research/duplex/hyperreactor/checkpoint_loader.py`、`research/duplex/hyperreactor/test_checkpoint_loading_safety.py`），准备以两个原子 commit（P1/P2 各自）修复并先红后绿；不改公开模型/检查点格式，不改只读 advisory 边界。测试用标准库 fake torch 模块即可在未安装 torch 的环境确定性验证 weights_only 参数与校验字节加载路径。
- 其他复审：audit-triggers 在 9c61dbf1 复核 #1068/#1062 无新候选；audit-budget/admission 在 19fc338b 无新候选；obs audit-journal 候选维持待决策记录，不在本波认领。

## 2027-01-01 QA 缺陷治理循环（18:30 UTC）

- 当前核验基线为 `origin/main` `4712b9eb667c33977512a14726dc53b2c9ba1f18`（`Repair AMI aggressive evidence JSON`，主线直接研究修复）。该提交接续 #1072 的 `d3dcca26` 合入，不改变 #1068 的合入事实或 source-rearm 释放结论。
- 当前开放 PR 快照仍仅 **#1053**（本账本刷新，docs-only）。#1072 已合入 `d3dcca26`，`qa-public-checkpoint-loader` 仍是当前未建 PR 的独立认领，其他代码认领保持释放。
- obs 复现保持 `obs 56`、`obs_report 22`、`lib 487/1 ignored`，早先 obs 54 是误报。本次刷新仅更新台账基线，未改运行时代码。

## 2027-01-01 QA 缺陷治理循环（18:40 UTC）

- 当前核验基线为 `origin/main` `8c66c4e6e43ec553f5de7035a9323218fe7645c7`（`Publish low-rank HVB Pareto candidate`，research 合入；此前 `448d4097`/`4712b9eb` 为研究证据 JSON 修复，均不属 QA 代码 claim）。开放 PR 快照 2 个：**#1053**（本账本刷新，docs-only）与 **#1076**（public checkpoint safety 修复，head `9ddf42fa`，PR base `8c66c4e6`，4 个 Python 文件、3 个原子 commit）。开放 Issue 11 个、本轮 QA 机械关闭 0。
- #1076 已创建：`186ab422` P1 MINDs14 replay `make_head` 改 `weights_only=True`；`89d78134` P2 loader 只加载已验证的 `io.BytesIO(data)`（消除校验后按 path 重开的 TOCTOU）；`9ddf42fa` 独立复核发现的第三个 unsafe 入口 `hvb_streaming_prefix_latency_dynamic.py:49` 显式 `weights_only=True`。三个路径均有标准库 fake torch/transformers 回归，父提交真红、当前 `5 passed`（既有 torch 测试 `1 skipped`，因本机无 torch）；`compileall`、`git diff --check` 通过；根代理复跑与独立复审均 PASS（复审最后确认无 other unsafe torch.load）。
- `qa-public-checkpoint-loader` 认领范围已含 `minds14_real_paired_replay.py`、`hvb_streaming_prefix_latency_dynamic.py`、`checkpoint_loader.py`、`test_checkpoint_loading_safety.py`（本 #1053 head 已记录）；PR #1076 合并/关闭后释放。其余代码 claims 均已释放，仅 docs/coordination + 该认领 active。
- 其他复审：audit-triggers 对 `9c61dbf1`/#1068/#1062 无新候选；audit-budget/admission 在 `19fc338b` 无新候选；obs audit-journal 契约/计数候选仍为已记录待决策项，本波未认领。残余文档：bundle README:9 仍写 `torch.load(path, ...)`（loader 已用 BytesIO；weights_only=True 安全语义不变，README 声明源码为契约），复审列为非阻塞文档残余。

## 2027-01-01 QA 缺陷治理循环（18:49 UTC）

- 当前核验基线为 `origin/main` `53d6da0d815e63568e10ffa4044102fc2a0e799f`（`docs(checkpoints): refresh bundle count`，仅刷新 checkpoint README 的 94 个/bundle 字节计数，不改本轮安全/账本结论）。开放 PR 快照 2 个：**#1053**（本账本刷新，docs-only）与 **#1076**（public checkpoint safety，head `9ddf42fa`，base 仍为 `8c66c4e6`，等待 GitHub 三项 CI/合并；独立复核 PASS、根代理 5 passed/1 skipped/compileall/diffcheck）。#1076 的三个原子提交与 expanded claim（含 hvb）见上节，开放 Issue 11 个、本轮 QA 机械关闭 0。
- 旧 `8c66c4e6` 与更早 448d4097/4712b9eb/d3dcca26 研究证据提交保持历史记录；#1053 本 head 将快照更新到 53d6da0d 后再交复核。

## 2027-01-01 QA 缺陷治理循环（18:59 UTC）

- 当前核验基线为 `origin/main` `2aa0253270747c8a601b81dbe90235c5a28a4791`（#1076 squash 合入 `fix(checkpoint): enforce safe loading for public checkpoints`；此前 `ffc31adb`/`112202b5` 为 AMI hidden96 研究证据）。**#1076 已合入**：三个原子提交（replay/hvb `weights_only=True`、loader 仅加载验证 bytes 的 BytesIO）随 squash 提交 `2aa02532` 进入 main；独立复审 PASS、根代理 5 passed/1 skipped/compileall/diffcheck、GitHub 三项 CI 全绿后合并。#1076 认领 `qa-public-checkpoint-loader` 释放。
- 开放 PR 快照 2 个：**#1053**（本账本刷新，docs-only）与 **#1079**（research(mot17): publish fixed velocity negative control，base `112202b5`，非 QA 代码修复/认领）。开放 Issue 11 个、本轮 QA 机械关闭 0。
- 当前无活动代码认领；仅 `docs/coordination/` 认领。此前 #1068/#1062/#1055/#1056 等合入与认领释放保持；obs audit-journal 待决策记录不变。

## 2027-01-01 QA 缺陷治理循环（19:04 UTC）

- 当前核验基线为 `origin/main` `dce3e0834814648e18e5d332d23c7728a8bf2bba`（`research(mot17): publish fixed velocity negative control`，research 合入；此前 `ffc31adb`/`112202b5` 为 AMI hidden96 研究证据，均不属 QA 代码改动）。开放 PR 快照 2 个：**#1053**（本账本刷新，docs-only）与 **#1079**（research(mot17): publish fixed velocity negative control，base `112202b5`；#1080 为关闭/superseded 状态）。开放 Issue 11 个、本轮 QA 机械关闭 0。
- 新认领 `qa-audit-journal-drop-count`：修复 obs durable audit journal 的契约/计数 P2（修正后降 P3）。现状：`kernel/src/host/audit_journal.rs` 的 `append` 使用 1024 sync_channel + `try_send`，队列满时丢弃已接受记录并计 `dropped_capacity`；写线程 byte-cap 丢弃也写同一字段；`append_one`/`stats_snapshot` 用 `max` 合并 producer 与 writer 计数会少算，`write_errors` 同样可能被覆盖；`docs/OBSERVABILITY.md:145` 仍承诺“观察者同步追加、仅 max_bytes 丢弃”，与 34916aab 后明确的不阻塞异步丢弃实现冲突。
- 计划最小修复（不改公开 `AuditJournalStats` 字段/序列化，不回退为阻塞 emit）：文档明确异步有界队列 1024、queue-full 可丢并准确累计于 `dropped_capacity`（byte-cap + queue-full）、stats flush fence 与崩溃丢队列内已接受未落盘记录；代码将 producer/worker 的 dropped/write_errors 改为累加而非 max 覆盖，避免重复计数；补 Rust 回归（大量突发 + 小 max_bytes 下 appended+dropped_capacity 等于输入；queue-full 与 cap-drop 同时发生时总数不丢；既有 hash-chain/readback fail-closed 保持）。认领文件：`kernel/src/host/audit_journal.rs`、`kernel/tests/durable_audit_journal.rs`、`docs/OBSERVABILITY.md`、`docs/coordination/`。
- 其他：audit-triggers 复核 #1068/#1062 无新候选；audit-budget/admission 在 19fc338b 无新候选。上波 checkpoint safety #1076 已合入 2aa02532 并释放 qa-public-checkpoint-loader；当前无其他活动代码认领。

## 2027-01-01 QA 缺陷治理循环（19:25 UTC）

- 当前核验基线为 `origin/main` `abab9dc48e1b215933a6d494fcd776cdaf0c6966`（`docs(mot17): document alpha95 mixed Pareto comparison`）。此前主线依次含 `7e87823f`（#1053 账本合入）、`dce3e083` research fixed velocity、`8fd4b39b/96ae3903/9c8a0d67/3205e678` target-presence cross-seed 研究/证据修正、`71ed2383` alpha95 research；这些是研究/账本合并，不是本代理代码修复 claim。
- 开放 PR 快照 5 个：**#1089**（本账本刷新，docs-only）、**#1088**（audit-journal 丢弃计数/文档修复，head `6e9b9683`，base `abab9dc4`，3 个认领文件、单原子 commit，独立复核 PASS、根代理 durable 13/lib 3/check/fmt/clippy/complexity 全通过，GitHub 三项 CI 运行中）、**#1084**（chore(kernel): remove unused scheduler timer accessor，base `9c8a0d67`，非本代理认领/在审）、**#1087**（research: Publish AMI hidden128 temperature-calibration diagnostic，base `abab9dc4`）与 **#1079**（research(mot17): publish fixed velocity negative control，base `112202b5`）。开放 Issue 11 个、本轮 QA 机械关闭 0。
- 本轮新 claim：`qa-audit-journal-drop-count`（`kernel/src/host/audit_journal.rs`、`kernel/tests/durable_audit_journal.rs`、`docs/OBSERVABILITY.md`；PR #1088）。现状修复已实现：producer queue-full 与 writer byte-cap 丢弃在共享 stats 饱和累加、write_errors 两来源累加、移除 state 镜像与 max 覆盖；docs 同步异步有界队列 1024/总丢弃/崩溃语义；公开结构/v1 格式/非阻塞有界队列未变。白盒父提交红 1 vs 3、修复后 3；集成父提交 `appended+dropped=1647 != 20000`、修复后精确守恒。
- 复审发现的非阻塞残余：`docs/CONFIG.md:217` 仍写慢盘阻塞同步 emit（与异步实现不符），待后续单独文档修正；bundle README:9 `torch.load(path,...)` 措辞仍为 #1076 后残余。
- 其他复审：audit-triggers 对 #1068/#1062 无新候选；audit-budget/admission 在 19fc338b 无新候选。前波 #1076 已合入 2aa02532 并释放 qa-public-checkpoint-loader；#1049/#1055/#1056/#1062/#1068 等合入/释放保持。新认领之外仅 docs/coordination 为活动共享认领。

## 2027-01-01 QA 缺陷治理循环（19:38 UTC）

- 当前核验基线为 `origin/main` `2f0145b8d95c9891d106b3df0ab44f7c75a707b1`（`Align checkpoint README count with manifest`，接续 `1858657f`/`ab2979c3`/`f890d06b`/`eec365a6`/`989b0064` 的 checkpoint/研究 docs 与 AMI hidden128/MOT17 alpha95t6 研究提交）。开放 PR 快照 4 个：**#1089**（本账本刷新，docs-only）、**#1088**（audit-journal 修复，head `67e795b0`，base `2f0145b8`）、**#1084**（chore(kernel): remove unused scheduler timer accessor，base `f890d06b`）与 **#1079**（research MOT17 fixed velocity，base `112202b5`）。开放 Issue 11 个、本轮 QA 机械关闭 0。
- #1088 现包含 3 个提交：`b398f848`（本代理 P2 实现 6e9b9683 的 rebase）、协作者 `dfe7f5bc`（docs：对齐 `docs/CONFIG.md`、`kernel/src/host/config.rs` 字段文档与 OBSERVABILITY 的异步队列/慢盘/丢弃契约）、以及本代理 `67e795b0`（仅把协作者新增的两条 FIELDS 长行按 rustfmt 折行，恢复 fmt gate；协作者提交保留未改写）。`qa-audit-journal-drop-count` 认领扩展至 `kernel/src/host/audit_journal.rs`、`kernel/tests/durable_audit_journal.rs`、`docs/OBSERVABILITY.md`、`docs/CONFIG.md`、`kernel/src/host/config.rs`；公开结构/v1 格式不变。
- #1088 在 `67e795b0` 上需重跑 GitHub 三项 CI；根代理 fmt gate 已 PASS（319 changed lines，无 in-scope debt）、diff-check clean；此前独立复核 PASS 针对 b398f848 逻辑，docs/format 提交为契约措辞与格式折回，已在 #1089 claim/说明记录。协作者 #1093（同修复重复）已关闭为 superseded by #1088，其 CONFIG/docs 改进并入 #1088；#1094 checkpoint README 计数对齐已合入主线研究 docs 流。
- 其他复审与未决项：audit-triggers 对 #1068/#1062 无新候选；budget/admission 在 19fc338b 无新候选；obs audit-journal 现已修复入 PR #1088；`docs/CONFIG.md:217` 预先提及的慢盘同步 emit 由 `dfe7f5bc` 对齐；checkpoint bundle README `torch.load(path,...)` 措辞仍是 #1076 后非阻塞残余。

## 2027-01-01 QA 缺陷治理循环（19:41 UTC）

- 当前核验基线为 `origin/main` `bf6e7e27338b6b1043d9330b8ec630257c2a1dca`（chore(kernel): remove unused scheduler timer accessor，前 PR #1084 合入主线）。开放 PR 快照 3 个：**#1089**（本账本刷新，docs-only）、**#1088**（audit-journal 修复，head `67e795b0`，base `2f0145b8`，3 提交含协作者 docs dfe7f5bc + 格式折回；CI 重跑中）与 **#1079**（research MOT17 fixed velocity，base `112202b5`）。开放 Issue 11 个、本轮 QA 机械关闭 0。
- #1084 已合入 `bf6e7e27` 并离开开放快照；该提交是 scheduler timer accessor 清理，非本代理认领/代码修复；`qa-audit-journal-drop-count` 的五文件认领保持 active（#1088）。

## 2027-01-01 QA 缺陷治理循环（19:53 UTC）


## 2027-01-01 QA 缺陷治理循环（20:04 UTC）


## 2027-01-01 QA 缺陷治理循环（20:17 UTC）


## 2027-01-01 QA 缺陷治理循环（20:25 UTC）

- 当前核验基线为 `origin/main` `081128da540666b9af24814db9128d3ee976fd79`（`Publish AMI rank32 int8 eager-dequant diagnostic (#1100)`，接续 `982fe903` research AMI int8 eager-dequant；此前 `85ed7244` 为 #1088 audit-journal 修复合入）。开放 PR 快照 2 个：**#1089**（本账本刷新，docs-only）与 **#1079**（research MOT17 fixed velocity，base `112202b5`）。开放 Issue 11 个、本轮 QA 机械关闭 0。
- #1088 已于 85ed7244 合入并释放 qa-audit-journal-drop-count 五文件 claim；当前无活动代码认领，仅 docs/coordination。此前 #1053/1076/1084/#1068/#1062/#1055/#1056 等历史合并事实保持；#1093 superseded by #1088。
- 残余文档与复审：checkpoint bundle README `torch.load(path,...)` 措辞仍为非阻塞残余；obs audit-journal 异步丢弃契约与 docs/CONFIG.md 已随 #1088 对齐；triggers/budget/admission 最新基线无新候选。

## 2027-01-01 QA 缺陷治理循环（22:01 UTC）

- 当前核验基线为 `origin/main` `d5dcc248cc92d471024129e39d649aadfe3e95b5`，最近合并为 #1105 checkpoint loader bounded-read/status contract 修复。当前开放 PR 为 0 个，开放 Issue 仍按 GitHub 实时状态核对。
- #1103 `aaecf904` 补齐 checked-in A1 evaluator，新增路径归一化、越界/遍历拒绝、权限保持回归，并仅新增 `agent:evaluate`；CI run `53199326694` 的 core、trigger-regression、unix-adapter 全部成功。A2/A3 evaluator 字段保持未改，后续仍需独立 schema 决策。
- #1102 `83f77c54` 给仅测试调用的 `scheduler_expiry_deadline` 加 `#[cfg(test)]`，focused scheduler 5/5、dead_code/unused clippy 通过；CI run `53200950155` 三项全绿。
- #1105 `d5dcc248` 合入 bounded manifest/entry/bundle reads 与 current review-status grammar，默认 `allow_statuses` 仍只接受 `advisory-candidate`，命名 advisory 状态必须显式 opt-in。最新 head `d16e5406` 的 CI run `53204521416` 三项全绿，本地 safety 14 passed，完整 research suite 26 passed、1 skipped、5 subtests。
- A4 Slice 2 生产运行时已由 #970 进入主线，包含 `--capture-model-text`、UTF-8 安全截断、Harness run/apply/rollback、agent 入口与集成测试。#963 仍是 research-only 静态 evaluator，不能替代 #970 的生产实现。
- 当前无活动代码认领。DeepSeek A2/A3 仍保留语义债务记录，不把 A1 evaluator 机械泛化到 candidate-nested 或成对比较 schema。

## 2027-01-01 QA 缺陷治理循环（22:18 UTC）

- 当前核验基线为 `origin/main` `aae6027a4a06d9f646a8d7147b1e4f5556af06fb`（#1123 Speech Commands compact96 research 合入；此前 `87f118f14b017b98ae1bc9360c9f2d837f19c739` #1120 治理账本、`e1d5c0f3` #1121 SLUE-HVB threshold 0.85 candidate、`d5dcc248` #1105 checkpoint loader）。当前开放 PR 1 个：**#1122**（本修复，`fix(budget): reject zero image scale coefficients`）；开放 Issue 10 个（#514 由维护方关闭，QA 机械关闭 0）。
- #1119 重复 wave10 账本已关闭为 #1120 superseded，分支与证据保留；#1120 与 #1121 合入事实记录。本轮无 Open Issue 自动关闭。
- 新发现/修复候选：d5dcc248 六模块只读复审中仅 budget 发现 P2 —— `ImageRule::is_valid` 未校验 `low_edge > 0`/`cap > 0`，`HostConfig::check` 可接受零系数并令图片 token 为 0；#1122 收紧校验，非法规则 `tokens` 返回 `u64::MAX`，`estimate` 回落默认规则，补 budget 与 host-config 回归及 docs/BUDGET.md。独立只读复审 PASS（无 must-fix）。
- 其余模块 triggers/admission/preroll/obs/archive 本轮无新高价值候选；已合入 #1068/#1062/#1055/#1056/#1088/#1076/#1105 保持。

## 2027-01-01 QA 缺陷治理循环（22:47 UTC）

- 当前核验基线为 `origin/main` `2356a2dbb26352192c7a3f084f07e530f1979501`，最近合并为 #1124 SSE 数据累计上限修复。当前开放 PR 为 0 个，当前无活动代码认领。
- #1122 `4c1353a6` 收紧 `ImageRule` 的 `low_edge`/`cap` 正值校验，非法规则 fail-closed，补 budget、HostConfig 和文档回归；独立语义 PASS，CI run `53208244295` 的 core、trigger-regression、unix-adapter 全成功。
- #1124 `2356a2db` 在 SSE data 行追加前检查解码字节预算，超限时不改变 pending frame 状态；独立语义 PASS，CI run `53209902821` 三项全成功，1 文件窄改动无 API/wire 变化。
- #1120 治理账本已合入 `87f118f1`，当前账本刷新包含 A1 evaluator、dead-code、checkpoint bounded-read、budget 和 SSE 的完整合并事实。DeepSeek A2/A3 evaluator schema 债务仍保留，未机械泛化 A1 evaluator。
- A4 Slice 2 生产运行时由 #970 保持在主线，#963 继续作为 research-only 静态 evaluator 记录。

## 2027-01-01 QA 缺陷治理循环（23:08 UTC）

- 当前核验基线为 `origin/main` `144931c011c35f2d4d412c6b38289393997a41b6`（#1128 治理账本合入并释放 #1122/#1124 认领；此前 `2131e842` #1132 HVB threshold calibration research、`b34ce831` checkpoint README 计数修复、`2356a2db` #1124 SSE 数据上限修复）。当前开放 PR 2 个：**#1130**（本修复，`fix(preroll): keep tracking owned by the latest encode attempt`）与 **#1131**（`ci: pin Clippy toolchain and block drift`，head `codex/toolchain-policy-20270101`，base `2131e842`，非本 QA 认领）；开放 Issue 10 个（QA 机械关闭 0）。
- 新发现/修复候选：第二轮 preroll 审计发现 P2 —— 旧 `EncodeResult` 按相同 `BlockKey` 清掉新 view 提交的 `tiny_inflight/reply_inflight/readiness_abandoned/inflight`；#1130 以 `inflight_owners: HashMap<BlockKey, Arc<FeedSnapshot>>` 记录当前 owner，`finish` 仅 owner 匹配时清理，`clear` 清空。独立只读复审 PASS（无 must-fix）；新增单测先红后绿（496 lib passed/1 ignored、host_preroll 60、active_vision preroll 3）。
- #1125 因快照仍把已合入的 #1124 列为开放 PR，被维护方关闭为 stale superseded（未合入）；#1128 已合入 `144931c011c35f2d4d412c6b38289393997a41b6` 取代其账本内容并释放 #1122/#1124 claim。当前活动代码认领为 `qa-preroll-finish-ownership`（PR #1130，`kernel/src/host/preroll.rs`）；#1119 仍为 #1120 重复账本关闭记录。

## 2027-01-01 QA 缺陷治理循环（23:58 UTC）

- 当前核验基线为 `origin/main` `77126ad137bfe321d1c30e97b42d56ed77673662`（**#1138 已合入** `fix(preroll): reset reused-key waits and roll back refused jobs`；此前 `c3b2c76a` checkpoint README 计数修复、`a02669d1` #1137 SLUE-HVB consistency reseed negative control、`65d87c42` MINDs14 hidden96 diagnostic、`5cdda7ed` #1131 Clippy 工具链固定、`9c6fde6d` #1130 preroll ownership 修复）。当前开放 PR 1 个：**#1142**（本账本刷新，docs-only）；开放 Issue 9 个（#727 于 23:36 由维护方关闭，QA 机械关闭 0）；无活动代码认领，仅 `docs/coordination/`。
- **#1138 已合入 `77126ad137bfe321d1c30e97b42d56ed77673662`**（head `87b6772e`，base `a02669d1`；三个原子提交 `2ca3b3dd` 清复用键的旧 tiny/reply/abandoned 标记、`2b663b0e` pool 拒绝时回滚 tracking/skipped/FrameDropped、`8696cc64` HOST 文档；仅 `kernel/src/host/preroll.rs` 与 `docs/HOST.md`，三项 GitHub CI 全成功）：两个后续 P2 独立复审 PASS（无 must-fix）；两回归先红后绿；lib 499 passed/1 ignored、host_preroll 60、active_vision preroll 3、fmt/clippy/complexity 通过。`qa-preroll-finish-ownership` claim 已释放。
- #1131 `5cdda7ed` 已合入（Rust/Cargo 1.99 固定与 Clippy 漂移阻断，非 QA 代码认领）；#1130 `9c6fde6d`、#1132 `2131e842`、#1134/#1135/#1137 等研究/工具链合并保持；#1133、#1136、#1125 均因 stale 被维护方关闭未合入（#1136 要求在代码 PR 落地后生成 fresh ledger）；#1119 为 #1120 重复账本关闭记录。

## 2027-01-02 QA 缺陷治理循环（00:31 UTC）

- 当前核验基线为 `origin/main` `88cac20a2276ee3192dc08b800f0c13dcfdf8771`。#1148 `test: gate Windows managed lifecycle cases on Unix` 已在重放到 #1142 合并后的主线后通过完整 hosted CI（core、trigger-regression、unix-adapter）并合入。它只给 Windows-only managed-program 测试增加 `cfg(windows)`，没有生产 API 或序列化变化。
- #1138 `fix(preroll): reset reused-key waits and roll back refused jobs` 已合入 `77126ad1`，独立复审 PASS；#1142 账本刷新已合入 `194b8d1a`。
- 当前开放 PR 为 0 个，开放 Issue 9 个，无活动代码认领，仅 `docs/coordination/` 共享文档边界。A2/A3 evaluator 语义债务继续保留历史记录，未作机械泛化。

## 2027-01-02 QA 缺陷治理循环（01:16 UTC）

- 当前核验基线为 `origin/main` `fb9d0d0296e70ff9eb59bef18d00e55d04416045`。#1161 `fix(budget): truncate cross-segment tool pairs as one contiguous cut` 已在重放到当前主线后通过完整 hosted CI（core、trigger-regression、unix-adapter）并合入。独立语义复审 PASS，确认跨段 tool call/result 的连续分组不会拆对，也不跨越 pinned、protected、keep_recent 或图片保护边界。
- #1157 `fix(view): purge stale prepared blocks when a reservation is replaced` 已合入 `0620b247`，独立复审 PASS；#1153 账本刷新之前已合入 `4ea92525`。
- 当前开放 PR 为 1 个：**#1170**（本账本刷新，docs-only）；开放 Issue 9 个，无活动代码认领，仅 `docs/coordination/` 共享文档边界。A2/A3 evaluator 语义债务继续保留历史记录，未作机械泛化。

## 2027-01-02 QA 治理续记（02:21 UTC）

- 核验基线为 `origin/main` `5363ca1f9178d36ffabe51d8b256867860ba3e2e`。当前开放 PR 为 0 个，开放 Issue 为 9 个，无活动代码认领，仅保留 `docs/coordination/` 共享边界。
- 自上一份台账后合入的代码与验证事实如下。#1178 `2f262758` 继续 Harness 时钟 floor，独立语义审查 PASS，三项 hosted CI 全绿。#1179 `d9e0b599` 为 durable audit journal 增加独占 writer lock，独立语义审查 PASS，三项 hosted CI 全绿。它的 advisory lock、路径别名和非合作 writer 限制已在 PR 中披露。
- #1183 `6c03674f` 让 panel URL 与 Host guard 使用实际绑定的 loopback 地址，独立语义审查 PASS，三项 hosted CI 全绿。审查发现的过时信任边界句子已拆成 #1187 `5363ca1f`，该文档 PR 只有一行修订，三项 hosted CI 全绿。
- 研究或账本提交 #1184 `95837d8d`、#1185 `6d362fb7`、#1186 `07bdc726` 和 #1188 `b0047bba` 均已合入。它们没有改变运行时授权边界，研究指标不能作为生产验收证据。
- #1179 与 #1183 均先重放到当时最新主线再核验。#1179 的本地 durable journal 测试在把 TEMP/TMP 指向可写目录后 14/14 通过，默认沙箱临时目录权限问题不属于产品失败。
- DeepSeek A2/A3 evaluator 语义债务仍由 Issue #842 追踪，A1 evaluator 没有被机械泛化。Issue #854 的多轮响应长度问题、#717 的 Firefox Host→Windows Job、#481 的 Debian 基线、#493 的 Phase 2 决策、#10 的审计归因与组合恢复继续保持未闭合。
- 当前没有待合入候选。后续 PR 仍需以最新 `origin/main` 重放，完成定向测试、默认门禁、`git diff --check` 与独立语义复核，再刷新本目录。

## 2027-01-02 QA 治理续记（05:57 UTC）

- 核验基线为 `origin/main` `3c24d9d6edd3aa6594d34a2dd21c6eec032c12e0`（研究 `3c24d9d6` #1196；此前 `b3059e69` #1195、`cb9ba6ad` #1193、`623eef93` #1192、`eb26ed59` #1190、`b0047bba` #1188 等 research/docs 合并）。当前开放 PR 5 个：**#1194**（`test: align parser replay and guard generation assertions`，head `54ee2436`，base `3c24d9d6`；仅 `kernel/tests/declared_guards.rs` 和 `kernel/tests/host_parser.rs`，对齐当前 parser 只接受完整参数精确 replay 的契约，并让 copy/reincarnate 守卫测试选中真正的 LLM Trigger；core/trigger-regression/unix-adapter 三项已全成功；非 QA 代码认领，未自动合并）、**#1198**（`test(host-bridge): pin stale observation and saturation refusals`；仅 `kernel/tests/host_bridge.rs`；非 QA 认领）、**#1199**（`fix: recognize prefixed negative-control checkpoint statuses`，head `e7d278f0`；仅 `checkpoint_loader.py` 与安全测试；修复当前 main manifest 中 28 条 `diagnostic-negative-control` 状态被拒绝、main 上 `test_current_public_manifest_statuses_are_recognized` 失败的问题；PR head 15 passed）、**#1200**（`test(security): pin every documented approval digest field`；仅 `kernel/tests/security.rs`；非 QA 认领）与 **#1197**（本账本刷新，docs-only）；开放 Issue 9 个（QA 机械关闭 0）；无活动代码认领，仅 `docs/coordination/`。
- #1178 `2f262758`（Resident 续接 Harness clock floor）、#1179 `d9e0b599`（durable audit journal 旁车独占 writer 锁）、#1183 `6c03674f`（panel URL/Host 使用实际绑定 loopback 地址）均已在三项 hosted CI 全绿后合入并释放对应实现边界；#1187 `5363ca1f` 同步更新 OBSERVABILITY 的 Host 规则。独立复审均为 PASS，无 must-fix。
- #1178 测试 `resident_continues_an_already_advanced_harness_clock`、#1179 测试 `a_second_writer_is_refused_and_the_lock_releases_on_drop`、#1183 测试 `host_guard_matches_the_bound_loopback_address`/`panel_url_and_host_guard_follow_the_bound_loopback_address` 均先红后绿；对应本地 lib/durable/obs 测试与 fmt/clippy/complexity 门禁通过。
- 新研究提交不改变运行时授权边界，研究指标不能作为生产验收证据。Issue #842 A2/A3 evaluator 语义债务、#854 多轮响应长度、#717 Firefox Host→Windows Job、#481 Debian 基线、#493 Phase 2 决策、#10 审计归因与组合恢复保持未闭合。
- 当前没有待合入 QA 候选。#1194 为独立测试修正，仍需以最新 `origin/main` 重放并保留完整 CI 证据后由维护方决定合入。
- 开放 PR 复核（3c24d9d6）：#1199 的新状态词法为 `^[a-z0-9]+(?:-[a-z0-9]+)*-negative-control$`，仅接受 ASCII、长度≤64、并且仍要求调用方显式 `allow_statuses`；默认 `allow_statuses` 仍只有 `advisory-candidate`。实测 main 上安全测试为 1 failed / 13 passed（`unsupported checkpoint status: 'diagnostic-negative-control'`），PR head 为 15 passed。#1198/#1200 仅增加测试且未改生产代码。

## 2027-01-02 QA 治理续记（06:38 UTC）

- 核验基线为 `origin/main` `f834ca0f40a03105b096e99c83696b71d3349750`（#1199 合入 `fix: recognize prefixed negative-control checkpoint statuses`；此前 `3c24d9d6` #1196 等 research/docs 合并）。当前开放 PR 9 个：**#1194**（test parser/guards）、**#1198**（test host_bridge stale observation/saturation）、**#1200**（test security digest fields）、**#1201**（test privacy show-projection proof）、**#1202**（test operator token file contract）、**#1203**（test anymatching observation watermark）、**#1204**（research MOT17 detector-proposal calibration head，seeds 421/422；仅研究/权重/manifest/docs，manifest 208 项的九种状态均被 loader 识别，安全测试 15 passed，不改变运行时授权）、**#1205**（test obs panel HTTP/headers/limits/estop 契约）与 **#1197**（本账本刷新，docs-only）；开放 Issue 9 个（QA 机械关闭 0）；无活动代码认领，仅 `docs/coordination/`。
- #1199 已在三项 hosted CI 全绿后合入（原 head `e7d278f0`，base `3c24d9d6`，两项文件 `checkpoint_loader.py` 与安全测试）；修复当前 main manifest 28 条 `diagnostic-negative-control` 被拒绝的问题，默认 `allow_statuses` 仍仅 `advisory-candidate`，新前缀状态仍须显式 opt-in。
- 新开 #1198/#1200/#1201/#1202/#1203/#1205 为测试-only PR（只加测试，不改生产代码），#1204 为 research 产物与 manifest/docs 更新；#1178/#1179/#1183/#1187 的合入与本轮已关闭的 #1199 修复事实保持。未发现新的确定性 P1/P2 候选。

## 2027-01-02 QA 治理续记（08:00 UTC）

- 核验基线为 `origin/main` `0f9762f78da20ea327e03914c2d61082391d770f`（#1214 research 合入；此前 `04bcf8a8` #1211、`42ad4a0d` #1208、`d29e2327` 项目决策 docs、`9cc9e26b` #1204、`f834ca0f` #1199 修复）。当前开放 PR 3 个：**#1194**（`test: align parser replay and guard generation assertions`，head `54ee2436`，仅两个测试文件；core/trigger-regression/unix-adapter 三项均已成功；非 QA 代码认领，等待维护方处置）、**#1218**（`research: add top6-ensemble distillation diagnostic (seeds 233/234)`，head `2df237d4`，base `0f9762f7`；仅 research 权重/manifest/docs，manifest 212 项、九种状态，PR head 的 public loader 安全测试 15 passed，不改变运行时授权）与 **#1197**（本账本刷新，docs-only）；开放 Issue 9 个（QA 机械关闭 0）；无活动代码认领，仅 `docs/coordination/`。
- 自 06:38 UTC 以来：#1199 `f834ca0f` 已合入并验证；#1204 `9cc9e26b`、#1208 `42ad4a0d`、#1211 `04bcf8a8`、#1214 `0f9762f7` 四笔研究/权重/manifest 提交与 `d29e2327` 文档提交已合入。当前 main 的 public checkpoint 安全测试本地 15 passed。
- 维护方已关闭未合并的测试-only PR：#1198、#1200、#1201、#1202、#1203、#1205、#1206、#1207、#1209、#1210、#1213、#1215、#1217（不含本账本 #1197）；本线未代维护方关闭任何 Issue。
- 待复核候选结论：triggers 终态结算仅覆盖 CatchUp `owed/owed_due`（`docs/HOST.md`/`docs/CONFIG.md` 明确该范围）；终态残留 `pending_due/trailing_due` 在 TickLedger 中作为 pending 保留、守恒式仍成立，不占跨槽债务预算也不可再发射，维持既有 P3 观测性残余判断，不改变公开契约、不做代码修改。

## 2027-01-02 QA 治理续记（08:26 UTC）

- 核验基线为 `origin/main` `9d7cb69496ee5014a4bced0b6c4d11d101a962cf`（#1218 research 合入；此前 `0f9762f7` #1214）。当前开放 PR 2 个：**#1194**（test-only，core/trigger-regression/unix-adapter 三项 CI 已成功，非 QA 认领）与 **#1197**（本账本刷新，docs-only）；开放 Issue 9 个（QA 机械关闭 0）；无活动代码认领，仅 `docs/coordination/`。
- **#1218 已合入 `9d7cb694`**（`research: add top6-ensemble distillation diagnostic (seeds 233/234)`，原 head `2df237d4`，base `0f9762f7`）：仅 research 权重/manifest/docs 与脚本，manifest 212 项、九种状态，原 head 的 public loader 安全测试 15 passed；不改变运行时授权或生产代码。
- 此前 08:16 UTC 快照将 #1218 列为开放 PR，现由本条目取代；其余合并/关闭事实保持。
