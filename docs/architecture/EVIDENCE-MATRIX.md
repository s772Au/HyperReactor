# 第二阶段证据矩阵与本地确定性端到端基准

状态：2026-12-30 初版（P1“可复现证据与端到端基准”，含独立复核 B1/B2 修复）；2026-12-31 增补 Windows 独立子进程 CPU/内存采样（#552），随后扩展为预热 4 轮 + 3 次独立子进程重复采样及离散度统计（见 §4/§5）。
关联（均为独立复核中的开放 PR，不在本文件修改范围）：`docs/architecture/BASELINE.md`（#489）、`docs/architecture/TRUST-BOUNDARIES.md`（#490）、`docs/architecture/MODULE-BOUNDARIES.md`（#491）、`docs/architecture/PHASE2-ROADMAP.md`（#492）。
运行基线：初版夹具基于 `origin/main` 的基线提交 `e1697f7`（#488 音频修复）；初版夹具 PR 为 #498；2026-12-31 增补 CPU/内存采样基于 `ad535da`（#544），随后 #552（`7437f79`）合入主线；本次预热/多轮增补基于 `2a89fcf`（含 #595，2026-12-31）。夹具与证据只涉及测试、文档与证据 JSON，不改生产代码。

## 1. 目的与范围

本阶段要求“真实效果可验证”不能只靠单测或 compile-only。这里新增少量**本地确定性端到端**基准，覆盖：

1. 任务成功与拒绝/失败分类；
2. 失败恢复（不确定回执不重放、checkpoint/恢复状态一致）；
3. 取消/停止后的队列、账本、临时文件、文件锁与脚本 producer 回收；
4. 延迟：`ManualClock` + 固定 1 ms 步骤，避免墙钟抖动；
5. token/成本：确定性脚本回执的 token 计数与声明式合成单价；
6. CPU/内存：Windows 上由 3 次独立子进程调用采样进程 CPU 时间与工作集/峰值工作集，每次先预热 4 轮（不计入 CPU 采样窗口，峰值工作集仍包含预热高水位）再测 12 轮，并报告 3 个样本的 min/median/max/mean/variance/stddev（见 §4/§5）；非 Windows、Windows x64 与逐 Host 归因仍未验证，不推断。

该夹具是“真实 Host 内核 + 合成设备 + 测试驱动模型”的集成/本地端到端证据。它**不是**真实 OS 设备、真实浏览器、真实模型或真实供应商证据，也不能替代它们。

## 2. 证据层级与当前覆盖

| 层级 | 仓库中的代表 | 能证明 | 不能证明 | 当前覆盖/缺口 |
|---|---|---|---|---|
| 合成/单测 | serde、几何、脱敏、纯函数表测试 | 局部逻辑与边界 | 线程、OS、设备、完整流程 | 已有大量；新增纯边界必须补 |
| 集成测试（Rust/Node） | `host_llm`、`host_recovery`、`host_bridge`、`cancel_effect_terminal`、`contract_*`、`adapter-scene` | 模块组合与协议契约 | 真实 Chrome、OS 隔离、真实供应商 | 已有；按 BASELINE #489，CI 执行覆盖为 34/168（168 为本 PR 新增前的基线口径，本 PR 后集成目标为 169）；本 PR 新目标**不接入** `npm test` 执行，CI 的 `all-targets` check 只编译、不运行它 |
| 本地确定性端到端（初版 #498 + CPU/内存增补） | [`phase2_e2e_bench.rs`](../../kernel/tests/phase2_e2e_bench.rs)；[实测 JSON](evidence/phase2-e2e-bench.json) | 真实 Host 的模型决策→设备回执/拒绝→提交、durable checkpoint 恢复、Stop 取消回收、脚本 token 与逻辑步骤延迟、Windows 独立子进程 3 样本预热+重复采样的进程级 CPU/峰值工作集与离散度 | 真实模型/网络时延、真实传感器、逐 Host CPU/内存归因、OS 线程数、断电/硬杀持久性 | Windows 11 ARM64 本次实跑通过；固定 4 任务分类套件 + 1 个恢复/取消/线程 ack 场景 + 3 次独立隔离子进程（每次 4 轮预热 + 12 轮采样，共 36 轮，仅 Windows） |
| 真实 OS/设备 | Windows FFI、AppContainer、原生桌面、真实浏览器适配器 | OS 行为、权限与句柄生命周期 | 真实模型与完整端到端任务 | 部分测试存在；真实 AppContainer 正向验收、Windows x64 未完成（见 #490/#489） |
| 真实模型/供应商 | 操作者授权的在线端点调用 | 实际模型交互与协议兼容 | 不能替代离线确定性与安全检查 | 未纳入常规验证；需额外授权、隔离与费用 |
| 端到端（真实环境） | 真实浏览器 + 授权模型 + 真实权限全链路 | 全链路真实效果 | — | 当前无常态可复现证据，待建设 |

