# 公开实验记录

更新时间：2027-01-01 06:22 UTC
这里只登记可公开复现的元数据。私有权重、密钥、原始音频和设备登录信息不进入仓库。

## GPUHub text-audio fast path

- 跟踪：Issue #727
- 当前状态：规则基线已完成，模型路线未晋级
- 已记录：规则意图判决、打断、改口、回执顺序和重放确定性，以及失败模型 A/B 的停止条件
- 必须记录新实验：`main` SHA、Python/PyTorch/CUDA/驱动版本、种子、可见 GPU、命令、开始和结束时间、日志路径、checkpoint 路径、停止条件
- 比较项：规则 fast path 与候选模型的时延、拒绝正确性、打断正确性和重放确定性
- 边界：实验结果不能宣称真实 ASR 准确率，不能替代 Trigger 权限，也不能成为第二套任务管理源

## 真实平台验收

真实麦克风、实时 ASR、Windows x64、AppContainer 正向路径和真实供应商调用在取得可复现环境与授权前保持 `NOT TESTED` 或 `BLOCKED`。


## 本地模型训练波次 · 2026-12-31

- 状态：完成实验，未晋级生产。
- 资源：两台 GPUHub、四张 RTX 4090D，训练队列最终无活跃租约。
- 结果摘要：双工策略合成前缀 24,576/24,576，文本意图头 576 条合成留出集 1.0，受控音频意图头 0.9545，目标识别中心误差 0.0396，运动预测 0.763 px，均保持建议或观察语义。
- 真实语音专题只使用许可的 MINDs14 zh-CN 片段。文本和音频 specialist 不能代表 HyperReactor 的 stop/redirect/none 对话标签，也不能代表真人 ASR 或麦克风质量。
- 公开仓库不收录权重、私有原始音频或登录信息。完整本地结果由接续目录保管，晋级前仍需独立编写多语种、多说话人、重叠/回声、真实轨迹和 Host 回执回放数据。

## Harness A0/A1

- A0 已有一次受控 DeepSeek 设计回合。模型请求 1 次，设备动作 0，权限变化 0，Host 退出码 0。
- A1 任务限制为提案文本、固定基线哈希、限定路径和零动作。提案捕获和独立验收器已通过离线样例，但当前台账仍保持 A0，等待独立回放和可审计的模型提案证据。
- 真实供应商调用、Harness 输出和模型训练结果都不能扩大 Trigger 权限或替代 Host 的取消、回执和紧急停止路径。


## Trigger origin/recovery hot-path replay · #818

- 基线：`b27576d09e858b6d91c7557a68ad605e3b3da521`
- 变更：缓存 built-in slot、用集合索引 pending coverage、预分配 checkpoint 容器，并避免 ASCII 指令匹配的整串 lowercase 分配。
- 证据：origin 9/9、host recovery 29/29、program pending recovery 2/2、all-targets check、`git diff --check`，GitHub Actions run 53044474869 的 core 与 unix-adapter 均成功。
- 边界：该项只优化现有规则路径，没有扩大 Trigger 权限、设备动作或真实 ASR 结论。


## Current-main hot-path replays · #823 and #824

- #823 contract parsing and permission scans: contract_perm 18/18, contract_tg 11/11, all-targets and CI run 53049340752 passed.
- #824 macro step polling and owned observability sinks: macro_steps 34/34, obs 48/48, direct_macro 48/48 with isolated TEMP, all-targets and CI run 53050358189 passed core, trigger-regression and unix-adapter.
- 两项均保持现有协议、权限规则和拒绝语义，没有引入依赖、凭据或真实设备结论。

## Dragonrange host lifecycle smoke · 2026-12-31

- 仅使用本地失败端点，不含真实密钥和外部请求。5 次独立超时停止均只留下 host.started，无伪造 effect 回执。
- 3 个独立 profile 并发 Host 在 5 秒采样约 16 MB WS、115 handles、15 threads，停止后全部退出。单进程 15 秒内数值稳定。
- 每个资源槽必须使用独立 profile、观测目录和 run-id。该记录不替代真实供应商多轮兼容性验证。


