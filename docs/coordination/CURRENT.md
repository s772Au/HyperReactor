# 当前主线

更新时间：2027-01-01 11:11 UTC
核验基线：`origin/main` `53d91f2f9bf70885e6fb7a2479c633cf91e82b1f`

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

## 2027-01-01 QA 缺陷治理循环（11:11 UTC）

- 当前核验基线为 `origin/main` `53d91f2f9bf70885e6fb7a2479c633cf91e82b1f`（MOT17 文档推进，11:11 UTC 快照）；main CI 状态以 GitHub 实时为准，不宣称全绿。近期合入：`#977` CI ratchets → `1e0a0c33`（三项 CI 全绿）；`53d91f2f` MOT17 detector adapter evidence 与 `fb513b63` real-frame motion comparison 两份文档合入；`#980` Windows isolation → `3533f024`（三项 CI 全绿）；`#978` audit journal → `8bbf0ae7`（三项 CI 全绿）；`#981` EncodedBodyCache → `3767a6dc`；`#996` 文档 → `68db480b`；`#995` budget 3 提交批次 → `134aa71c`；`#987` trigger 文档 → `d005d55c`；`#993` → `01aedf4b`；`#990` Harness heartbeat lease → `7a4c1651`；`#989` preroll 3 提交批次 → `7e1af9ba`；`#975` admission 批次 → `0efa8bba`；`#963` research evaluator → `78ea97a7`；`#970` Harness Slice 2 → `e0d3768f`；`#973` mixed-load → `e06ea95e`；`#972` ACL drop → `dbb61f4c`（不自动关闭 #738）；`#962` → `69c90da6`；`#966` → `b6ee47fd`；`#979` → `071e7f37`；`#982` → `714099f7`；`#992` 等文档先后合入。`#958` 已关闭未合入；`#956` 曾合入 `9db455d4` 后 revert `226965c7`；`#949` 合入 `a870f1e2` 后 revert `e48f6f02`。
- 开放 PR 审计快照 4 个：#968（本账本刷新，docs-only）、#1000（合入后 Clippy 回归修复，base `53d91f2f`，unix-adapter 通过、core/trigger-regression 运行中）、#1001（合入后 Clippy ratchet baseline 刷新，base `53d91f2f`，unix-adapter 通过、core/trigger-regression 运行中）、#997（dr 长跑测试纳入 sensor/effector 套件，base `1e0a0c33`，core CI 失败，需作者修复）。#977、#978、#980 已依次合入并从候选移除；无零歧义机械关闭项。主 CI 仅记录快照时观察，不宣称全绿。
- 开放 Issue 仍为 16 个，本轮自动关闭 0 条；#967（Rust 1.99/1.101 Clippy baseline drift）已审计，需 pin 工具链与独立复核；#842、#738 继续保留 `needs-decision` 与客观意见；#916、#915、#894、#854、#946、#791、#727、#717、#514、#513、#493、#481、#10 保持 open，不自动关闭需产品/安全/架构决策或外部协作项。
- 清理记录：#957 与 #958 代码差异完全一致（15 files，+666/-101；仅少 3 个 main 已合入研究文档），由 QA 以重复项关闭并引用 #958 与重开条件；随后 #958 被 Governance 关闭未合入，原分支/提交保留。#938、#956、#958、#960 均由 Governance 关闭（#960 为基线过旧的账本切片，现由本 PR 基于最新 main 重做）。#979/#982/#981/#980/#978/#977/#989/#963/#990/#987/#993/#995 已合入；#972 的合入不替代 #738 的生命周期契约与 Windows 实机验收。#977 的 core 失败需先修复再进入候选。
- 协作历史：本轮一次强推误覆盖协作者 Naqug 的 3 个账本提交（`2a9f67f7`、`83e428fd`、`5202b182`）；已通过 merge commit `e40ee4f8` 恢复其祖先关系，最终文档以本快照事实为准。之后账本刷新采用 fast-forward，禁止覆盖协作者提交。
- #959 门禁记录：外部协作者将分支强推为单提交 `812ba114` 并由维护者合入 `842b0a7d`，丢弃了 `kernel/tests/kernel_contract.rs` 的 4 个回归；QA 已留 post-merge 审计评论并由测试补救 PR #966（三个原子测试提交）在 `b6ee47fd` 合入恢复。已合入历史不改写；后续同模块批次保持单缺陷单提交与先红后绿门禁。#975 的三个原子提交（voice resume、legacy periodic due、Resident drain）已合入 `0efa8bba`；#989 的三个原子提交（诊断队列、capture ticket 回收、旧版本几何桶回收）已合入 `7e1af9ba`；#995 budget 的三个原子提交（8d035dcf trim_images、0a5834c9 protocol instructions、a4b9a31b voice query）已合入 `134aa71c`；#981 EncodedBodyCache 已在 `3767a6dc` 合入；#977 CI ratchets 已在 `1e0a0c33` 合入，三项 CI 全绿；#978 audit journal 已在 `8bbf0ae7`、#980 Windows isolation 已在 `3533f024` 合入，两项三项 CI 全绿。