各层不能互相替代；本文件新增的只是第三行“本地确定性端到端”的契约夹具与一组实测值。

## 3. 平台与 feature 分列

| 平台 | 状态 | 说明 |
|---|---|---|
| Windows 11 ARM64 | **本夹具已实测** | Windows 11 专业版 10.0.26300；Snapdragon X Elite X1E78100（12 核/12 逻辑处理器）；约 32 GB 内存；`rustc 1.99.0`（host `aarch64-pc-windows-gnullvm`，LLVM 23.1.3）；`cargo 1.99.0`；`git 2.56.0.windows.1`；独立 `CARGO_TARGET_DIR`；`--locked --offline --all-features`；debug profile |
| Windows x64 | **未测** | 不得由 ARM64 结果推断；FFI、隔离、调度与性能需单独实测 |
| Debian x86-64 | **待 Astra 提供（Issue #481）** | 需先具备 Rust 工具链、cargo 缓存与 C/C++ 编译器（bundled SQLite），按同一命令复跑；不估填 |
| macOS / 其他 Linux | **未测** | 不在当前支持/证据范围，除非单独验证 |

Feature 口径：测试文件顶部 `#![cfg(feature = "sqlite")]`，只在启用 `sqlite`/`browser-host`/默认/`--all-features` 时编译出用例；本次使用 `--all-features`（其依赖集合与 default 相同，差异只是 feature 名集合）。仓库既有的 feature 组合失败记录（no-default all-targets、sqlite-only all-targets、ureq-only all-targets）仍以 BASELINE #489 为准，本 PR 不宣称所有 feature 组合受支持，也未修改 CI 或测试矩阵。

## 4. 夹具设计（复用现有原语，不造框架）

新增文件：

- [`kernel/tests/phase2_e2e_bench.rs`](../../kernel/tests/phase2_e2e_bench.rs)：唯一 `#[test] phase2_local_e2e_benchmark_contract`，内部依次运行成功/拒绝/失败/延迟/恢复/取消/脚本 producer ack 场景并输出 JSON 摘要；设置 `HRT_PHASE2_ISOLATED_CHILD` 时同一二进制在子进程中只运行被测量工作负载并向 stdout 打印 JSON。
- [`docs/architecture/evidence/phase2-e2e-bench.json`](evidence/phase2-e2e-bench.json)：由上述测试在设置 `HRT_PHASE2_EVIDENCE_OUT` 时写出的实测摘要（schema `phase2-local-e2e-v1`）。
- 本文件。

复用的现有原语与测试模式：