## Current-main follow-ups · #829, #832 and #833

- #829 cold-start exclusion indexing preserves short-list semantics and exact handle generations while reducing repeated scans.
- #832 stdio replay covers cancellation and framing behavior on current main.
- #833 replays macro polling and observability sink ownership after the current-main changes.
- 三项均只优化现有路径，未扩大 Trigger 权限、设备动作或真实 ASR 结论。

## Public duplex evidence · #839 and #840

- #839 records the GPUHub rule-versus-model fastpath comparison.
- #840 adds same-fixture fastpath coverage to the public research summary.
- 研究产物不包含私有权重、密钥、原始音频或设备登录信息。


## Resource lease identities · #856

- Public task context optionally carries opaque `run_id`, `profile_id`, and `observation_id` values.
- Admission materializes unique identifiers when absent and rejects path-like or duplicate IDs.
- Local adapters map these identifiers to private browser profiles and observation directories. No private paths or credentials enter the ledger.


## Current-main replay index · #844, #846, #847, #848 and #853

- #844 records model-wave provenance with public hashes and no private training artifacts.
- #846 and #853 cover indexed broadcast and host fanout preallocation after current-main replay.
- #847 records paired full-duplex adapter metadata. #848 records a bounded Speech-MASSIVE loader smoke.
- 这些条目保持现有权限、拒绝语义和无密钥边界。

## Current-main follow-ups · #864, #866, #867, #868 and #869

- #864 makes stop cancellation idempotent. #866 records the Issue #854/#855 coordination follow-up.
- #867 sharded journal locks and bounds scheduler scans. #868 exercises the fusion adapter on clean paired replay cases.
- #869 records a conservative 60-label Speech-MASSIVE rejection mapping. These entries do not claim live vendor or ASR acceptance.

## Current-main replay and test setup · #872, #875 and #877

- #872 records a paired MINDs14 replay with fixed data/split hashes, public licensing and execution authorization disabled.
- #875 records journal lease concurrency protection with dead-Weak reclamation and shared-lease coverage.
- #877 documents writable Windows TEMP/TMP/TMPDIR prerequisites without changing production paths.


## Current-main follow-ups · #881 and #882

- #881 复用 scheduler slot index，保持 Host guard、live handles 和 program endpoint 的 generation/state 检查。core、trigger-regression、unix-adapter 全绿。
- #882 只移除公开 README 中的内部工作区名，未引入代码、凭据、私有路径或实验工件。


## Current-main coordination refresh · #883

- #883 在当前 main 上同步协作索引，并把公开 README 的内部工作区名改为外部本地训练工作区描述。
- 三组 CI 均成功。没有生产代码、密钥、私有路径、权重或原始实验工件进入仓库。


## Responses function-call stub closure · #855

- 当前 main 的 `host_llm` 回归覆盖 9 个 direct function receipt 场景，另有普通文本非动作和 parser 身份/重复完成边界。
- 使用可写 TEMP/TMP 的离线运行均通过，未调用实时供应商、密钥或设备动作。
- Issue #855 已关闭。`transport failed:length` 属于独立的 Issue #854，仍待公开 stub 复现。


## Nested public package README redaction · #884

- #884 removes the remaining internal training workspace name from `research/duplex/hyperreactor/README.md`.
- Checkpoints remain outside the repository. No credentials, private paths or raw research artifacts are committed.


## Transport length fixture · #888

- #888 在同一 TCP 连接上先发送 Content-Length=2 的完整响应，再发送 Content-Length=8 但只有 2 字节的响应。
- 可写 TEMP/TMP 下离线 `ureq_backend` 单测通过，读取阶段得到 `UnexpectedEof`，没有自动重试、权限变化或设备动作。
- 该夹具证明 framing failure 的可复现形状，但不能单独证明 Dragonrange 真实供应商多轮根因。Issue #854 继续开放。


## GPUHub local detector smoke · #895

- #895 records procedural target observations, refusal probes and bounded memory on two GPUHub servers.
- The evidence is read-only and does not establish real UI or camera accuracy. No weights or frames are committed.