- `host::ManualClock`：该类型本身不自动递增；本夹具在每次被测 `Host::step(now)` 后手动令 `now += 1000 us`。`observe_scene` 在固定 `NOW` 上同刻轮询、不推进 `now`；延迟/分类/token 指标只用虚拟时间，测试内的墙钟 `Instant`/`sleep` 仅用于有界等待设备泵、线程或 ack，不进入任何被报告/比较的虚拟时间戳。
- `host::testing::RecordingDevice` / `RecordingOutput`：合成场景与点击/回执；`hold_acts(true)` 冻结一个未回执设备效果，用于真实 checkpoint 待决状态。
- `transport::testing::ScriptedTransport` / `Step`：仅用于“取消后 producer 线程确认”一项；包装观察器记录 `CancelToken::wait_acknowledged(2 s)` 的真实返回值：只有返回 `true` 才计为已确认并递减 in-flight，超时计 `ack_observation_timeouts` 且不递减 in-flight（测试会失败）。2 s 观察窗口远短于 `Step::Block` 的 10 s 自超时，因此 stall 自超时不会被误当作取消 ack。不复制脚本线程逻辑。
- 手驱 `ManualTransport`（与 `host_llm.rs` 的 `ManualTransport` 同模式）：`stream_into` 不启动线程，测试在 `Host::step` 前同步 `sink.send`，因此模型事件顺序与步骤数完全确定。
- durable `Host::try_new`、`checkpoint_now`、`recovery_report`、`resume_recovered`、`archive().await_writes`：复用 `host_recovery.rs` 的 checkpoint/暂停/恢复/不确定分类语义；隔离临时目录在退出/恐慌时自动删除。
- 固定种子 `SEED = 0x2026_1230_5EED`（十进制 `35347886005997`）：无熵源、无墙钟；由 64 位 LCG 依次产生点击坐标（x∈[1,50]，y∈[1,40]）与三个场景的 token 计数（输入 64..191，输出 8..71）。
- 隔离子进程 CPU/内存采样：父测试顺序 3 次用 `current_exe --exact phase2_local_e2e_benchmark_contract --nocapture --test-threads=1` 并设置 `HRT_PHASE2_ISOLATED_CHILD=1` 启动独立子进程（清除 `HRT_PHASE2_EVIDENCE_OUT`，子进程不写仓库文件）。每个子进程先运行 2 次 `success_action` 与 2 次 `success_text` 预热（固定种子 `SEED ^ 0xA5A5_5A5A_C3C3_3C3C`，不计入 CPU 采样窗口，但其峰值工作集保留在进程高水位），再在采样窗口内运行 6 次 `success_action` 与 6 次 `success_text`（固定种子 `SEED`；每次新建 Host/RecordingDevice 设备泵/ManualTransport），共 12 次/样本、36 次/证据文件；窗口前后采样进程计数器并打印 `PHASE2_E2E_ISOLATED_BEGIN/END` JSON。Windows 使用 `GetProcessTimes`（用户/内核 CPU，100 ns 计数换算微秒）与 `psapi!GetProcessMemoryInfo`（工作集、峰值工作集、私有字节），与 `bench_gperf` 同一采样模式；非 Windows 返回空计数器并保持 `unverified`。父测试对 Windows 每个样本断言 `measured=true`、`iterations=12`、`warmup_iterations=4`、CPU 总量 > 0、峰值与结束工作集 > 0，并对 3 样本汇总计算 `min/median/max/mean/variance/stddev`（总体方差，描述性统计而非显著性检验），断言 `sample_count=3`、`measured_iterations_total=36`、各指标 `count=3`、min ≤ median ≤ max、stddev 有限且 ≥ 0；旧字段 `cpu.user_ms/system_ms/total_ms`、`memory.*` 保留第 1 个样本值以便与 #552 对比，全部样本与统计在 `samples`/`summary`。

场景脚本（均为固定步骤，无真实 provider/browser/网络/密钥）：

1. `success_action`：Functions 协议下发 `click(x,y)` 与 `Completed{usage}`，经 RecordingDevice 回执后提交；断言 1 次点击、1 次 `effect.applied`、1 次 `round.committed`、0 次拒绝/中止。
2. `refused_intent`：`Ring::Reactor` 下模型调用 `tg {"cmd":"list"}`；Ring 2 只接受 `+`，该意图记录 1 次 `intent.refused`、无设备动作，但该轮仍正常提交（与 `host_llm::ring_two_refuses_every_command_but_plus` 一致）。
3. `transport_failure`：手驱 transport 发送 `TransportEvent::Failed`；记录 1 次 `round.aborted`、0 次提交、0 设备动作。
4. `success_text`（确定性延迟）：仅文本 delta + `Completed{usage}`，无设备效果、无线程；setup 在固定 `NOW` 同刻轮询且不推进 `now`，被测轮次起点恒为 `deliver_at == NOW`；重复 3 次，要求每次完整 JSON（步骤数、相对虚拟时间、以 `NOW` 锚定的绝对时间戳、token、时间线）逐字段相等。
5. `recovery`：durable Host 中 `hold_acts(true)`，模型调用 click 后设备不回执，等待 `pending_device_effects()==1`，执行 `checkpoint_now()` 后 drop 并以同一文件路径重建 Host；检查 `recovery_report` 将设备效果归为 `uncertain`、无重放；随后 `resume_recovered` 并启动一个全新文本轮，验证提交推进 archive head。
6. `cancellation`：durable Host 中手驱流发送一个未终结的文本 delta，调用跨线程 `StopHandle::stop()`；断言 stopping 后轮次/设备待决/账本清零、无新请求/重试、无 `.tmp` 文件、drop 后同一路径可重新打开且恢复为 paused。
7. `producer_thread_ack`：`ScriptedTransport(vec![TextDelta, Step::Block])` + `StopHandle`；断言 `wait_acknowledged` 真实返回 `true` 恰好 1 次（`ack_observed_count=1`）、2 s 观察窗口超时 0 次（`ack_observation_timeouts=0`）、in-flight `1→0`、请求数保持 1；并断言 `round.aborted` 原因含 `stop handle` 且不含 `stalled`/`transport failed`，排除 10 s stall 自超时路径。JSON 的 `cancellation_acknowledged` 由真实 ack 布尔与取消终态共同推导，非常量。

## 5. 指标定义、本次实测与限制

以下数值来自 2026-12-30 在 Windows 11 ARM64 上对基线 `e1697f7` + 初版夹具的实跑（独立复核 B1/B2 修复后重生成）；CPU/内存行来自 2026-12-31 基于 `2a89fcf` 的预热 4 轮 + 3 次独立子进程重复采样重生成（其余指标字段保持原语义）。完整原始值以 [evidence/phase2-e2e-bench.json](evidence/phase2-e2e-bench.json) 为准。