## GPUHub ASR and detector co-residency replay · #897

- #897 records serial and overlapping detector measurements with local faster-whisper on public in-memory audio.
- It preserves `execution_authorized=false`, and concurrent p95 is treated as a scheduler signal rather than a production latency guarantee.

## GPUHub local OCR smoke · #900

- #900 records a two-server EasyOCR CUDA smoke with six repeated requests and a disclosed 4/5 synthetic-line result because the CJK font was unavailable.
- This remains a non-production, read-only replay without weights, screenshots or raw frames.


## Specialist observations and Host runtime replay · #906

- #906 records dual-GPUHub specialist envelope replay with current suggestions and lifecycle abstentions.
- Host/ProgramCtx runtime checks keep rights, receipts, cancellation and emergency stop authoritative. Specialist observations remain advisory and effect-free.


## Runtime hardening wave · #909–#913

- #909 归档恢复 writer queue，保持有界 writer 状态和取消语义。
- #910 在 estop、cancel 和 revocation 后处理 deferred intents，保持拒绝优先与 no-replay 边界。
- #911 用 i128 保护 planned positions 容量计算，覆盖边界值而不扩大权限。
- #912 收窄 browser JSON context 与 turn release 的资源生命周期，保持回执和清理顺序。
- #913 为 SSE terminal event kind 统一失败诊断，并同步公开文档。
- 以上代码项均已合入当前 main，不能把合成 fixture 扩大解释为真实供应商或设备验收。

## Specialist robustness third wave · #914

- 覆盖 target seeds 81/84/86 与 motion seeds 83/85/87，运行于 GPUHub-A/B。
- target 观察保持 read-only，motion 预测保持 advisory，场景与轨迹均为 synthetic。
- 当前记录未提供 seed 对应的 GPUHub job、执行命令、环境版本和公开 artifact/hash 链接。该项只作研究索引，不进入 release gate、运行时准确率结论或设备动作决策。


## SLUE-HVB real frozen-head replay · #925

- 使用 ASAPP SLUE Phase 2 HVB 子集，公开记录 CC BY 4.0、数据 hash、500/240 bounded split、Whisper-tiny 与 multilingual DistilBERT frozen heads。
- query/none 是研究映射，stop/redirect 在源 taxonomy 中缺失。46 条 overlap validation rows 强制 abstain，两个 GPUHub server 的 overlap abstain rate 都是 1.0。
- 文本分支使用 reference transcript，结果不测 ASR word error、streaming partial transcript 或 capture-to-decision latency。execution_authorized=false，未调用设备动作。


## Runtime follow-ups · #918 and #922

- #918 closes failed browser stream collection by aborting and collecting the stream before releasing the turn. Its architecture-neutral planned-positions regression uses usize conversion with saturation.
- #922 validates specialist observation schema, provenance, freshness, confidence, revocation and cancellation in an effect-free Host advice entry. It always returns execution_authorized=false and never creates a device action or receipt.
- Dragonrange resident long-run evidence covers 10/10 release rounds at 13 passed / 0 failed / 15 ignored with no observed host/toolchain residue. Writable TEMP/TMP/TMPDIR is required. Existing evidence does not yet provide per-round RSS, PrivateBytes, HandleCount or thread deltas for resident/desktop, so it is not a memory-leak proof.


## Dragonrange infrastructure long-run · 2027-01-01

- Against main `c4a6c206`, the Dragonrange mirror ran `test:infra` for three consecutive rounds. All three exited 0 before the 1200-second round timeout.
- Each round recorded 13 candidate processes. Across the process tree, the observed maxima were approximately 51.4–51.5 MiB working set, 62.3–62.9 MiB private bytes, 226 handles and 24 threads. These are per-run maxima, not a leak-rate estimate.
- The suite exercises the tracking, motion-sensor, duplex-intent, admission and harness examples without granting a live device effect. No external model credentials, raw logs, screenshots or private paths enter the repository.
- The raw run directory and JSONL samples remain on Dragonrange. This is a deployment and resource baseline only, and does not establish provider SLA, long-term leak freedom or production accuracy.