| 指标族 | 定义/口径 | 本次实测（Windows 11 ARM64，all-features，debug） | 限制/未覆盖 |
|---|---|---|---|
| 任务成功率与分类 | 固定 4 任务套件；`success` / `refused` / `failed` 三分类，失败与拒绝仍计入分母；不是统计抽样 | `total=4`，`success=2`（`success_action`、`success_text`），`refused=1`（`refused_intent`），`failed=1`（`transport_failure`）；`success_rate=0.5` | 手工固定脚本，非随机负载/多轮压力；不推论真实任务成功率；`refused_intent` 仍消耗 token 并提交，`transport_failure` 不提交也不计 token |
| 成功动作 | click 经 RecordingDevice 回执并 `effect.applied`；`round.committed` 携带脚本 usage | 1 次点击（种子坐标 `[5,17]`）、1 次 `effect.applied`、1 次提交、0 中止/拒绝；tokens `112/42` | 仅合成设备收发；不含真实浏览器定位、权限、渲染或用户可见效果 |
| 拒绝意图 | Ring 2 拒绝管理命令，记录 `intent.refused`，不是静默忽略或执行 | 1 次 `intent.refused`（op=`tg`，reason=`the management command was refused: Denied`）、1 次提交、0 设备动作、tokens `175/45` | 只覆盖 Ring 2 非 `+` 一种典型拒绝；不覆盖所有越权/预算/时效拒绝矩阵 |
| 传输失败 | `TransportEvent::Failed` 触发中止并保留原因 | 1 次 `round.aborted`（reason=`transport failed: phase2 scripted transport failure`）、0 提交、0 设备动作、tokens `0/0` | 不含真实网络超时、重连、HTTP 状态码/SSE 解析故障；失败重试策略另由既有 transport/uncertain 测试覆盖 |
| 确定性延迟 | setup 在固定 `NOW` 上同刻轮询观测场景，不推进 `now`；被测轮次每步手动推进 `1000 us`。仅文本轮；`steps` = 投递后 `Host::step` 次数至首次观察到空闲；`sent_us` 取 `round.timeline.sent_us`；提交时间取 `round.committed.at_us`；`opportunity_us` 是触发机会的绝对虚拟时刻（非耗时） | 3 次重复完整 JSON 相等：`steps=2`，`anchor_us=5_000_000`，`sent_us=5_000_000`，`first_token_us=5_001_000`，`round_end_us=5_001_000`，`commit_at_us=5_001_000`，`opportunity_us=5_000_000`，`sent_to_first_token_us=1000`，`sent_to_commit_us=1000`，`deliver_to_commit_us=1000`，`virtual_elapsed_us=2000`（含循环在观察到空闲后的那一步） | 文本轮无设备回执；设备泵/回执调度与墙钟、真实模型/网络延迟明确排除；绝对字段由固定 `NOW` 锚定，与 `observe_scene` 轮询/墙钟等待次数无关；无 P50/P95/P99 或吞吐，不主张真实延迟 |
| token 成本 | 只统计脚本 `Completed{usage}` 被 `round.committed` 采纳的输入/输出 token；合成整数单价（输入 1 micro-USD/token、输出 3 micro-USD/token），非供应商报价 | 任务套件 `input_tokens=378`，`output_tokens=136`，`cache_hit_tokens=null`（脚本未提供缓存回执）；合成成本 `378*1 + 136*3 = 786 micro-USD` | 无真实账单/重试/缓存折扣/流式截断成本；单价仅用于演示可复现整数算术，不代表任何供应商价格 |
| 失败恢复 | durable checkpoint（`archive + checkpoint Durable`）；未回执设备效果 + 存活模型轮在显式 checkpoint 后 drop；同一路径重建 Host；恢复后不得重放 | checkpoint 修订号保存值与恢复值相等（断言 `report.revision == revision >= 1`；具体数值随设备泵步数变化，不写入 JSON、不作为指标）；`recovered=true`；`uncertain_count=1`（kind=`device_effect`）；`interrupted_count=1`（模型轮）；`paused_triggers=1`；恢复态 `paused`、`fires=1`、配置相等；重启后 `requests=0`、`device acts=0`、`rounds/llm_rounds=0`、`pending_device_effects=0`；archive head 重启前后同为 `1`；显式 resume 后新文本轮提交，head 推进到 `2` | 同进程内 drop/重建模拟重启；未覆盖 OS 断电/硬杀、磁盘 fsync 故障、旧轮重放攻击或跨进程并发；`archive.head` 在未提交前即为 `1` 是当前实现的观测值，重启前后保持一致才是指标重点 |
| 取消与资源回收 | 跨线程 `StopHandle::stop()` 触发 `estop`；检查轮表/模型轮/设备待决/接收账本/请求数/临时文件/文件锁；另查脚本 producer 向 `CancelToken` 的确认 | stop reason=`stop handle`；`round.aborted`=1；transport streams 前后均=1（无重试/新请求）；设备动作=0；rounds/llm_rounds/pending=0；`normal reserved=0`、`total reserved=0`（limit `12582912/25165824` 字节）；`state.checkpoint.tmp` 不存在；drop 后目录仅 `archive.sqlite`、`state.checkpoint.prev`、`state.json`；同一路径重开成功且恢复 1 个 paused trigger；脚本 producer：`ack_observer_window_ms=2000`、真实 `ack_observed_count=1`、`ack_observation_timeouts=0`、in-flight `1→0`、请求数=1、`round.aborted` 原因=`stop handle`（非 stalled/transport failed） | 只覆盖单轮流式取消；未覆盖多轮并发/程序线程/设备在途回执取消（由 `cancel_effect_terminal` 等既有测试覆盖）；未测 OS 线程数、RSS、CPU；`in_flight` 表示尚未观察到 `CancelToken` ack 的脚本流，不是 OS 线程计数；producer ack 只证明该 fixture 的脚本生产者在 2 s 内通过 `wait_acknowledged==true` 确认了取消，不是通用泄漏检测 |
| CPU/内存 | 3 次独立子进程顺序重执行同一测试二进制，每次先预热 4 轮（2 `success_action` + 2 `success_text`，不计入 CPU 窗口）再测 12 轮（6+6）；CPU 为采样窗口内子进程增量（用户+内核），工作集/峰值工作集/私有字节取 `GetProcessMemoryInfo`；3 样本汇总为描述性 `min/median/max/mean/variance/stddev`（总体方差）；仅 Windows | `cpu_memory.status="measured"`；3 个 debug 样本：CPU 总量 `406.25 / 375.0 / 390.625 ms`（每样本 12 轮，`33.8541666666667 / 31.25 / 32.5520833333333 ms/次`），`min=375.0`、`median=390.625`、`max=406.25`、`mean=390.625`、`variance=162.76041666666666`、`stddev=12.757759076995718 ms`；第 1 样本 `cpu_user_ms=281.25`、`cpu_system_ms=125`；峰值工作集 `20_987_904 / 20_860_928 / 20_967_424 bytes`（median 20_967_424 ≈ 20.0 MiB，mean 20_938_752.0，stddev 55_661.40992345295），第 1 样本工作集 `rss_start_bytes=18_206_720` → `rss_end_bytes=18_546_688`、`private_end_bytes=2_850_816` | 3 个样本仅作描述性离散度，不构成置信区间或显著性检验；峰值工作集包含预热高水位、子进程测试二进制启动基线、设备泵/归档/测试线程与夹具自身分配，不是逐 Host 归因；debug profile 绝对值不代表 release 性能；未测 OS 线程数、Windows x64 与 Linux；非 Windows 仍为 `unverified`（无 `/proc` 采样） |

测试输出断言与 JSON 摘要一致：`3` 次延迟重复逐字段相等（含由固定 `NOW` 锚定的绝对时间戳）；`sent_us == deliver_at == NOW`；token 汇总等于三个已提交场景脚本回执之和；分类计数与 `outcomes` 列表一致；恢复场景精确断言 `uncertain=1`、`interrupted=1`、`abandoned=0`、`paused_triggers=1`；取消场景精确断言 `round.aborted=1`、重开后 `paused=1`；所有临时目录在 `TempDir::drop` 清理；Windows 上 3 个隔离子进程样本逐一断言 `measured=true`、`iterations=12`、`warmup_iterations=4`、CPU 总量 > 0、`peak_rss_bytes` 与 `rss_end_bytes` > 0，汇总断言 `sample_count=3`、`all_samples_measured=true`、`measured_iterations_total=36`、各指标 `count=3` 且 `min ≤ median ≤ max`、`stddev` 有限且 ≥ 0（非 Windows 允许 `unverified`）。

## 6. 可重复运行命令

在仓库根目录（PowerShell；`CARGO_TARGET_DIR` 用本阶段约定的独立目录控制磁盘）：

```powershell
$env:CARGO_TARGET_DIR = '<独立 target 目录>'  # 使用独立缓存目录，路径不入库
$env:HRT_PHASE2_EVIDENCE_OUT = (Join-Path (Get-Location) 'docs/architecture/evidence/phase2-e2e-bench.json')
cargo test --locked --offline --manifest-path kernel/Cargo.toml --all-features --test phase2_e2e_bench -- --nocapture --test-threads=1
Remove-Item Env:HRT_PHASE2_EVIDENCE_OUT
cargo check --locked --offline --manifest-path kernel/Cargo.toml --all-features --all-targets
git diff --check
```

说明：

- `HRT_PHASE2_EVIDENCE_OUT` 为可选项；不设置时只打印带 `PHASE2_E2E_EVIDENCE_BEGIN/END` 标记的 JSON，不写仓库文件。
- 父测试通过 `current_exe` 顺序启动 3 个独立隔离子进程（同一 target 二进制；每个先预热 4 轮再采样 12 轮），子进程只向 stdout 打印 `PHASE2_E2E_ISOLATED_BEGIN/END` JSON；子进程环境清除 `HRT_PHASE2_EVIDENCE_OUT`，不会覆盖证据文件。
- 首次在没有缓存的环境需要 `cargo fetch --locked --manifest-path kernel/Cargo.toml`；本次运行为 `--offline`，未联网调用任何 provider/浏览器。
- 测试刻意不报告墙钟或吞吐；上面命令中的测试耗时仅是复现成本，不是延迟指标。线程/设备 ack 的墙钟有界等待（含 2 s ack 观察窗口）只用于等待与验证，不进入虚拟时间戳。
- `npm test` 与 `.github/workflows/ci.yml` 的测试步骤不执行该目标；CI 的 `cargo check --all-features --all-targets` 会编译它（不运行）。把新目标接入 CI 执行是后续独立改动，本 PR 不宣称 CI 已执行它。

## 7. 真实设备/真实供应商/后续基准的额外前提

- **真实浏览器/设备**：需要已安装的 Chrome/Edge（或明确授权的适配器）、Node.js 24、`npm ci` 依赖、隔离测试页与窗口/无头配置；可能产生键盘/指针输入，只在专用页面运行。当前 `npm run test:browser`/`test:ring2` 另有既有前提，不在本夹具范围内。
- **真实 OS 隔离**：AppContainer/FFI/句柄生命周期需要 Windows x64 与 Windows 11 ARM64 分别验证；Untrusted 始终拒绝，真实 AppContainer 正向验收需受控环境与独立安全复核。
- **真实模型/供应商**：需要操作者明确授权端点与预算（付费调用）、凭据只经环境/密钥存储注入且不入库、网络出口策略与速率限制、数据/隐私审查、失败/超时/重试边界评估。真实模型输出非确定，需声明样本量、环境与 P50/P95/P99，并保留失败样本；不得把本夹具的确定性数字当作真实模型指标。
- **断电/硬杀持久性**：需要在真实文件系统上用外部进程 kill/power-cut 夹具验证 checkpoint 与 archive 的 fsync 语义；本夹具只做同进程 drop/重建。
- **CPU/内存/线程**：Windows 11 ARM64 已实现独立子进程采样与 3 样本预热/重复离散度（debug profile；见 §4/§5）；仍需 Linux `/proc` 对应采样、Windows x64 实跑、更大样本量与置信区间（当前 3 样本仅作描述性统计）、逐 Host 归因与 OS 线程数测量。当前峰值工作集包含预热高水位、子进程测试二进制启动基线及设备泵/归档/测试线程，CPU 为预热后采样窗口内子进程增量。
- **平台扩展**：Debian x86-64 需先满足 Issue #481 的 Rust/C 工具链与 cargo 缓存前提并按同命令复跑；Windows x64 未测，不得由 ARM64 推断。

## 8. 回滚

无生产代码/配置/接口变更。回滚初版夹具（#498）即 revert 其提交（`30f9fad` 测试/文档/JSON、`3a770a7` 本地路径清理与复核修复；squash 合入对应一次 revert）或删除三个文件（[`phase2_e2e_bench.rs`](../../kernel/tests/phase2_e2e_bench.rs)、[`phase2-e2e-bench.json`](evidence/phase2-e2e-bench.json)、本文件）；回滚 2026-12-31 的 CPU/内存增补即 revert 对应提交（隔离子进程采样代码、证据 JSON 的 `cpu_memory` 更新与本文件说明），不影响任务/延迟/恢复/取消/token 指标。回滚本次预热/多轮增补即 revert 对应提交（测试、证据 JSON 与文档说明），不影响任务/延迟/恢复/取消/token 指标。证据 schema 仍为 `phase2-local-e2e-v1`：初版增补 `anchor_us`、ack 观察字段等并保持旧字段语义；#552 把 `cpu_memory` 从 `unverified` 占位更新为 Windows 实测（非 Windows 保持 `unverified`）；本次扩展为预热 4 轮 + 3 次独立子进程采样，旧 `cpu`/`memory` 字段仍保留第 1 个样本语义，旧 `iterations` 也保留（12 次计量），新增 `sampling`/`summary`/`samples` 字段（旧字段见 §4/§5），后续扩展指标应继续新增字段并保持旧版本可对比。
